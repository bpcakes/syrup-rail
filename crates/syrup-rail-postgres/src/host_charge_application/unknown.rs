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

pub(super) async fn settle_identified_host_reversal(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    evidence: &ProcessorEvidence,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    let attempt = lock_target_and_attempt(&mut transaction, targets, reservation).await?;
    let reconciled = reconcile_non_approved_evidence(&attempt, evidence);
    let diagnostics = reconciled.identity_conflict_diagnostics();
    if attempt.status().is_terminal() {
        transaction.rollback().await?;
        return Ok(append_host_observation_diagnostics(
            HostChargePaymentResult::new(attempt)?,
            &diagnostics,
        ));
    }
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
    release_attested_sale(&mut transaction, targets, reservation, &reversal).await?;
    let current = reload_payment_attempt(&mut transaction, &attempt).await?;
    transaction.commit().await?;
    Ok(append_host_observation_diagnostics(
        HostChargePaymentResult::new(current)?,
        &diagnostics,
    ))
}

/// FOR UPDATE fences independent charge inserts before a host release can inspect the ledger.
pub(super) async fn lock_target_and_attempt(
    connection: &mut PgConnection,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
) -> Result<PaymentAttempt, HostChargeApplicationError> {
    let identity = reservation.identity();
    targets
        .preflight_target(
            connection,
            &crate::HostChargeTargetReservation::new(
                identity.billing_scope_id(),
                identity.subscriber_id(),
                reservation.snapshot().target_id(),
                reservation.request().idempotency_key().clone(),
            ),
        )
        .await?;
    lock_host_charge_for_resolution(connection, reservation).await
}

pub(super) async fn apply_release_before_submission(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    effective_at: DateTime<Utc>,
) -> Result<(PaymentAttempt, Option<HostChargeTargetTransitionOutcome>), HostChargeApplicationError>
{
    let identity = reservation.identity();
    let target_id = reservation.snapshot().target_id();
    let mut savepoint = sqlx::Acquire::begin(&mut **transaction).await?;
    let released = targets
        .apply_transition(
            &mut savepoint,
            HostChargeTargetTransition::new(
                identity.billing_scope_id(),
                identity.subscriber_id(),
                identity.attempt_id(),
                target_id,
                HostChargeTargetTransitionKind::ReleasedBeforeSubmission,
                effective_at,
            ),
        )
        .await?;
    crate::host_charges::lock_host_attempts_for_release(
        &mut savepoint,
        identity.billing_scope_id(),
        identity.subscriber_id(),
        target_id,
    )
    .await?;
    if crate::host_charges::target_has_unverified_host_charge_reversal(
        &mut savepoint,
        &crate::HostChargeLedgerAdmissionQuery::new(
            identity.billing_scope_id(),
            identity.subscriber_id(),
            target_id,
            crate::HostChargeLedgerAdmissionMode::Release,
        ),
    )
    .await?
    {
        savepoint.rollback().await?;
        let attempt = lock_host_charge_for_resolution(transaction, reservation).await?;
        return Ok((attempt, None));
    }
    let attempt = lock_host_charge_for_resolution(&mut savepoint, reservation).await?;
    savepoint.commit().await?;
    Ok((attempt, Some(released)))
}

pub(super) async fn release_attested_sale(
    connection: &mut PgConnection,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    reversal: &ExternalReversalAttestation,
) -> Result<(), HostChargeApplicationError> {
    let identity = reservation.identity();
    let target = reservation.snapshot().target_id();
    crate::host_charges::lock_host_attempts_for_release(
        connection,
        identity.billing_scope_id(),
        identity.subscriber_id(),
        target,
    )
    .await?;
    if crate::host_charges::target_has_unverified_host_charge_reversal(
        connection,
        &crate::HostChargeLedgerAdmissionQuery::new(
            identity.billing_scope_id(),
            identity.subscriber_id(),
            target,
            crate::HostChargeLedgerAdmissionMode::Release,
        ),
    )
    .await?
    {
        return Ok(());
    }
    let kind = match reversal.kind() {
        ExternalReversalKind::Refund => PaymentReversalKind::Refunded,
        ExternalReversalKind::Void => PaymentReversalKind::Voided,
    };
    let outcome = targets
        .apply_transition(
            connection,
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
    Ok(())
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
