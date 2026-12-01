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
    let (payment, current) = record_unknown(&mut transaction, reservation, evidence).await?;
    if let Some(reversal) = current {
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
    }
    transaction.commit().await?;
    Ok(payment)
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
