use std::time::Duration;

use sqlx::{PgConnection, PgPool, Row};
use syrup_rail::{
    GatewayDiagnostic, GatewayOrderId, GatewayTransactionId, PaymentAttempt, PaymentAttemptId,
    PaymentAttemptIdentity, PaymentAttemptKind, PaymentAttemptStatus, PaymentResolutionCode,
    PlanKey, ProcessorCharge, ProcessorChargeId, ProcessorChargeProgression, ProcessorChargeRole,
    ProcessorChargeStateCode, ProcessorEvidence,
};
use thiserror::Error;
use uuid::Uuid;

use crate::attempts::{
    PAYMENT_ATTEMPT_SELECT, find_payment_attempt_by_id_on_connection,
    lock_payment_attempt_for_outcome, lock_subscription_aggregate, payment_attempt_from_row,
    set_enrollment_timeouts,
};
use crate::processor_charge_persistence::{
    attestation_by_charge, processor_charge_from_row, restore_attested_charge,
    reversal_storage_error, verify_attested_charge,
};
use crate::{OperatorReviewError, PaymentAttemptStoreError};

pub(crate) use storage::{
    LockFreeApprovalPolicy, attempt_with_observed_charge, observe_applied_charge,
    promote_conflicting_charge_to_external_reversal, retain_approved_charge,
};
use storage::{charge_by_id, compensating_progression, is_transient, map_operator_error};

mod storage;

pub(crate) const FOREIGN_APPROVAL: &str =
    "the approved gateway transaction belongs to another payment attempt";
const INVALID_CHARGE_STATE: &str = "canonical processor charge state is invalid";
const STORE_MAX_ATTEMPTS: usize = 3;
const STORE_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Debug, Error)]
pub enum ProcessorChargeStoreError {
    #[error("processor charge storage operation failed")]
    Sql(#[from] sqlx::Error),
    #[error("payment attempt storage operation failed")]
    Attempt(#[from] PaymentAttemptStoreError),
    #[error("{0}")]
    InvalidState(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompensatingProcessorChargeOutcome {
    Observed,
    ExactReplay,
    OwnedByOtherAttempt,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessorChargeObservationOutcome {
    Observed(ProcessorCharge),
    ExactReplay(ProcessorCharge),
    OwnedByOtherAttempt,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChargeRecord {
    pub(crate) id: Uuid,
    pub(crate) role: ProcessorChargeRole,
    replay: Option<(ProcessorChargeProgression, Option<ProcessorChargeStateCode>)>,
}

impl ChargeRecord {
    pub(crate) fn is_externally_reversed(self) -> bool {
        matches!(
            self.replay,
            Some((ProcessorChargeProgression::ExternallyReversed, _))
        )
    }

    pub(crate) fn is_unreversed_primary(self) -> bool {
        self.role == ProcessorChargeRole::Primary && !self.is_externally_reversed()
    }

    pub(crate) fn parked_for_expired_period(self) -> bool {
        self.replay
            == Some((
                ProcessorChargeProgression::ExternalReversalRequired,
                Some(ProcessorChargeStateCode::PaymentResolution(
                    PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
                )),
            ))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ObservedCharge {
    Owned(ChargeRecord),
    OwnedByOtherAttempt,
}

impl ObservedCharge {
    pub(crate) fn owned_id(self) -> Result<Uuid, ProcessorChargeStoreError> {
        match self {
            Self::Owned(charge) => Ok(charge.id),
            Self::OwnedByOtherAttempt => {
                Err(ProcessorChargeStoreError::InvalidState(FOREIGN_APPROVAL))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LockFreeApprovedEvidenceOutcome {
    Persisted(Uuid),
    ExactReplay(Uuid),
    OwnedByOtherAttempt,
    NotDurable,
}

pub async fn store_compensating_processor_charge(
    pool: &PgPool,
    attempt_id: PaymentAttemptId,
    gateway_order_id: &GatewayOrderId,
    evidence: &ProcessorEvidence,
) -> Result<CompensatingProcessorChargeOutcome, ProcessorChargeStoreError> {
    Ok(
        match store_compensating_observation(pool, attempt_id, gateway_order_id, evidence).await? {
            ObservedCharge::Owned(charge) if charge.replay.is_some() => {
                CompensatingProcessorChargeOutcome::ExactReplay
            }
            ObservedCharge::Owned(_) => CompensatingProcessorChargeOutcome::Observed,
            ObservedCharge::OwnedByOtherAttempt => {
                CompensatingProcessorChargeOutcome::OwnedByOtherAttempt
            }
        },
    )
}

pub(crate) async fn store_compensating_observation(
    pool: &PgPool,
    attempt_id: PaymentAttemptId,
    gateway_order_id: &GatewayOrderId,
    evidence: &ProcessorEvidence,
) -> Result<ObservedCharge, ProcessorChargeStoreError> {
    let mut last_transient_error = None;
    for store_attempt in 1..=STORE_MAX_ATTEMPTS {
        match store_once(pool, attempt_id, gateway_order_id, evidence).await {
            Ok(outcome) => return Ok(outcome),
            Err(error) if is_transient(&error) && store_attempt < STORE_MAX_ATTEMPTS => {
                last_transient_error = Some(error);
                tokio::time::sleep(STORE_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(
        last_transient_error.unwrap_or(ProcessorChargeStoreError::InvalidState(
            "compensating processor charge retry loop exhausted",
        )),
    )
}

async fn store_once(
    pool: &PgPool,
    attempt_id: PaymentAttemptId,
    gateway_order_id: &GatewayOrderId,
    evidence: &ProcessorEvidence,
) -> Result<ObservedCharge, ProcessorChargeStoreError> {
    let mut transaction = pool.begin().await?;
    set_enrollment_timeouts(&mut transaction).await?;
    let query = format!("{PAYMENT_ATTEMPT_SELECT} WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(attempt_id.as_uuid())
        .fetch_optional(&mut *transaction)
        .await?;
    let preloaded_attempt = row
        .as_ref()
        .map(payment_attempt_from_row)
        .transpose()?
        .ok_or(ProcessorChargeStoreError::InvalidState(
            "compensating processor charge attempt was not found",
        ))?;
    if preloaded_attempt.kind() == PaymentAttemptKind::SubscriptionInitial {
        let plan_key = preloaded_attempt.request().target().plan_key().ok_or(
            ProcessorChargeStoreError::InvalidState(INVALID_CHARGE_STATE),
        )?;
        lock_subscription_aggregate(
            &mut transaction,
            preloaded_attempt.identity().subscriber_id(),
            plan_key,
        )
        .await?;
    }
    let attempt = match preloaded_attempt.kind() {
        PaymentAttemptKind::SubscriptionPaymentMethodUpdate => {
            lock_payment_attempt_for_outcome(
                &mut transaction,
                preloaded_attempt.identity().billing_scope_id(),
                attempt_id,
            )
            .await?
        }
        PaymentAttemptKind::SubscriptionInitial => {
            find_payment_attempt_by_id_on_connection(
                &mut transaction,
                preloaded_attempt.identity().billing_scope_id(),
                attempt_id,
            )
            .await?
        }
        // Identified sales on open attempts enter the pending classifier queue.
        // This path remains available while a host or dunning writer holds the attempt lock.
        _ => Some(preloaded_attempt),
    }
    .ok_or(ProcessorChargeStoreError::InvalidState(
        "compensating processor charge attempt was not found",
    ))?;
    if attempt.request().gateway_order_id() != gateway_order_id {
        return Err(ProcessorChargeStoreError::InvalidState(
            "compensating processor charge order does not match its attempt",
        ));
    }
    let observation = observe_compensating_charge(&mut transaction, &attempt, evidence).await?;
    transaction.commit().await?;
    Ok(observation)
}

/// Close an open or historically misattributed attempt whose own retained transaction has a verified reversal.
/// The caller holds the attempt lock and owns any product-specific effects.
pub(crate) async fn settle_recorded_reversal(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<Option<syrup_rail::ExternalReversalAttestation>, ProcessorChargeStoreError> {
    if let Some(reversal) = attestation_for_sale(connection, attempt, None).await?
        && (!attempt.status().is_terminal()
            || attempt.sale_attestation() == syrup_rail::AttemptSaleAttestation::Unverified
            || attempt.state().resolution_code() != Some(reversal.final_resolution_code())
            || attempt.state().timestamps().resolved_at() != Some(reversal.attested_at()))
    {
        crate::attempts::close_attested_attempt(connection, attempt, &reversal).await?;
        return Ok(Some(reversal));
    }
    Ok(None)
}

/// The locked attempt owns its recorded transaction. A newly identified transaction
/// can settle it when none is recorded. With neither ID, only the primary sale can.
pub(crate) async fn attestation_for_sale(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    observed_id: Option<&GatewayTransactionId>,
) -> Result<Option<syrup_rail::ExternalReversalAttestation>, ProcessorChargeStoreError> {
    let historical_reversal_closure = attempt.status() == PaymentAttemptStatus::Failed
        && attempt.state().resolution_code().is_some_and(|code| {
            code.category() == syrup_rail::PaymentResolutionCategory::ExternallyReversed
        });
    if (!attempt.status().is_resolvable() && !historical_reversal_closure)
        || attempt.charge_disposition() == syrup_rail::AttemptChargeDisposition::Unobserved
    {
        return Ok(None);
    }
    let id = attempt
        .state()
        .processor_evidence()
        .transaction_id()
        .or(observed_id);
    let charge_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT r.processor_charge_id FROM billing_external_reversal_attestations r
         JOIN billing_processor_charges c ON c.id = r.processor_charge_id
         WHERE r.attempt_id = $1 AND coalesce(r.gateway_transaction_id = $2, c.charge_role = 'primary')",
    )
    .bind(attempt.identity().attempt_id().as_uuid())
    .bind(id.map(GatewayTransactionId::expose))
    .fetch_optional(&mut *connection)
    .await?;
    let Some(id) = charge_id else {
        return Ok(None);
    };
    let charge = charge_by_id(connection, id).await?;
    let attestation = attestation_by_charge(connection, id)
        .await
        .map_err(map_operator_error)?
        .ok_or(ProcessorChargeStoreError::InvalidState(
            INVALID_CHARGE_STATE,
        ))?;
    if !verify_attested_charge(connection, &attestation, attempt, &charge)
        .await
        .map_err(map_operator_error)?
    {
        return Ok(None);
    }
    Ok(Some(attestation))
}

/// Charge roles record observation order. Once the attempt has an identified
/// transaction, only that sale can settle the attempt.
pub(crate) fn is_attempt_sale(
    attempt: &PaymentAttempt,
    role: ProcessorChargeRole,
    evidence: &ProcessorEvidence,
) -> bool {
    match attempt.state().processor_evidence().transaction_id() {
        Some(id) => evidence.transaction_id() == Some(id),
        None => role == ProcessorChargeRole::Primary,
    }
}

/// Shared by the pending classifier and approval writers after a sale has a transaction ID.
pub(crate) fn primary_sale_requires_reversal(
    status: PaymentAttemptStatus,
    code: Option<PaymentResolutionCode>,
    attempt_transaction: Option<&str>,
    sale_transaction: &str,
) -> bool {
    matches!(
        status,
        PaymentAttemptStatus::Declined | PaymentAttemptStatus::Failed
    ) || code == Some(PaymentResolutionCode::SubscriptionInitialCurrentGrantConflict)
        || attempt_transaction.is_some_and(|id| id != sale_transaction)
}

fn observed_sale_requires_reversal(attempt: &PaymentAttempt, evidence: &ProcessorEvidence) -> bool {
    attempt.request().amount().cents() > 0
        && evidence.transaction_id().is_some_and(|sale| {
            primary_sale_requires_reversal(
                attempt.status(),
                attempt.state().resolution_code(),
                attempt
                    .state()
                    .processor_evidence()
                    .transaction_id()
                    .map(GatewayTransactionId::expose),
                sale.expose(),
            )
        })
}

/// Retains the charge according to the current attempt, including promotion of
/// an existing unresolved approval after a terminal failure.
pub(crate) async fn observe_compensating_charge(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
) -> Result<ObservedCharge, ProcessorChargeStoreError> {
    let progression = compensating_progression(attempt, evidence);
    observe_charge_for_review(connection, attempt, evidence, progression).await
}

/// Apply the same role and identity rules to a replay as to the initial insert.
/// Review can advance a pending sale, while an attestation or applied sale stays settled.
pub(crate) async fn observe_charge_for_review(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    progression: ProcessorChargeProgression,
) -> Result<ObservedCharge, ProcessorChargeStoreError> {
    let progression = if observed_sale_requires_reversal(attempt, evidence) {
        ProcessorChargeProgression::ExternalReversalRequired
    } else {
        progression
    };
    let observed = observe_processor_charge(connection, attempt, evidence, progression).await?;
    if let ObservedCharge::Owned(charge) = observed {
        if matches!(
            charge.replay,
            Some((
                ProcessorChargeProgression::Applied
                    | ProcessorChargeProgression::ExternallyReversed,
                _
            ))
        ) {
            return Ok(observed);
        }
        let transaction_id = evidence.transaction_id().map(GatewayTransactionId::expose);
        let required = storage::initial_charge_progression(
            charge.role,
            attempt.request().amount().cents(),
            transaction_id,
            progression,
        );
        match required {
            ProcessorChargeProgression::ExternalReversalRequired => {
                promote_conflicting_charge_to_external_reversal(connection, observed).await?;
            }
            ProcessorChargeProgression::ReconciliationRequired
                if matches!(
                    charge.replay,
                    Some((ProcessorChargeProgression::Pending, _))
                ) =>
            {
                transition_processor_charge(
                    connection,
                    ProcessorChargeId::new(charge.id),
                    &[ProcessorChargeProgression::Pending],
                    required,
                    storage::initial_charge_state_code(charge.role, required, transaction_id),
                )
                .await?;
            }
            _ => {}
        }
    }
    Ok(observed)
}

pub async fn observe_processor_charge_in_transaction(
    connection: &mut PgConnection,
    attempt_id: PaymentAttemptId,
    gateway_order_id: &GatewayOrderId,
    evidence: &ProcessorEvidence,
    initial_progression: ProcessorChargeProgression,
) -> Result<ProcessorChargeObservationOutcome, ProcessorChargeStoreError> {
    let query = format!(
        "{PAYMENT_ATTEMPT_SELECT} WHERE id = $1 FOR NO KEY UPDATE OF billing_payment_attempts"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(attempt_id.as_uuid())
        .fetch_optional(&mut *connection)
        .await?;
    let attempt = row
        .as_ref()
        .map(payment_attempt_from_row)
        .transpose()?
        .ok_or(ProcessorChargeStoreError::InvalidState(
            "processor charge attempt was not found",
        ))?;
    if attempt.request().gateway_order_id() != gateway_order_id {
        return Err(ProcessorChargeStoreError::InvalidState(
            "processor charge order does not match its attempt",
        ));
    }
    match observe_charge_for_review(connection, &attempt, evidence, initial_progression).await? {
        ObservedCharge::OwnedByOtherAttempt => {
            Ok(ProcessorChargeObservationOutcome::OwnedByOtherAttempt)
        }
        ObservedCharge::Owned(charge) => {
            let persisted = charge_by_id(connection, charge.id).await?;
            Ok(if charge.replay.is_some() {
                ProcessorChargeObservationOutcome::ExactReplay(persisted)
            } else {
                ProcessorChargeObservationOutcome::Observed(persisted)
            })
        }
    }
}

pub async fn transition_processor_charge_in_transaction(
    connection: &mut PgConnection,
    charge_id: ProcessorChargeId,
    expected_progressions: &[ProcessorChargeProgression],
    progression: ProcessorChargeProgression,
    state_code: Option<ProcessorChargeStateCode>,
) -> Result<ProcessorCharge, ProcessorChargeStoreError> {
    // A caller can include a terminal state among its expectations. Wait for any
    // attesting writer before taking the snapshot used by the transition guard.
    sqlx::query("SELECT id FROM billing_processor_charges WHERE id = $1 FOR UPDATE")
        .bind(charge_id.as_uuid())
        .execute(&mut *connection)
        .await?;
    transition_processor_charge(
        connection,
        charge_id,
        expected_progressions,
        progression,
        state_code,
    )
    .await
}

pub(crate) async fn observe_processor_charge(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    initial_progression: ProcessorChargeProgression,
) -> Result<ObservedCharge, ProcessorChargeStoreError> {
    // A competing primary may identify the same sale. On a uniqueness
    // conflict, match the newly visible evidence before allocating another role.
    for _ in 0..2 {
        let role = storage::next_charge_role(connection, attempt).await?;
        if let Some(charge) =
            storage::match_observation(connection, attempt, evidence, initial_progression).await?
        {
            return Ok(charge);
        }
        if let Some(id) = storage::insert_observed_charge(
            connection,
            attempt,
            evidence,
            role,
            initial_progression,
        )
        .await?
        {
            return Ok(ObservedCharge::Owned(ChargeRecord {
                id,
                role,
                replay: None,
            }));
        }
        if role == ProcessorChargeRole::Additional {
            break;
        }
    }
    storage::match_observation(connection, attempt, evidence, initial_progression)
        .await?
        .ok_or(ProcessorChargeStoreError::InvalidState(
            INVALID_CHARGE_STATE,
        ))
}

/// Reevaluate identified sales under the new attempt identity and disposition, including
/// sales which the account classifier already removed from its pending queue.
pub(crate) async fn promote_reversal_charges(
    connection: &mut PgConnection,
    attempts: &[Uuid],
) -> Result<(), sqlx::Error> {
    if attempts.is_empty() {
        return Ok(());
    }
    let historical = sqlx::query_scalar(
        "SELECT c.id FROM billing_external_reversal_attestations r
         JOIN billing_processor_charges c ON c.id = r.processor_charge_id
         WHERE r.attempt_id = ANY($1) AND c.progression_state IN ('pending', 'reconciliation_required', 'external_reversal_required')
         ORDER BY c.id FOR UPDATE OF c",
    ).bind(attempts).fetch_all(&mut *connection).await?;
    for id in historical {
        restore_attested_charge(connection, id)
            .await
            .map_err(reversal_storage_error)?;
    }
    sqlx::query(concat!(
        "UPDATE billing_processor_charges AS c
             SET progression_state = 'external_reversal_required',
                 state_code = CASE WHEN charge_role = 'additional'
                     THEN 'additional_approved_charge_identified' ELSE 'processor_charge_external_reversal_required' END,
                 reconciliation_required_at = NULL, external_reversal_required_at = clock_timestamp(),
                 updated_at = clock_timestamp()
             FROM billing_payment_attempts AS a
             WHERE a.id = ANY($1) AND c.attempt_id = a.id AND c.amount_cents > 0
                 AND c.gateway_account_id = a.gateway_account_id AND c.gateway_order_id = a.gateway_order_id
                 AND public.billing_canonical_gateway_transaction_id(c.gateway_transaction_id) IS NOT NULL
                 AND (a.status IN ('declined', 'failed') OR c.charge_role = 'additional'
                      OR a.resolution_code = 'subscription_initial_current_grant_conflict'
                      OR public.billing_canonical_gateway_transaction_id(c.gateway_transaction_id)
                         <> public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id))
                 AND c.progression_state IN ('pending', 'reconciliation_required')
                 AND NOT EXISTS (SELECT 1 FROM billing_external_reversal_attestations r WHERE ",
        crate::processor_charge_persistence::verified_attestation_sql!("a", "c", "r"),
        ")",
    ))
    .bind(attempts)
    .execute(connection)
    .await?;
    Ok(())
}

pub(crate) async fn transition_charge(
    connection: &mut PgConnection,
    charge_id: Uuid,
    progression: ProcessorChargeProgression,
    resolution_code: Option<PaymentResolutionCode>,
) -> Result<(), ProcessorChargeStoreError> {
    if progression == ProcessorChargeProgression::ExternalReversalRequired {
        let reason = resolution_code.map_or(
            ProcessorChargeStateCode::ExternalReversalRequired,
            ProcessorChargeStateCode::PaymentResolution,
        );
        return storage::require_charge_reversal(connection, charge_id, reason).await;
    }
    if resolution_code.is_none()
        && charge_by_id(connection, charge_id).await?.progression() == progression
    {
        // An internal replay leaves its existing classification and timestamps intact.
        return Ok(());
    }
    const EXPECTED: &[ProcessorChargeProgression] = &[
        ProcessorChargeProgression::Pending,
        ProcessorChargeProgression::ReconciliationRequired,
        ProcessorChargeProgression::ExternalReversalRequired,
        ProcessorChargeProgression::Applied,
    ];
    transition_processor_charge(
        connection,
        ProcessorChargeId::new(charge_id),
        EXPECTED,
        progression,
        resolution_code.map(ProcessorChargeStateCode::PaymentResolution),
    )
    .await?;
    Ok(())
}

async fn transition_processor_charge(
    connection: &mut PgConnection,
    charge_id: ProcessorChargeId,
    expected_progressions: &[ProcessorChargeProgression],
    progression: ProcessorChargeProgression,
    state_code: Option<ProcessorChargeStateCode>,
) -> Result<ProcessorCharge, ProcessorChargeStoreError> {
    if expected_progressions.is_empty() {
        return Err(ProcessorChargeStoreError::InvalidState(
            "processor charge transition requires an expected state",
        ));
    }
    let expected_progressions = expected_progressions
        .iter()
        .map(|progression| progression.as_str())
        .collect::<Vec<_>>();
    let row = sqlx::query(concat!(
        r#"
        UPDATE billing_processor_charges
        SET progression_state = $3,
            state_code = $4,
            reconciliation_required_at = CASE WHEN $3 = 'reconciliation_required'
                THEN COALESCE(reconciliation_required_at, clock_timestamp())
                ELSE NULL END,
            external_reversal_required_at = CASE WHEN $3 = 'external_reversal_required'
                THEN COALESCE(external_reversal_required_at, clock_timestamp())
                ELSE NULL END,
            applied_at = CASE WHEN $3 = 'applied'
                THEN COALESCE(applied_at, clock_timestamp()) ELSE NULL END,
            externally_reversed_at = CASE WHEN $3 = 'externally_reversed'
                THEN COALESCE(externally_reversed_at, clock_timestamp()) ELSE NULL END,
            updated_at = clock_timestamp()
        WHERE id = $1 AND progression_state = ANY($2::text[])
            AND NOT EXISTS (
                SELECT 1 FROM billing_external_reversal_attestations r
                JOIN billing_payment_attempts a ON a.id = billing_processor_charges.attempt_id
                WHERE ($3 <> 'externally_reversed' OR $4 IS DISTINCT FROM r.prior_resolution_code)
                AND "#,
        crate::processor_charge_persistence::verified_attestation_sql!(
            "a",
            "billing_processor_charges",
            "r"
        ),
        r#"
            )
            AND (
                $3 <> ALL(ARRAY['external_reversal_required'::text, 'externally_reversed'::text])
                OR (
                    billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NOT NULL
                    AND amount_cents > 0
                    AND attempt_kind <> 'subscription_payment_method_update'
                )
            )
            AND (
                $3 <> 'applied'
                OR (
                    charge_role = 'primary'
                    AND billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NOT NULL
                )
            )
        RETURNING id, attempt_id, billing_scope_id, gateway_account_id,
            gateway_order_id, attempt_kind, amount_cents, currency,
            charge_role, progression_state, state_code,
            gateway_transaction_id, gateway_payment_method_reference,
            gateway_response, gateway_response_code, gateway_response_text,
            gateway_condition, payment_type, card_brand, card_last4,
            card_exp_month, card_exp_year, observed_at
        "#,
    ))
    .bind(charge_id.as_uuid())
    .bind(expected_progressions)
    .bind(progression.as_str())
    .bind(state_code.map(ProcessorChargeStateCode::as_str))
    .fetch_optional(&mut *connection)
    .await?
    .ok_or(ProcessorChargeStoreError::InvalidState(
        "processor charge transition did not match its expected state or eligibility",
    ))?;
    processor_charge_from_row(&row).map_err(map_operator_error)
}

#[cfg(test)]
mod tests;
