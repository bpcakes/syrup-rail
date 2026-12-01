use super::*;

pub(super) async fn park_host_charge_approved(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    approved: &ApprovedProcessorEvidence,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    let evidence = approved.evidence();
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    unknown::lock_resolution_target(&mut transaction, targets, reservation).await?;
    let attempt = lock_expected_host_charge(&mut transaction, reservation).await?;
    if let Some(payment) =
        retain_existing_host_approval(&mut transaction, targets, reservation, &attempt, approved)
            .await?
    {
        transaction.commit().await?;
        return Ok(payment);
    }
    let progression = if evidence.transaction_id().is_some() {
        ProcessorChargeProgression::ExternalReversalRequired
    } else {
        ProcessorChargeProgression::ReconciliationRequired
    };
    let observation =
        observe_charge_for_review(&mut transaction, &attempt, evidence, progression).await?;
    let payment = match observation {
        ObservedCharge::Owned(charge) => {
            park_locked_attempt(
                &mut transaction,
                &attempt,
                charge,
                evidence,
                None,
                APPROVED_STORAGE_FAILURE_TEXT,
            )
            .await?;
            host_charge_result_after_observation(
                &mut transaction,
                attempt.identity(),
                charge.id,
                approved,
            )
            .await?
        }
        ObservedCharge::OwnedByOtherAttempt => HostChargePaymentResult::new(
            crate::enrollment_application::park_foreign_approval(&mut transaction, &attempt)
                .await?,
        )?,
    };
    transaction.commit().await?;
    Ok(payment)
}

pub(super) async fn durably_park_host_charge_approved(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    approved_evidence: &ApprovedProcessorEvidence,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    let evidence = approved_evidence.evidence();
    if let Ok(payment) =
        park_host_charge_approved(pool, targets, reservation, approved_evidence).await
    {
        return Ok(payment);
    }
    let observation = crate::processor_charges::store_compensating_observation(
        pool,
        reservation.identity().attempt_id(),
        reservation.request().gateway_order_id(),
        evidence,
    )
    .await?;
    host_charge_result_after_observation(
        &mut *pool.acquire().await?,
        reservation.identity(),
        observation.owned_id()?,
        approved_evidence,
    )
    .await
}

pub(super) async fn host_charge_result_after_observation(
    connection: &mut PgConnection,
    identity: syrup_rail::PaymentAttemptIdentity,
    charge_id: uuid::Uuid,
    approved: &ApprovedProcessorEvidence,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    let snapshot =
        crate::processor_charges::attempt_with_observed_charge(connection, identity, charge_id)
            .await?;
    let observation = snapshot.observation(approved);
    Ok(HostChargePaymentResult::with_approval_observation(
        snapshot.attempt,
        observation,
    )?)
}
