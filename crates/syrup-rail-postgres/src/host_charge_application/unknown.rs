use super::*;
use syrup_rail::{ExternalReversalAttestation, ExternalReversalKind, PaymentReversalKind};

pub(super) async fn resolve_host_charge_unknown(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    evidence: &ProcessorEvidence,
    cooldown: Option<(&GatewayProviderKey, RateLimitCooldown)>,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    if let Some((provider_key, cooldown)) = cooldown {
        commit_host_charge_cooldown(pool, reservation, provider_key, cooldown).await?;
    }
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    let (payment, reversal) = record_unknown(&mut transaction, reservation, evidence).await?;
    if reversal.is_none() {
        transaction.commit().await?;
        return Ok(payment);
    }
    // A verified reversal also releases the host target. Restart in the target-first
    // lock order and revalidate the exact sale before committing either change.
    transaction.rollback().await?;
    settle_identified_host_reversal(pool, targets, reservation, evidence).await
}

/// Select the target transition before taking host locks. Final application verifies
/// the attestation again while holding the target and attempt locks.
pub(super) async fn has_attested_sale_for_resolution(
    connection: &mut PgConnection,
    identity: syrup_rail::PaymentAttemptIdentity,
    id: &syrup_rail::GatewayTransactionId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (
        SELECT 1 FROM billing_external_reversal_attestations r JOIN billing_payment_attempts a ON a.id = r.attempt_id
        WHERE r.attempt_id = $1 AND r.gateway_transaction_id = $2 AND a.billing_scope_id = $3
            AND a.status IN ('pending', 'unknown', 'review_required')
            AND coalesce(public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id), $2) = $2
    )").bind(identity.attempt_id().as_uuid()).bind(id.expose()).bind(identity.billing_scope_id().as_uuid())
        .fetch_one(connection).await
}

pub(super) async fn settle_identified_host_reversal(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    evidence: &ProcessorEvidence,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    let identity = reservation.identity();
    let target = reservation.snapshot().target_id();
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    targets
        .preflight_target(
            &mut transaction,
            &crate::HostChargeTargetReservation::new(
                identity.billing_scope_id(),
                identity.subscriber_id(),
                target,
                reservation.request().idempotency_key().clone(),
            ),
        )
        .await?;
    let attempt = lock_expected_host_charge(&mut transaction, reservation).await?;
    if attempt.status().is_terminal() {
        transaction.rollback().await?;
        return Ok(HostChargePaymentResult::new(attempt)?);
    }
    let reconciled = reconcile_non_approved_evidence(&attempt, evidence);
    let diagnostics = reconciled.identity_conflict_diagnostics();
    let reversal = persist_attempt_transition(
        &mut transaction,
        &attempt,
        &reconciled.evidence,
        AttemptTransition::Resolved {
            status: AttemptResolutionStatus::Unknown,
            resolution_code: None,
        },
    )
    .await
    .map_err(map_attempt_transition_error)?;
    let Some(reversal) = reversal else {
        // The attempt changed between transactions. Roll back the speculative write.
        transaction.rollback().await?;
        return Ok(append_host_observation_diagnostics(
            HostChargePaymentResult::new(attempt)?,
            &diagnostics,
        ));
    };
    let kind = match reversal.kind() {
        ExternalReversalKind::Refund => PaymentReversalKind::Refunded,
        ExternalReversalKind::Void => PaymentReversalKind::Voided,
    };
    let outcome = targets
        .apply_transition(
            &mut transaction,
            HostChargeTargetTransition::new(
                identity.billing_scope_id(),
                identity.subscriber_id(),
                identity.attempt_id(),
                target,
                HostChargeTargetTransitionKind::ReleasedAfterExternalReversal { kind },
                reversal.attested_at(),
            ),
        )
        .await?;
    if !outcome.is_applied()
        && !matches!(
            outcome,
            HostChargeTargetTransitionOutcome::Unchanged {
                reason: syrup_rail::HostChargeTargetNoChange::ReleaseUnsafe
            }
        )
    {
        return Err(HostChargeApplicationError::InvalidState(
            "host target refused the identified external reversal",
        ));
    }
    let current = reload_payment_attempt(&mut transaction, &attempt).await?;
    transaction.commit().await?;
    Ok(append_host_observation_diagnostics(
        HostChargePaymentResult::new(current)?,
        &diagnostics,
    ))
}

async fn record_unknown(
    connection: &mut PgConnection,
    reservation: &HostChargeReservation,
    evidence: &ProcessorEvidence,
) -> Result<
    (HostChargePaymentResult, Option<ExternalReversalAttestation>),
    HostChargeApplicationError,
> {
    let attempt = lock_expected_host_charge(connection, reservation).await?;
    let reconciled = reconcile_non_approved_evidence(&attempt, evidence);
    let diagnostics = reconciled.identity_conflict_diagnostics();
    let mut reversal = None;
    if !attempt.status().is_terminal() {
        let evidence = &reconciled.evidence;
        reversal = persist_attempt_transition(
            connection,
            &attempt,
            evidence,
            AttemptTransition::Resolved {
                status: AttemptResolutionStatus::Unknown,
                resolution_code: None,
            },
        )
        .await
        .map_err(map_attempt_transition_error)?;
        if reversal.is_none() && evidence.indicates_approved_payment() {
            observe_processor_charge(
                connection,
                &attempt,
                evidence,
                ProcessorChargeProgression::Pending,
            )
            .await?;
        }
    }
    let attempt = reload_payment_attempt(connection, &attempt).await?;
    Ok((
        append_host_observation_diagnostics(HostChargePaymentResult::new(attempt)?, &diagnostics),
        reversal,
    ))
}
