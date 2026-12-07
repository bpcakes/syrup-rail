use super::*;

#[derive(Clone, Copy)]
pub(crate) enum LockFreeApprovalPolicy {
    /// Retain the approval with pending progression for later application.
    Reconcile,
    /// Park an identified primary approval for an expired period for reversal.
    ReverseExpiredPeriod,
}

pub(crate) struct ObservedApprovalSnapshot {
    pub(crate) attempt: PaymentAttempt,
    charge: (ProcessorChargeRole, ProcessorChargeProgression),
}

impl ObservedApprovalSnapshot {
    /// Reconstructs foreground evidence from the exact observed transaction.
    /// Both payment products use this projection after a compensation write.
    pub(crate) fn observation(
        &self,
        approved: &syrup_rail::ApprovedProcessorEvidence,
    ) -> Option<syrup_rail::ApprovalObservation> {
        use syrup_rail::{ApprovalObservation, PaymentAttemptPhase};
        let phase = self.attempt.phase();
        match (phase, self.charge) {
            (PaymentAttemptPhase::Approved, _)
            | (_, (_, ProcessorChargeProgression::ExternallyReversed)) => None,
            (
                PaymentAttemptPhase::UnsubmittedReview
                | PaymentAttemptPhase::SubmittedReviewRequired
                | PaymentAttemptPhase::ParkedApproval(_),
                (ProcessorChargeRole::Primary, _),
            ) if attempt_carries_approval(&self.attempt, approved.evidence()) => None,
            (_, (_, ProcessorChargeProgression::ExternalReversalRequired))
                if phase.is_terminal()
                    || matches!(phase, PaymentAttemptPhase::ParkedApproval(_)) =>
            {
                Some(ApprovalObservation::AwaitingReversal(approved.clone()))
            }
            _ => Some(ApprovalObservation::AwaitingConfirmation(approved.clone())),
        }
    }
}

fn attempt_carries_approval(attempt: &PaymentAttempt, observed: &ProcessorEvidence) -> bool {
    let stored = attempt.state().processor_evidence();
    // Older writers prefixed a local review message to the processor response text.
    // The structured approval and provider identity still identify that sale.
    stored == observed
        || (stored.transaction_id() == observed.transaction_id()
            && stored.payment_method_reference() == observed.payment_method_reference()
            && stored.response() == observed.response()
            && stored.response_code() == observed.response_code()
            && stored.condition() == observed.condition()
            && stored.descriptor() == observed.descriptor()
            && stored.avs_response() == observed.avs_response()
            && stored.response_text().is_some_and(|text| {
                crate::enrollment_application::matches_legacy_approval_note(
                    attempt,
                    text.expose(),
                    observed.response_text(),
                )
            }))
}

/// Reads the attempt and the progression of this identified observation from
/// one statement snapshot, including after a lock-free compensation write.
pub(crate) async fn attempt_with_observed_charge(
    connection: &mut PgConnection,
    identity: PaymentAttemptIdentity,
    charge_id: Uuid,
) -> Result<ObservedApprovalSnapshot, ProcessorChargeStoreError> {
    let query = format!(
        "SELECT attempt.*, charge.charge_role,
            CASE WHEN r.processor_charge_id IS NULL THEN charge.progression_state ELSE 'externally_reversed' END AS progression_state
         FROM ({PAYMENT_ATTEMPT_SELECT} WHERE billing_scope_id = $1 AND id = $2) AS attempt
         JOIN billing_processor_charges AS charge ON charge.attempt_id = attempt.id AND charge.id = $3
         LEFT JOIN billing_external_reversal_attestations r ON {}",
        crate::processor_charge_persistence::verified_attestation_sql!("attempt", "charge", "r")
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(identity.billing_scope_id().as_uuid())
        .bind(identity.attempt_id().as_uuid())
        .bind(charge_id)
        .fetch_optional(connection)
        .await?
        .ok_or(ProcessorChargeStoreError::InvalidState(FOREIGN_APPROVAL))?;
    let role = parse_role(row.try_get("charge_role")?)?;
    let progression =
        crate::processor_charge_persistence::parse_progression(row.try_get("progression_state")?)
            .map_err(map_operator_error)?;
    Ok(ObservedApprovalSnapshot {
        attempt: payment_attempt_from_row(&row)?,
        charge: (role, progression),
    })
}

/// Retain the observation without taking the attempt lock. An operator may
/// hold the charge lock: accept a committed replay only when its evidence
/// and required disposition already match. All writes use the canonical
/// charge matcher, including identification of a transactionless primary.
pub(crate) async fn retain_approved_charge(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    policy: LockFreeApprovalPolicy,
) -> Result<LockFreeApprovedEvidenceOutcome, ProcessorChargeStoreError> {
    let transaction_id = evidence.transaction_id().map(GatewayTransactionId::expose);
    let primary_reason = if transaction_id.is_none() || attempt.request().amount().cents() == 0 {
        None
    } else if attempt.status() != PaymentAttemptStatus::Approved
        && matches!(policy, LockFreeApprovalPolicy::ReverseExpiredPeriod)
    {
        Some(ProcessorChargeStateCode::PaymentResolution(
            PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
        ))
    } else if observed_sale_requires_reversal(attempt, evidence) {
        Some(ProcessorChargeStateCode::ExternalReversalRequired)
    } else {
        None
    };
    let required_reason = |role| match role {
        ProcessorChargeRole::Additional
            if transaction_id.is_some() && attempt.request().amount().cents() > 0 =>
        {
            Some(ProcessorChargeStateCode::AdditionalApprovedChargeIdentified)
        }
        ProcessorChargeRole::Primary => primary_reason,
        ProcessorChargeRole::Additional => None,
    };
    if let Some(row) = matching_charge(
        connection,
        attempt.identity().attempt_id(),
        evidence,
        transaction_id,
        ChargeLookup::Read,
    )
    .await?
    {
        if !row.try_get::<bool, _>("evidence_matches")? {
            return Ok(LockFreeApprovedEvidenceOutcome::NotDurable);
        }
        let id = row.try_get("id")?;
        let role = parse_role(row.try_get("charge_role")?)?;
        let (progression, stored_reason) = stored_progression(&row)?;
        let attested_reason: Option<&str> = row.try_get("attested_reason")?;
        if let Some(prior) = attested_reason {
            if progression == ProcessorChargeProgression::ExternallyReversed
                && stored_reason.map(|code| code.as_str()) == Some(prior)
            {
                return Ok(LockFreeApprovedEvidenceOutcome::ExactReplay(id));
            }
            // The locked replay below restores the disposition before reporting it.
        } else if progression == ProcessorChargeProgression::Applied {
            return verify_applied_replay(connection, attempt.identity(), id, evidence).await;
        } else if progression == ProcessorChargeProgression::ExternallyReversed
            || required_reason(role).is_none_or(|required| {
                progression == ProcessorChargeProgression::ExternalReversalRequired
                    && stored_reason == Some(reversal_reason(required, stored_reason))
            })
        {
            return Ok(LockFreeApprovedEvidenceOutcome::ExactReplay(id));
        }
    }
    let requested = if primary_reason.is_some() {
        ProcessorChargeProgression::ExternalReversalRequired
    } else {
        ProcessorChargeProgression::Pending
    };
    let observation = observe_processor_charge(connection, attempt, evidence, requested).await?;
    let ObservedCharge::Owned(charge) = observation else {
        return Ok(LockFreeApprovedEvidenceOutcome::OwnedByOtherAttempt);
    };
    // A competing application may have won while the exact charge lock was
    // pending. Validate its committed attempt and charge in one fresh snapshot.
    if matches!(
        charge.replay,
        Some((ProcessorChargeProgression::Applied, _))
    ) {
        return verify_applied_replay(connection, attempt.identity(), charge.id, evidence).await;
    }
    if let Some(reason) = required_reason(charge.role) {
        require_charge_reversal(connection, charge.id, reason).await?;
    }
    Ok(if charge.replay.is_some() {
        LockFreeApprovedEvidenceOutcome::ExactReplay(charge.id)
    } else {
        LockFreeApprovedEvidenceOutcome::Persisted(charge.id)
    })
}

async fn verify_applied_replay(
    connection: &mut PgConnection,
    identity: PaymentAttemptIdentity,
    id: Uuid,
    evidence: &ProcessorEvidence,
) -> Result<LockFreeApprovedEvidenceOutcome, ProcessorChargeStoreError> {
    let winner = attempt_with_observed_charge(connection, identity, id).await?;
    Ok(
        if winner.charge
            == (
                ProcessorChargeRole::Primary,
                ProcessorChargeProgression::Applied,
            )
            && winner.attempt.status() == PaymentAttemptStatus::Approved
            && winner.attempt.state().processor_evidence().transaction_id()
                == evidence.transaction_id()
        {
            LockFreeApprovedEvidenceOutcome::ExactReplay(id)
        } else {
            LockFreeApprovedEvidenceOutcome::NotDurable
        },
    )
}

/// Replays approved evidence and returns the resulting charge-aware attempt snapshot.
pub(crate) async fn observe_applied_charge(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
) -> Result<PaymentAttempt, ProcessorChargeStoreError> {
    if matches!(
        observe_compensating_charge(connection, attempt, evidence).await?,
        ObservedCharge::OwnedByOtherAttempt
    ) {
        return Err(ProcessorChargeStoreError::InvalidState(FOREIGN_APPROVAL));
    }
    Ok(crate::attempts::reload_payment_attempt(connection, attempt).await?)
}

/// Promotes a replayed conflicting charge into the operator reversal queue
/// without reopening a charge whose reversal was already attested.
pub(crate) async fn promote_conflicting_charge_to_external_reversal(
    connection: &mut PgConnection,
    observation: ObservedCharge,
) -> Result<(), ProcessorChargeStoreError> {
    let ObservedCharge::Owned(charge) = observation else {
        return Ok(());
    };
    require_charge_reversal(
        connection,
        charge.id,
        ProcessorChargeStateCode::ExternalReversalRequired,
    )
    .await
}

fn reversal_reason(
    requested: ProcessorChargeStateCode,
    existing: Option<ProcessorChargeStateCode>,
) -> ProcessorChargeStateCode {
    if let Some(
        reason @ ProcessorChargeStateCode::PaymentResolution(
            PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
        ),
    ) = existing
    {
        return reason;
    }
    if requested == ProcessorChargeStateCode::ExternalReversalRequired
        && let Some(reason @ ProcessorChargeStateCode::PaymentResolution(code)) = existing
        && matches!(
            code.category(),
            syrup_rail::PaymentResolutionCategory::ParkedApproval(_)
        )
    {
        return reason;
    }
    requested
}

pub(super) async fn require_charge_reversal(
    connection: &mut PgConnection,
    id: Uuid,
    requested: ProcessorChargeStateCode,
) -> Result<(), ProcessorChargeStoreError> {
    let charge = charge_by_id(connection, id).await?;
    let reason = match charge.role() {
        ProcessorChargeRole::Additional => {
            ProcessorChargeStateCode::AdditionalApprovedChargeIdentified
        }
        ProcessorChargeRole::Primary => reversal_reason(requested, charge.state_code()),
    };
    if charge.progression() == ProcessorChargeProgression::ExternallyReversed
        || (charge.progression() == ProcessorChargeProgression::ExternalReversalRequired
            && charge.state_code() == Some(reason))
    {
        return Ok(());
    }
    transition_processor_charge(
        connection,
        charge.id(),
        &[
            ProcessorChargeProgression::Pending,
            ProcessorChargeProgression::ReconciliationRequired,
            ProcessorChargeProgression::ExternalReversalRequired,
        ],
        ProcessorChargeProgression::ExternalReversalRequired,
        Some(reason),
    )
    .await?;
    Ok(())
}

pub(super) async fn next_charge_role(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<ProcessorChargeRole, sqlx::Error> {
    let occupied = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM billing_processor_charges
         WHERE gateway_account_id = $1 AND gateway_order_id = $2 AND attempt_id = $3)",
    )
    .bind(attempt.identity().gateway_account_id().as_uuid())
    .bind(attempt.request().gateway_order_id().expose())
    .bind(attempt.identity().attempt_id().as_uuid())
    .fetch_one(connection)
    .await?;
    Ok(if occupied {
        ProcessorChargeRole::Additional
    } else {
        ProcessorChargeRole::Primary
    })
}

pub(super) async fn insert_observed_charge(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    role: ProcessorChargeRole,
    initial_progression: ProcessorChargeProgression,
) -> Result<Option<Uuid>, sqlx::Error> {
    let identity = attempt.identity();
    let transaction_id = evidence.transaction_id().map(GatewayTransactionId::expose);
    let progression = initial_charge_progression(
        role,
        attempt.request().amount().cents(),
        transaction_id,
        initial_progression,
    );
    let descriptor = evidence.descriptor();
    sqlx::query_scalar::<_, Uuid>(
        r#"
        INSERT INTO billing_processor_charges (
            id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
            gateway_transaction_id, gateway_payment_method_reference,
            gateway_response, gateway_response_code, gateway_response_text,
            gateway_condition, payment_type, card_brand, card_last4,
            card_exp_month, card_exp_year, charge_role, progression_state, state_code,
            reconciliation_required_at, external_reversal_required_at, applied_at,
            attempt_kind, plan_key, host_charge_target_id, amount_cents, currency
        ) VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
            $14, $15, $16, $17, $18, $19,
            CASE WHEN $18 = 'reconciliation_required' THEN clock_timestamp() END,
            CASE WHEN $18 = 'external_reversal_required' THEN clock_timestamp() END,
            CASE WHEN $18 = 'applied' THEN clock_timestamp() END,
            $20, $21, $22, $23, $24
        )
        ON CONFLICT DO NOTHING RETURNING id
        "#,
    )
    .bind(Uuid::now_v7())
    .bind(identity.attempt_id().as_uuid())
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.gateway_account_id().as_uuid())
    .bind(attempt.request().gateway_order_id().expose())
    .bind(transaction_id)
    .bind(
        evidence
            .payment_method_reference()
            .map(|value| value.expose()),
    )
    .bind(evidence.response().map(GatewayDiagnostic::expose))
    .bind(evidence.response_code().map(GatewayDiagnostic::expose))
    .bind(evidence.response_text().map(GatewayDiagnostic::expose))
    .bind(evidence.condition().map(GatewayDiagnostic::expose))
    .bind(descriptor.payment_type().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_brand().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_last_four().map(|value| value.expose()))
    .bind(descriptor.card_exp_month())
    .bind(descriptor.card_exp_year())
    .bind(role.as_str())
    .bind(progression.as_str())
    .bind(
        initial_charge_state_code(role, progression, transaction_id)
            .map(ProcessorChargeStateCode::as_str),
    )
    .bind(attempt.kind().as_str())
    .bind(attempt.request().target().plan_key().map(PlanKey::as_str))
    .bind(
        attempt
            .request()
            .target()
            .host_charge_target_id()
            .map(|value| *value.as_uuid()),
    )
    .bind(attempt.request().amount().cents())
    .bind(attempt.request().amount().currency().as_str())
    .fetch_optional(&mut *connection)
    .await
}

/// Prefer an exact transaction replay over identifying a transactionless
/// observation. Both lookups repeat after a competing insert claims the slot.
pub(super) async fn match_observation(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    progression: ProcessorChargeProgression,
) -> Result<Option<ObservedCharge>, ProcessorChargeStoreError> {
    let transaction_id = evidence.transaction_id().map(GatewayTransactionId::expose);
    if let Some(row) = matching_charge(
        connection,
        attempt.identity().attempt_id(),
        evidence,
        transaction_id,
        ChargeLookup::ForUpdate,
    )
    .await?
    {
        if !row.try_get::<bool, _>("evidence_matches")? {
            return Err(ProcessorChargeStoreError::InvalidState(
                "processor charge replay evidence changed",
            ));
        }
        let id = row.try_get("id")?;
        let replay = match restore_attested_charge(connection, id)
            .await
            .map_err(map_operator_error)?
        {
            Some(code) => (ProcessorChargeProgression::ExternallyReversed, Some(code)),
            None => stored_progression(&row)?,
        };
        return Ok(Some(ObservedCharge::Owned(ChargeRecord {
            id,
            role: parse_role(row.try_get("charge_role")?)?,
            replay: Some(replay),
        })));
    }
    let Some(transaction_id) = transaction_id else {
        return Ok(None);
    };
    if owned_by_other_attempt(connection, attempt.identity(), transaction_id).await? {
        return Ok(Some(ObservedCharge::OwnedByOtherAttempt));
    }
    Ok(
        identify_transactionless(connection, attempt, evidence, transaction_id, progression)
            .await?
            .map(ObservedCharge::Owned),
    )
}

fn stored_progression(
    row: &sqlx::postgres::PgRow,
) -> Result<(ProcessorChargeProgression, Option<ProcessorChargeStateCode>), ProcessorChargeStoreError>
{
    let progression =
        crate::processor_charge_persistence::parse_progression(row.try_get("progression_state")?)
            .map_err(map_operator_error)?;
    let reason = row
        .try_get::<Option<&str>, _>("state_code")?
        .map(crate::processor_charge_persistence::parse_charge_state_code)
        .transpose()
        .map_err(map_operator_error)?;
    Ok((progression, reason))
}

enum ChargeLookup {
    Read,
    ForUpdate,
}

async fn matching_charge(
    connection: &mut PgConnection,
    attempt_id: PaymentAttemptId,
    evidence: &ProcessorEvidence,
    transaction_id: Option<&str>,
    lookup: ChargeLookup,
) -> Result<Option<sqlx::postgres::PgRow>, sqlx::Error> {
    let descriptor = evidence.descriptor();
    let select = r#"
        SELECT id, charge_role, progression_state, state_code,
            (SELECT r.prior_resolution_code FROM billing_external_reversal_attestations r
             WHERE r.processor_charge_id = billing_processor_charges.id) AS attested_reason,
            gateway_payment_method_reference IS NOT DISTINCT FROM $3
                AND gateway_response IS NOT DISTINCT FROM $4
                AND gateway_response_code IS NOT DISTINCT FROM $5
                AND gateway_response_text IS NOT DISTINCT FROM $6
                AND gateway_condition IS NOT DISTINCT FROM $7
                AND payment_type IS NOT DISTINCT FROM $8
                AND card_brand IS NOT DISTINCT FROM $9
                AND card_last4 IS NOT DISTINCT FROM $10
                AND card_exp_month IS NOT DISTINCT FROM $11
                AND card_exp_year IS NOT DISTINCT FROM $12 AS evidence_matches
        FROM billing_processor_charges
        WHERE attempt_id = $1 AND (
            (gateway_transaction_id = $2 AND public.billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NOT NULL)
            OR ($2 IS NULL AND public.billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NULL)
        )
        "#;
    let lock = match lookup {
        ChargeLookup::Read => "",
        ChargeLookup::ForUpdate => " FOR UPDATE",
    };
    sqlx::query(sqlx::AssertSqlSafe(format!("{select}{lock}")))
        .bind(attempt_id.as_uuid())
        .bind(transaction_id)
        .bind(
            evidence
                .payment_method_reference()
                .map(|value| value.expose()),
        )
        .bind(evidence.response().map(GatewayDiagnostic::expose))
        .bind(evidence.response_code().map(GatewayDiagnostic::expose))
        .bind(evidence.response_text().map(GatewayDiagnostic::expose))
        .bind(evidence.condition().map(GatewayDiagnostic::expose))
        .bind(descriptor.payment_type().map(GatewayDiagnostic::expose))
        .bind(descriptor.card_brand().map(GatewayDiagnostic::expose))
        .bind(descriptor.card_last_four().map(|value| value.expose()))
        .bind(descriptor.card_exp_month())
        .bind(descriptor.card_exp_year())
        .fetch_optional(connection)
        .await
}

async fn owned_by_other_attempt(
    connection: &mut PgConnection,
    identity: PaymentAttemptIdentity,
    transaction_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM billing_processor_charges
            WHERE gateway_account_id = $1 AND gateway_transaction_id = $2
                AND public.billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NOT NULL
                AND attempt_id <> $3
        )
        "#,
    )
    .bind(identity.gateway_account_id().as_uuid())
    .bind(transaction_id)
    .bind(identity.attempt_id().as_uuid())
    .fetch_one(connection)
    .await
}

async fn identify_transactionless(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    transaction_id: &str,
    requested_progression: ProcessorChargeProgression,
) -> Result<Option<ChargeRecord>, ProcessorChargeStoreError> {
    let descriptor = evidence.descriptor();
    let row = sqlx::query(
        r#"
        SELECT id, charge_role FROM billing_processor_charges
        WHERE attempt_id = $1
            AND public.billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NULL
            AND gateway_payment_method_reference IS NOT DISTINCT FROM $2
            AND gateway_response IS NOT DISTINCT FROM $3
            AND gateway_response_code IS NOT DISTINCT FROM $4
            AND gateway_response_text IS NOT DISTINCT FROM $5
            AND gateway_condition IS NOT DISTINCT FROM $6
            AND payment_type IS NOT DISTINCT FROM $7
            AND card_brand IS NOT DISTINCT FROM $8
            AND card_last4 IS NOT DISTINCT FROM $9
            AND card_exp_month IS NOT DISTINCT FROM $10
            AND card_exp_year IS NOT DISTINCT FROM $11
        FOR UPDATE
        "#,
    )
    .bind(attempt.identity().attempt_id().as_uuid())
    .bind(
        evidence
            .payment_method_reference()
            .map(|value| value.expose()),
    )
    .bind(evidence.response().map(GatewayDiagnostic::expose))
    .bind(evidence.response_code().map(GatewayDiagnostic::expose))
    .bind(evidence.response_text().map(GatewayDiagnostic::expose))
    .bind(evidence.condition().map(GatewayDiagnostic::expose))
    .bind(descriptor.payment_type().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_brand().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_last_four().map(|value| value.expose()))
    .bind(descriptor.card_exp_month())
    .bind(descriptor.card_exp_year())
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id = row.try_get("id")?;
    let role = parse_role(&row.try_get::<String, _>("charge_role")?)?;
    // A competing insert or identification can win either identity index after
    // the ownership probe. Recover the caller's transaction and let the normal
    // conflict/replay lookup read that committed winner.
    sqlx::query("SAVEPOINT syrup_charge_identity")
        .execute(&mut *connection)
        .await?;
    let claim = sqlx::query(
        "UPDATE billing_processor_charges SET gateway_transaction_id = $2, updated_at = clock_timestamp() WHERE id = $1",
    )
    .bind(id)
    .bind(transaction_id)
    .execute(&mut *connection)
    .await;
    if let Err(error) = claim {
        sqlx::query("ROLLBACK TO SAVEPOINT syrup_charge_identity")
            .execute(&mut *connection)
            .await?;
        sqlx::query("RELEASE SAVEPOINT syrup_charge_identity")
            .execute(&mut *connection)
            .await?;
        if error.as_database_error().is_some_and(|db| {
            db.is_unique_violation()
                && matches!(
                    db.constraint(),
                    Some(
                        "billing_processor_charges_gateway_transaction_idx"
                            | "billing_processor_charges_attempt_transaction_idx"
                    )
                )
        }) {
            return Ok(None);
        }
        return Err(error.into());
    }
    sqlx::query("RELEASE SAVEPOINT syrup_charge_identity")
        .execute(&mut *connection)
        .await?;
    let progression = initial_charge_progression(
        role,
        attempt.request().amount().cents(),
        Some(transaction_id),
        requested_progression,
    );
    sqlx::query(
        r#"
        UPDATE billing_processor_charges
        SET progression_state = $2, state_code = $3,
            reconciliation_required_at = CASE WHEN $2 = 'reconciliation_required'
                THEN COALESCE(reconciliation_required_at, clock_timestamp())
                ELSE NULL END,
            external_reversal_required_at = CASE WHEN $2 = 'external_reversal_required'
                THEN COALESCE(external_reversal_required_at, clock_timestamp())
                ELSE NULL END,
            applied_at = CASE WHEN $2 = 'applied'
                THEN COALESCE(applied_at, clock_timestamp()) ELSE NULL END,
            updated_at = clock_timestamp()
        WHERE id = $1
        "#,
    )
    .bind(id)
    .bind(progression.as_str())
    .bind(
        initial_charge_state_code(role, progression, Some(transaction_id))
            .map(ProcessorChargeStateCode::as_str),
    )
    .execute(&mut *connection)
    .await?;
    Ok(Some(ChargeRecord {
        id,
        role,
        replay: None,
    }))
}

pub(super) async fn charge_by_id(
    connection: &mut PgConnection,
    charge_id: Uuid,
) -> Result<ProcessorCharge, ProcessorChargeStoreError> {
    crate::processor_charge_persistence::lock_processor_charge(
        connection,
        ProcessorChargeId::new(charge_id),
    )
    .await
    .map_err(map_operator_error)?
    .ok_or(sqlx::Error::RowNotFound.into())
}

pub(super) fn compensating_progression(
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
) -> ProcessorChargeProgression {
    if attempt.status() == PaymentAttemptStatus::Approved {
        if crate::enrollment_application::same_processor_transaction(attempt, evidence) {
            ProcessorChargeProgression::Applied
        } else {
            ProcessorChargeProgression::ReconciliationRequired
        }
    } else if attempt.request().amount().cents() == 0
        && matches!(
            attempt.status(),
            PaymentAttemptStatus::Declined
                | PaymentAttemptStatus::Failed
                | PaymentAttemptStatus::ReviewRequired
        )
    {
        ProcessorChargeProgression::ReconciliationRequired
    } else {
        ProcessorChargeProgression::Pending
    }
}

pub(super) fn initial_charge_progression(
    role: ProcessorChargeRole,
    amount_cents: i32,
    transaction_id: Option<&str>,
    requested: ProcessorChargeProgression,
) -> ProcessorChargeProgression {
    if transaction_id.is_none() {
        return ProcessorChargeProgression::ReconciliationRequired;
    }
    match role {
        ProcessorChargeRole::Primary => requested,
        ProcessorChargeRole::Additional if amount_cents > 0 => {
            ProcessorChargeProgression::ExternalReversalRequired
        }
        ProcessorChargeRole::Additional => ProcessorChargeProgression::ReconciliationRequired,
    }
}

pub(super) fn initial_charge_state_code(
    role: ProcessorChargeRole,
    progression: ProcessorChargeProgression,
    transaction_id: Option<&str>,
) -> Option<ProcessorChargeStateCode> {
    match (role, progression, transaction_id) {
        (
            ProcessorChargeRole::Primary,
            ProcessorChargeProgression::ExternalReversalRequired,
            Some(_),
        ) => Some(ProcessorChargeStateCode::ExternalReversalRequired),
        (
            ProcessorChargeRole::Additional,
            ProcessorChargeProgression::ExternalReversalRequired,
            Some(_),
        ) => Some(ProcessorChargeStateCode::AdditionalApprovedChargeIdentified),
        (_, ProcessorChargeProgression::ReconciliationRequired, None) => {
            Some(ProcessorChargeStateCode::TransactionIdentityRequired)
        }
        (
            ProcessorChargeRole::Primary,
            ProcessorChargeProgression::ReconciliationRequired,
            Some(_),
        ) => Some(ProcessorChargeStateCode::ApprovedChargeWaitingForApplication),
        (
            ProcessorChargeRole::Additional,
            ProcessorChargeProgression::ReconciliationRequired,
            Some(_),
        ) => Some(ProcessorChargeStateCode::ZeroAmountAdditionalApprovedCharge),
        _ => None,
    }
}

pub(super) fn parse_role(value: &str) -> Result<ProcessorChargeRole, ProcessorChargeStoreError> {
    match value {
        "primary" => Ok(ProcessorChargeRole::Primary),
        "additional" => Ok(ProcessorChargeRole::Additional),
        _ => Err(ProcessorChargeStoreError::InvalidState(
            INVALID_CHARGE_STATE,
        )),
    }
}

pub(super) fn is_transient(error: &ProcessorChargeStoreError) -> bool {
    let database_error = match error {
        ProcessorChargeStoreError::Sql(sqlx::Error::Database(error))
        | ProcessorChargeStoreError::Attempt(PaymentAttemptStoreError::Sql(
            sqlx::Error::Database(error),
        )) => error,
        _ => return false,
    };
    matches!(
        database_error.code().as_deref(),
        Some("40001" | "40P01" | "55P03" | "57014")
    )
}

pub(super) fn map_operator_error(error: OperatorReviewError) -> ProcessorChargeStoreError {
    match error {
        OperatorReviewError::Sql(error) => ProcessorChargeStoreError::Sql(error),
        OperatorReviewError::InvalidState(message) => {
            ProcessorChargeStoreError::InvalidState(message)
        }
        OperatorReviewError::Host(_)
        | OperatorReviewError::ManualFailureHost(_)
        | OperatorReviewError::BillingTransaction(_)
        | OperatorReviewError::BillingEvent(_) => {
            ProcessorChargeStoreError::InvalidState(INVALID_CHARGE_STATE)
        }
    }
}
