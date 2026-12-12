use super::*;
use crate::test_support::assert_attempt_billing_address;

async fn make_recovery_due(fixture: &ApplicationFixture) -> Result<(), Box<dyn Error>> {
    let (subscription_id, _) = enroll_with(
        fixture,
        "address-recovery-initial",
        named_contact(None),
        "txn_address_initial",
        "vault_address_initial",
    )
    .await?;
    make_renewal_due(&fixture.database.pool, subscription_id).await?;
    sqlx::query("UPDATE billing_subscriptions SET status = 'past_due' WHERE id = $1")
        .bind(subscription_id.as_uuid())
        .execute(&fixture.database.pool)
        .await?;

    Ok(())
}

async fn reserve_recovery(
    fixture: &ApplicationFixture,
    command: &RecoverSubscriptionPayment,
    gateway: &syrup_rail::ResolvedGateway,
) -> Result<(syrup_rail::SubscriptionRecoveryReservation, PaymentAttempt), Box<dyn Error>> {
    let mut transaction = fixture.database.pool.begin().await?;
    let (reservation, reserved) = match reserve_subscription_recovery_in_transaction(
        &mut transaction,
        command,
        gateway,
        GatewayAccountMode::Live,
    )
    .await?
    {
        SubscriptionRecoveryReservationOutcome::Reserved(reservation, attempt) => {
            (*reservation, *attempt)
        }
        other => panic!("expected addressed recovery reservation, got {other:?}"),
    };
    transaction.commit().await?;
    Ok((reservation, reserved))
}

#[tokio::test]
async fn recovery_persists_billing_address_and_rejects_changed_address_replay()
-> Result<(), Box<dyn Error>> {
    let fixture = enrollment_fixture("address_recovery").build().await?;
    let result = async {
        make_recovery_due(&fixture).await?;
        let home = address("10 Recovery St");
        let command = |address| {
            RecoverSubscriptionPayment::new(
                context(&fixture, "address-recovery", named_contact(Some(address))),
                fixture.command.plan_key().clone(),
            )
        };
        let original = command(home.clone());
        let outcome =
            approved_outcome_with_reference(Some("txn_address_recovery"), "vault_address_recovery");
        let gateway = Arc::new(ScriptedGateway::new(Ok(outcome.clone())));
        let resolved = scripted_resolved_gateway(fixture.gateway_account, Arc::clone(&gateway));
        let service = service(&fixture, &gateway);
        let (reservation, reserved) = reserve_recovery(&fixture, &original, &resolved).await?;
        let loaded = assert_attempt_billing_address(
            &fixture.database.pool,
            original.billing_scope_id(),
            original.attempt_id(),
            &home,
        )
        .await?;
        assert_eq!(loaded, reserved);
        assert!(loaded.state().timestamps().submitted_at().is_none());

        let same = command(home.clone());
        assert_ne!(same.attempt_id(), original.attempt_id());
        let mut transaction = fixture.database.pool.begin().await?;
        let replay = reserve_subscription_recovery_in_transaction(
            &mut transaction,
            &same,
            &resolved,
            GatewayAccountMode::Live,
        )
        .await?;
        transaction.commit().await?;
        assert!(
            matches!(replay, SubscriptionRecoveryReservationOutcome::Replay(attempt)
            if *attempt == loaded)
        );

        let changed = command(home.clone().with_city(Some("Cambridge".to_owned()))?);
        assert!(matches!(
            service.recover(changed).await,
            Err(SubscriptionBillingServiceError::IdempotencyConflict)
        ));
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 0);
        assert_eq!(gateway.account_mode_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            assert_attempt_billing_address(
                &fixture.database.pool,
                original.billing_scope_id(),
                original.attempt_id(),
                &home,
            )
            .await?,
            loaded
        );

        let applied = service.recover(same.clone()).await?;
        assert_eq!(
            applied.attempt().identity().attempt_id(),
            original.attempt_id()
        );
        assert_eq!(applied.attempt().status(), PaymentAttemptStatus::Approved);
        assert_eq!(
            applied.attempt().request().billing_contact().address(),
            Some(&home)
        );
        assert_eq!(service.recover(same).await?.attempt(), applied.attempt());
        assert_ne!(
            reserved.request().target().payment_method_id(),
            applied.attempt().request().target().payment_method_id(),
        );
        let pool = &fixture.database.pool;
        // The fallible application may commit between the fallback's attempt
        // read and its exact charge lookup after the billing period ends.
        let mut fallback = pool.begin().await?;
        let replay = crate::processor_charges::retain_approved_charge(
            &mut fallback, &reserved, outcome.evidence(),
            crate::processor_charges::LockFreeApprovalPolicy::ReverseExpiredPeriod,
        ).await?;
        assert!(matches!(replay, crate::processor_charges::LockFreeApprovedEvidenceOutcome::ExactReplay(_)));
        // A charge-only application through the low-level API cannot acknowledge the payment.
        sqlx::query("UPDATE billing_payment_attempts SET gateway_transaction_id = 'other-sale' WHERE id = $1")
            .bind(original.attempt_id().as_uuid()).execute(&mut *fallback).await?;
        for policy in [crate::processor_charges::LockFreeApprovalPolicy::Reconcile, crate::processor_charges::LockFreeApprovalPolicy::ReverseExpiredPeriod] {
            let orphan = crate::processor_charges::retain_approved_charge(&mut fallback, &reserved, outcome.evidence(), policy).await?;
            assert_eq!(orphan, crate::processor_charges::LockFreeApprovedEvidenceOutcome::NotDurable);
        }
        fallback.rollback().await?;
        sqlx::query(
            "UPDATE billing_payment_attempts SET billing_address_city = 'Cambridge' WHERE id = $1",
        )
        .bind(original.attempt_id().as_uuid())
        .execute(pool)
        .await?;
        assert!(
            crate::apply_subscription_recovery_gateway_outcome(
                pool,
                &fixture.coordinator,
                &reservation,
                &outcome,
            )
            .await
            .is_err(),
            "a different retained address cannot claim this approval"
        );
        let mut scrub = pool.begin().await?;
        crate::scrub_subscriber_billing_data(
            &mut scrub,
            ScrubSubscriberBillingData::new(original.billing_scope_id(), original.subscriber_id()),
        )
        .await?;
        scrub.commit().await?;
        let mut holder = fixture.database.pool.begin().await?;
        crate::attempts::lock_payment_attempt_for_outcome(
            &mut holder,
            original.billing_scope_id(),
            original.attempt_id(),
        )
        .await?
        .expect("applied recovery");
        let replay = crate::apply_subscription_recovery_gateway_outcome(
            &fixture.database.pool,
            &fixture.coordinator,
            &reservation,
            &outcome,
        )
        .await?;
        assert_eq!(replay.decision(), applied.decision());
        holder.rollback().await?;
        let additional = approved_outcome_with_reference(
            Some("extra-recovery-sale"),
            "vault_address_recovery",
        );
        crate::apply_subscription_recovery_gateway_outcome(
            pool,
            &fixture.coordinator,
            &reservation,
            &additional,
        )
        .await?;
        sqlx::query(
            "UPDATE billing_processor_charges
             SET progression_state = 'reconciliation_required', external_reversal_required_at = NULL,
                 reconciliation_required_at = clock_timestamp()
             WHERE attempt_id = $1 AND charge_role = 'additional'",
        )
        .bind(original.attempt_id().as_uuid())
        .execute(pool)
        .await?;
        let replay = crate::enrollment_application::try_park_recurring_approval(
            pool,
            OutcomeReservation::Recovery(&reservation),
            &additional.approved_evidence().expect("approved additional charge"),
            RECOVERY_APPROVED_STORAGE_FAILURE_TEXT,
            None,
        )
        .await?;
        assert!(replay.subscription().is_some());
        assert!(replay.decision().has_charge_awaiting_reversal);
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 1);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    fixture.cleanup().await?;
    result
}

#[tokio::test]
async fn admission_rejects_a_snapshot_older_than_a_parked_recovery() -> Result<(), Box<dyn Error>> {
    let fixture = enrollment_fixture("recover_iso").build().await?;
    let result = async {
        make_recovery_due(&fixture).await?;
        let home = address("10 Recovery St");
        let command = |address| {
            RecoverSubscriptionPayment::new(
                context(&fixture, "address-recovery", named_contact(Some(address))),
                fixture.command.plan_key().clone(),
            )
        };
        let original = command(home.clone());
        let outcome =
            approved_outcome_with_reference(Some("txn_address_recovery"), "vault_address_recovery");
        let gateway = Arc::new(ScriptedGateway::new(Ok(outcome.clone())));
        let resolved = scripted_resolved_gateway(fixture.gateway_account, Arc::clone(&gateway));
        let (reservation, reserved) = reserve_recovery(&fixture, &original, &resolved).await?;
        let mut stale = fixture.database.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *stale)
            .await?;
        let original_view = crate::find_payment_attempt_by_id_in_transaction(
            &mut stale,
            original.billing_scope_id(),
            original.attempt_id(),
        )
        .await?
        .expect("reserved recovery");
        assert!(original_view.is_prepared_for_submission());
        let mut parked = fixture.database.pool.begin().await?;
        crate::processor_charges::retain_approved_charge(
            &mut parked,
            &reserved,
            outcome.evidence(),
            crate::processor_charges::LockFreeApprovalPolicy::ReverseExpiredPeriod,
        )
        .await?;
        parked.commit().await?;
        let locked = crate::lock_payment_attempt_by_idempotency_in_transaction(
            &mut stale,
            original.billing_scope_id(),
            original.subscriber_id(),
            original.idempotency_key(),
        )
        .await;
        assert!(matches!(
            locked,
            Err(crate::PaymentAttemptStoreError::Sql(
                sqlx::Error::InvalidArgument(_)
            ))
        ));
        let rejected = crate::admit_subscription_recovery_submission_with_transaction(
            stale,
            &reservation,
            syrup_rail::SubscriptionPeriodExpiryPolicy::Disabled,
        )
        .await;
        assert!(matches!(
            rejected,
            Err(SubscriptionEnrollmentApplicationError::Attempt(
                crate::PaymentAttemptStoreError::Sql(sqlx::Error::InvalidArgument(_))
            ))
        ));
        let same = command(home);
        let mut parked = fixture.database.pool.begin().await?;
        let syrup_rail::SubscriptionRecoveryPreflightOutcome::Replay(replay) =
            crate::preflight_subscription_recovery_in_transaction(&mut parked, &same).await?
        else {
            panic!("expected canonical expiry replay")
        };
        assert_eq!(
            replay.replay_disposition(),
            syrup_rail::PaymentAttemptReplayDisposition::ReturnCanonical
        );
        let syrup_rail::SubscriptionRecoverySubmissionOutcome::AlreadyAdmitted(current) =
            crate::admit_subscription_recovery_submission_in_transaction(&mut parked, &reservation)
                .await?
        else {
            panic!("admitted an already observed recovery")
        };
        assert_eq!(
            current.phase(),
            syrup_rail::PaymentAttemptPhase::ParkedApproval(
                syrup_rail::ApprovalPark::ExpiredPeriod
            )
        );
        assert!(current.state().timestamps().submitted_at().is_none());
        parked.rollback().await?;

        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 0);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    fixture.cleanup().await?;
    result
}
