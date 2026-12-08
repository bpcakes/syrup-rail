use sqlx::{PgConnection, Row, postgres::PgRow};
use syrup_rail::{
    ActorId, BillingScopeId, ChargeAmount, CurrencyCode, ExternalReversalAttestation,
    ExternalReversalKind, ExternalReversalReason, GatewayAccountId, GatewayConfigurationId,
    GatewayOrderId, GatewayTransactionId, Money, PaymentAttempt, PaymentAttemptId,
    PaymentAttemptKind, PaymentResolutionCode, ProcessorCharge, ProcessorChargeId,
    ProcessorChargeProgression, ProcessorChargeRole, ProcessorChargeStateCode,
};
use uuid::Uuid;

use crate::{
    attempts::processor_evidence_from_row,
    operator_review::{INVALID_OPERATOR_STATE, OperatorReviewError},
};

/// SQL predicate matching `attestation_matches_source` for read projections and queue filters.
macro_rules! verified_attestation_sql {
    ($attempt:literal, $charge:literal, $attestation:literal) => {
        concat!(
            $attestation, ".processor_charge_id = ", $charge, ".id",
            " AND ", $attestation, ".attempt_id = ", $attempt, ".id",
            " AND ", $charge, ".attempt_id = ", $attempt, ".id",
            " AND ", $charge, ".billing_scope_id = ", $attempt, ".billing_scope_id",
            " AND ", $charge, ".attempt_kind = ", $attempt, ".attempt_kind",
            " AND ", $charge, ".attempt_kind IN ('host_charge', 'subscription_initial', 'subscription_renewal', 'subscription_recovery')",
            " AND ", $attestation, ".final_resolution_code = CASE WHEN ", $attempt, ".attempt_kind = 'subscription_initial'",
            " THEN CASE ", $attestation, ".reversal_kind WHEN 'refund' THEN 'subscription_initial_externally_refunded'",
            " WHEN 'void' THEN 'subscription_initial_externally_voided' END",
            " ELSE CASE ", $attestation, ".reversal_kind WHEN 'refund' THEN 'processor_charge_externally_refunded'",
            " WHEN 'void' THEN 'processor_charge_externally_voided' END END",
            " AND (", $attempt, ".gateway_account_id, ", $attempt, ".gateway_configuration_id, ",
            $attempt, ".gateway_order_id, ", $attempt, ".amount_cents, ", $attempt, ".currency) = (",
            $attestation, ".gateway_account_id, ", $attestation, ".gateway_configuration_id, ",
            $attestation, ".gateway_order_id, ", $attestation, ".amount_cents, ", $attestation, ".currency)",
            " AND (", $charge, ".gateway_account_id, ", $charge, ".gateway_order_id, ",
            $charge, ".amount_cents, ", $charge, ".currency, ", $charge, ".gateway_transaction_id, ",
            $charge, ".gateway_payment_method_reference, ", $charge, ".gateway_response, ",
            $charge, ".gateway_response_code, ", $charge, ".gateway_response_text, ",
            $charge, ".gateway_condition, ", $charge, ".payment_type, ", $charge, ".card_brand, ",
            $charge, ".card_last4, ", $charge, ".card_exp_month, ", $charge, ".card_exp_year)",
            " IS NOT DISTINCT FROM (",
            $attestation, ".gateway_account_id, ", $attestation, ".gateway_order_id, ",
            $attestation, ".amount_cents, ", $attestation, ".currency, ", $attestation, ".gateway_transaction_id, ",
            $attestation, ".gateway_payment_method_reference, ", $attestation, ".gateway_response, ",
            $attestation, ".gateway_response_code, ", $attestation, ".gateway_response_text, ",
            $attestation, ".gateway_condition, ", $attestation, ".payment_type, ", $attestation, ".card_brand, ",
            $attestation, ".card_last4, ", $attestation, ".card_exp_month, ", $attestation, ".card_exp_year)"
        )
    };
}
pub(crate) use verified_attestation_sql;

/// SQL predicate matching `AttemptSaleAttestation::Unverified` on a failed external-reversal row.
macro_rules! unverified_failed_reversal_sql {
    ($attempt:literal) => {
        concat!(
            "(",
            $attempt,
            ".status = 'failed' AND ",
            $attempt,
            ".resolution_code IN (",
            "'processor_charge_externally_refunded', ",
            "'processor_charge_externally_voided', ",
            "'subscription_initial_externally_refunded', ",
            "'subscription_initial_externally_voided')",
            " AND NOT EXISTS (",
            "SELECT 1 FROM billing_processor_charges AS verified_c ",
            "INNER JOIN billing_external_reversal_attestations AS verified_r ON ",
            $crate::processor_charge_persistence::verified_attestation_sql!(
                $attempt,
                "verified_c",
                "verified_r"
            ),
            " WHERE public.billing_canonical_gateway_transaction_id(",
            "verified_c.gateway_transaction_id) IS NOT NULL",
            " AND verified_r.final_resolution_code = ",
            $attempt,
            ".resolution_code",
            " AND COALESCE(public.billing_canonical_gateway_transaction_id(",
            $attempt,
            ".gateway_transaction_id) = verified_r.gateway_transaction_id, ",
            "verified_c.charge_role = 'primary')))"
        )
    };
}
pub(crate) use unverified_failed_reversal_sql;

pub(crate) async fn lock_processor_charge(
    connection: &mut PgConnection,
    charge_id: ProcessorChargeId,
) -> Result<Option<ProcessorCharge>, OperatorReviewError> {
    let row = sqlx::query(
        r#"
        SELECT id, attempt_id, billing_scope_id, gateway_account_id,
            gateway_order_id, attempt_kind, amount_cents, currency,
            charge_role, progression_state, state_code,
            gateway_transaction_id, gateway_payment_method_reference,
            gateway_response, gateway_response_code, gateway_response_text,
            gateway_condition, payment_type, card_brand, card_last4,
            card_exp_month, card_exp_year, observed_at
        FROM billing_processor_charges WHERE id = $1 FOR UPDATE
        "#,
    )
    .bind(charge_id.as_uuid())
    .fetch_optional(connection)
    .await?;
    row.as_ref().map(processor_charge_from_row).transpose()
}

pub(crate) fn processor_charge_from_row(
    row: &PgRow,
) -> Result<ProcessorCharge, OperatorReviewError> {
    let attempt_id = PaymentAttemptId::new(row.try_get("attempt_id")?);
    let currency = CurrencyCode::new(&row.try_get::<String, _>("currency")?)
        .map_err(|_| OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let amount = Money::new(row.try_get("amount_cents")?, currency)
        .map_err(|_| OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let order = row.try_get::<String, _>("gateway_order_id")?;
    let gateway_order_id = GatewayOrderId::from_generated_attempt(&order, attempt_id)
        .or_else(|_| GatewayOrderId::from_correlation(&order))
        .map_err(|_| OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    Ok(ProcessorCharge::new(
        ProcessorChargeId::new(row.try_get("id")?),
        attempt_id,
        BillingScopeId::new(row.try_get("billing_scope_id")?),
        GatewayAccountId::new(row.try_get("gateway_account_id")?),
        gateway_order_id,
        parse_kind(&row.try_get::<String, _>("attempt_kind")?)?,
        amount,
        parse_role(&row.try_get::<String, _>("charge_role")?)?,
        parse_progression(&row.try_get::<String, _>("progression_state")?)?,
        row.try_get::<Option<String>, _>("state_code")?
            .as_deref()
            .map(parse_charge_state_code)
            .transpose()?,
        processor_evidence_from_row(row).map_err(|_| {
            OperatorReviewError::InvalidState("operator charge evidence is invalid")
        })?,
        row.try_get("observed_at")?,
    ))
}

pub(crate) async fn attestation_by_charge(
    connection: &mut PgConnection,
    charge_id: Uuid,
) -> Result<Option<ExternalReversalAttestation>, OperatorReviewError> {
    let row = sqlx::query(
        r#"
        SELECT processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
            prior_resolution_code, final_resolution_code,
            gateway_account_id, gateway_configuration_id, gateway_order_id,
            amount_cents, currency, gateway_transaction_id,
            gateway_payment_method_reference, gateway_response, gateway_response_code,
            gateway_response_text, gateway_condition, payment_type, card_brand,
            card_last4, card_exp_month, card_exp_year, attested_at
        FROM billing_external_reversal_attestations
        WHERE processor_charge_id = $1 FOR UPDATE
        "#,
    )
    .bind(charge_id)
    .fetch_optional(connection)
    .await?;
    row.as_ref().map(attestation_from_row).transpose()
}

fn attestation_from_row(row: &PgRow) -> Result<ExternalReversalAttestation, OperatorReviewError> {
    let attempt_id = PaymentAttemptId::new(row.try_get("attempt_id")?);
    let order = row.try_get::<String, _>("gateway_order_id")?;
    let order = GatewayOrderId::from_generated_attempt(&order, attempt_id)
        .or_else(|_| GatewayOrderId::from_correlation(&order))
        .map_err(|_| {
            OperatorReviewError::InvalidState("operator attestation order identity is invalid")
        })?;
    let currency = CurrencyCode::new(&row.try_get::<String, _>("currency")?).map_err(|_| {
        OperatorReviewError::InvalidState("operator attestation currency is invalid")
    })?;
    Ok(ExternalReversalAttestation::new(
        ProcessorChargeId::new(row.try_get("processor_charge_id")?),
        attempt_id,
        ActorId::new(row.try_get("actor_id")?),
        parse_reversal_kind(&row.try_get::<String, _>("reversal_kind")?).map_err(|_| {
            OperatorReviewError::InvalidState("operator attestation reversal kind is invalid")
        })?,
        ExternalReversalReason::new(row.try_get::<String, _>("reason")?).map_err(|_| {
            OperatorReviewError::InvalidState("operator attestation reason is invalid")
        })?,
        row.try_get("prior_resolution_code")?,
        PaymentResolutionCode::try_from(
            row.try_get::<String, _>("final_resolution_code")?.as_str(),
        )
        .map_err(|_| {
            OperatorReviewError::InvalidState("operator attestation final resolution is invalid")
        })?,
        GatewayAccountId::new(row.try_get("gateway_account_id")?),
        GatewayConfigurationId::new(row.try_get("gateway_configuration_id")?),
        order,
        ChargeAmount::new(row.try_get("amount_cents")?, currency).map_err(|_| {
            OperatorReviewError::InvalidState("operator attestation amount is invalid")
        })?,
        GatewayTransactionId::new(row.try_get::<String, _>("gateway_transaction_id")?).map_err(
            |_| {
                OperatorReviewError::InvalidState(
                    "operator attestation transaction identity is invalid",
                )
            },
        )?,
        processor_evidence_from_row(row).map_err(|_| {
            OperatorReviewError::InvalidState("operator attestation evidence is invalid")
        })?,
        row.try_get("attested_at")?,
    ))
}

/// The charge is locked by the caller. Rebuild historical queue state from
/// the immutable attestation before making a new classification.
pub(crate) async fn restore_attested_charge(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Option<ProcessorChargeStateCode>, OperatorReviewError> {
    let Some(attestation) = attestation_by_charge(connection, id).await? else {
        return Ok(None);
    };
    let charge = lock_processor_charge(connection, ProcessorChargeId::new(id))
        .await?
        .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let attempt = crate::attempts::find_payment_attempt_by_id_on_connection(
        connection,
        charge.billing_scope_id(),
        charge.attempt_id(),
    )
    .await?
    .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    if !verify_attested_charge(connection, &attestation, &attempt, &charge).await? {
        return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE));
    }
    parse_charge_state_code(attestation.prior_resolution_code()).map(Some)
}

pub(crate) fn reversal_storage_error(error: OperatorReviewError) -> sqlx::Error {
    match error {
        OperatorReviewError::Sql(error) => error,
        _ => sqlx::Error::Protocol(INVALID_OPERATOR_STATE.to_owned()),
    }
}

/// Verify immutable evidence before restoring the attested charge disposition and reason.
/// Callers hold the charge and attestation locks.
pub(crate) async fn verify_attested_charge(
    connection: &mut PgConnection,
    attestation: &ExternalReversalAttestation,
    attempt: &PaymentAttempt,
    charge: &ProcessorCharge,
) -> Result<bool, OperatorReviewError> {
    if !attestation_matches_source(attestation, attempt, charge) {
        return Ok(false);
    }
    let stored_evidence_matches: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS (
            SELECT 1
            FROM billing_processor_charges AS c
            INNER JOIN billing_payment_attempts AS a ON a.id = c.attempt_id
            INNER JOIN billing_external_reversal_attestations AS r
                ON r.processor_charge_id = c.id
            WHERE c.id = $1 AND ",
        verified_attestation_sql!("a", "c", "r"),
        ")"
    ))
    .bind(charge.id().as_uuid())
    .fetch_one(&mut *connection)
    .await?;
    if !stored_evidence_matches {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE billing_processor_charges SET progression_state = 'externally_reversed',
            state_code = $2, externally_reversed_at = $3,
            updated_at = clock_timestamp()
        WHERE id = $1
            AND (progression_state <> 'externally_reversed'
                OR state_code IS DISTINCT FROM $2
                OR externally_reversed_at IS DISTINCT FROM $3)",
    )
    .bind(charge.id().as_uuid())
    .bind(attestation.prior_resolution_code())
    .bind(attestation.attested_at())
    .execute(connection)
    .await?;
    Ok(true)
}

pub(crate) fn charge_matches_attempt(charge: &ProcessorCharge, attempt: &PaymentAttempt) -> bool {
    let identity = attempt.identity();
    charge.attempt_id() == identity.attempt_id()
        && charge.billing_scope_id() == identity.billing_scope_id()
        && charge.gateway_account_id() == identity.gateway_account_id()
        && charge.attempt_kind() == attempt.kind()
        && charge.gateway_order_id() == attempt.request().gateway_order_id()
        && charge.amount() == attempt.request().amount()
}

fn attestation_matches_source(
    attestation: &ExternalReversalAttestation,
    attempt: &PaymentAttempt,
    charge: &ProcessorCharge,
) -> bool {
    attestation.processor_charge_id() == charge.id()
        && charge_matches_attempt(charge, attempt)
        && attestation.attempt_id() == attempt.identity().attempt_id()
        && attestation.gateway_account_id() == attempt.identity().gateway_account_id()
        && attestation.gateway_configuration_id() == attempt.identity().gateway_configuration_id()
        && attestation.gateway_order_id() == attempt.request().gateway_order_id()
        && attestation.amount().money() == charge.amount()
        && Some(attestation.gateway_transaction_id()) == charge.evidence().transaction_id()
        && attestation.processor_evidence() == charge.evidence()
        && attestation.final_resolution_code()
            == expected_final_resolution_code(attempt.kind(), attestation.kind())
}

pub(crate) fn expected_prior_resolution_code(
    attempt: &PaymentAttempt,
    charge: &ProcessorCharge,
) -> &'static str {
    if charge.role() == ProcessorChargeRole::Primary {
        // The charge can acquire a more specific reason while its attempt is locked.
        // On replay, the charge still carries the reason saved in the attestation.
        let charge_reason = match charge.state_code() {
            Some(ProcessorChargeStateCode::PaymentResolution(reason)) => Some(reason),
            _ => None,
        };
        let attempt_reason =
            crate::processor_charges::is_attempt_sale(attempt, charge.role(), charge.evidence())
                .then(|| attempt.state().resolution_code())
                .flatten();
        for reason in [charge_reason, attempt_reason].into_iter().flatten() {
            match (charge.attempt_kind(), reason) {
                (
                    PaymentAttemptKind::SubscriptionInitial,
                    PaymentResolutionCode::SubscriptionInitialCurrentGrantConflict,
                )
                | (
                    PaymentAttemptKind::SubscriptionInitial
                    | PaymentAttemptKind::SubscriptionRenewal
                    | PaymentAttemptKind::SubscriptionRecovery,
                    PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
                ) => return reason.as_str(),
                _ => {}
            }
        }
    }
    ProcessorChargeStateCode::ExternalReversalRequired.as_str()
}

pub(crate) fn expected_final_resolution_code(
    attempt_kind: PaymentAttemptKind,
    kind: ExternalReversalKind,
) -> PaymentResolutionCode {
    match (attempt_kind, kind) {
        (PaymentAttemptKind::SubscriptionInitial, ExternalReversalKind::Refund) => {
            PaymentResolutionCode::SubscriptionInitialExternallyRefunded
        }
        (PaymentAttemptKind::SubscriptionInitial, ExternalReversalKind::Void) => {
            PaymentResolutionCode::SubscriptionInitialExternallyVoided
        }
        (_, ExternalReversalKind::Refund) => {
            PaymentResolutionCode::ProcessorChargeExternallyRefunded
        }
        (_, ExternalReversalKind::Void) => PaymentResolutionCode::ProcessorChargeExternallyVoided,
    }
}

pub(crate) fn parse_kind(value: &str) -> Result<PaymentAttemptKind, OperatorReviewError> {
    value
        .parse()
        .map_err(|_| OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))
}

pub(crate) fn parse_role(value: &str) -> Result<ProcessorChargeRole, OperatorReviewError> {
    match value {
        "primary" => Ok(ProcessorChargeRole::Primary),
        "additional" => Ok(ProcessorChargeRole::Additional),
        _ => Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE)),
    }
}

/// Projects the highest-priority charge and sale attestation match returned by the attempt snapshot.
pub(crate) fn attempt_charge_snapshot(
    charge: Option<&[Option<String>]>,
    status: syrup_rail::PaymentAttemptStatus,
    resolution_code: Option<PaymentResolutionCode>,
) -> Result<
    (
        syrup_rail::AttemptChargeDisposition,
        syrup_rail::AttemptSaleAttestation,
    ),
    OperatorReviewError,
> {
    use syrup_rail::{
        ApprovalPark, AttemptChargeDisposition, AttemptSaleAttestation, ChargeReversalReview,
        PaymentAttemptStatus, PaymentResolutionCategory,
    };
    let requires_verified_reversal = status == PaymentAttemptStatus::Failed
        && resolution_code
            .is_some_and(|code| code.category() == PaymentResolutionCategory::ExternallyReversed);
    let Some(charge) = charge else {
        let attestation = if requires_verified_reversal {
            AttemptSaleAttestation::Unverified
        } else {
            AttemptSaleAttestation::Unobserved
        };
        return Ok((AttemptChargeDisposition::Unobserved, attestation));
    };
    let [Some(state), Some(role), code, unresolved, attested_sale] = charge else {
        return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE));
    };
    let attestation = match attested_sale.as_deref() {
        Some("verified") => AttemptSaleAttestation::Verified,
        None if requires_verified_reversal => AttemptSaleAttestation::Unverified,
        None => AttemptSaleAttestation::Unobserved,
        Some(_) => return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE)),
    };
    let disposition = match parse_progression(state)? {
        ProcessorChargeProgression::Pending
        | ProcessorChargeProgression::ReconciliationRequired => {
            AttemptChargeDisposition::Unresolved {
                reversal_review: None,
            }
        }
        ProcessorChargeProgression::Applied | ProcessorChargeProgression::ExternallyReversed => {
            AttemptChargeDisposition::Settled
        }
        ProcessorChargeProgression::ExternalReversalRequired => {
            let review = match parse_role(role)? {
                ProcessorChargeRole::Additional => ChargeReversalReview::Additional,
                ProcessorChargeRole::Primary => {
                    let category = match code.as_deref().map(parse_charge_state_code).transpose()? {
                        Some(ProcessorChargeStateCode::PaymentResolution(reason)) => {
                            Some(reason.category())
                        }
                        _ => None,
                    };
                    ChargeReversalReview::Primary(match category {
                        Some(PaymentResolutionCategory::ParkedApproval(park)) => park,
                        _ => ApprovalPark::ChargeReversalRequired,
                    })
                }
            };
            if unresolved.is_some() {
                AttemptChargeDisposition::Unresolved {
                    reversal_review: Some(review),
                }
            } else {
                AttemptChargeDisposition::ReversalRequired(review)
            }
        }
    };
    Ok((disposition, attestation))
}

pub(crate) fn parse_progression(
    value: &str,
) -> Result<ProcessorChargeProgression, OperatorReviewError> {
    match value {
        "pending" => Ok(ProcessorChargeProgression::Pending),
        "reconciliation_required" => Ok(ProcessorChargeProgression::ReconciliationRequired),
        "external_reversal_required" => Ok(ProcessorChargeProgression::ExternalReversalRequired),
        "applied" => Ok(ProcessorChargeProgression::Applied),
        "externally_reversed" => Ok(ProcessorChargeProgression::ExternallyReversed),
        _ => Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE)),
    }
}

pub(crate) fn parse_reversal_kind(
    value: &str,
) -> Result<ExternalReversalKind, OperatorReviewError> {
    match value {
        "refund" => Ok(ExternalReversalKind::Refund),
        "void" => Ok(ExternalReversalKind::Void),
        _ => Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE)),
    }
}

pub(crate) fn parse_charge_state_code(
    value: &str,
) -> Result<ProcessorChargeStateCode, OperatorReviewError> {
    match value {
        "processor_charge_external_reversal_required" => {
            return Ok(ProcessorChargeStateCode::ExternalReversalRequired);
        }
        "additional_approved_charge_identified" => {
            return Ok(ProcessorChargeStateCode::AdditionalApprovedChargeIdentified);
        }
        "processor_charge_transaction_identity_required" => {
            return Ok(ProcessorChargeStateCode::TransactionIdentityRequired);
        }
        "approved_charge_waiting_for_application" => {
            return Ok(ProcessorChargeStateCode::ApprovedChargeWaitingForApplication);
        }
        "zero_amount_additional_approved_charge" => {
            return Ok(ProcessorChargeStateCode::ZeroAmountAdditionalApprovedCharge);
        }
        _ => {}
    }
    PaymentResolutionCode::try_from(value)
        .map(ProcessorChargeStateCode::PaymentResolution)
        .map_err(|_| OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))
}
