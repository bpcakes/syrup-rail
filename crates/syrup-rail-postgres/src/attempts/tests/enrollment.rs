use super::*;

#[test]
fn expected_gateway_identity_requires_every_persisted_component() {
    let account_id = Uuid::from_u128(1);
    let configuration_id = Uuid::from_u128(2);
    let provider_key = GatewayProviderKey::new("nmi").expect("valid provider key");
    let expected = ExpectedGatewayIdentity {
        billing_scope_id: BillingScopeId::new(Uuid::from_u128(3)),
        gateway_account_id: GatewayAccountId::new(account_id),
        gateway_configuration_id: GatewayConfigurationId::new(configuration_id),
        provider_key: &provider_key,
    };

    assert!(expected.matches_row(account_id, configuration_id, "nmi"));
    assert!(!expected.matches_row(Uuid::from_u128(4), configuration_id, "nmi"));
    assert!(!expected.matches_row(account_id, Uuid::from_u128(5), "nmi"));
    assert!(!expected.matches_row(account_id, configuration_id, "other_gateway"));
}

#[tokio::test]
async fn enrollment_reservation_is_token_free_replayable_and_plan_bearing()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("enroll_reserve").await?;
    install_host_offers(&database).await?;
    let account = create_gateway_account(&database.pool, "nmi").await?;
    set_offer(
        &database,
        account.billing_scope_id,
        "base_subscription",
        1_000,
    )
    .await?;
    set_offer(&database, account.billing_scope_id, "premium", 1_000).await?;
    let subscriber_id = Uuid::now_v7();
    let gateway = resolved_gateway(account);
    let mut mismatched_account = account;
    mismatched_account.gateway_configuration_id = Uuid::now_v7();
    let mismatched_command = enrollment_command(
        mismatched_account,
        subscriber_id,
        Uuid::now_v7(),
        "mismatched-gateway",
        full_price("base_subscription", 1_000),
    );
    assert_eq!(
        SubscriptionEnrollmentReservation::from_command(
            &mismatched_command,
            &gateway,
            GatewayAccountMode::Live,
        )
        .expect_err("reservation must bind to the resolved configuration"),
        syrup_rail::SubscriptionEnrollmentReservationBuildError::GatewayIdentityMismatch,
    );
    let command = enrollment_command(
        account,
        subscriber_id,
        Uuid::now_v7(),
        "same-key",
        full_price("base_subscription", 1_000),
    );
    let reservation = SubscriptionEnrollmentReservation::from_command(
        &command,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    let reserved = reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &reservation,
    )
    .await?;
    let attempt = match reserved {
        SubscriptionEnrollmentReservationOutcome::Reserved(attempt) => attempt,
        other => return Err(format!("unexpected reservation outcome: {other:?}").into()),
    };
    assert_eq!(attempt.status(), PaymentAttemptStatus::Pending);
    assert_eq!(
        attempt.request().fingerprint().expose(),
        "subscription_initial:v2:base_subscription:start:recurring_immediately:trial:none:recurring:1000:USD:calendar_months:1:dunning:[]:remain_past_due:suspend_immediately:initial:1000:USD:discount:none"
    );
    assert!(attempt.state().timestamps().submitted_at().is_none());
    transaction.commit().await?;

    let persisted: String = sqlx::query_scalar(
        "SELECT to_jsonb(attempts)::text FROM billing_payment_attempts attempts WHERE id = $1",
    )
    .bind(attempt.identity().attempt_id().as_uuid())
    .fetch_one(&database.pool)
    .await?;
    assert!(!persisted.contains("token-secret"));
    assert!(!format!("{reservation:?}").contains("token-secret"));

    let replay_command = enrollment_command(
        account,
        subscriber_id,
        Uuid::now_v7(),
        "same-key",
        full_price("base_subscription", 1_000),
    );
    let replay_reservation = SubscriptionEnrollmentReservation::from_command(
        &replay_command,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    let replay = reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &replay_reservation,
    )
    .await?;
    assert!(matches!(
        replay,
        SubscriptionEnrollmentReservationOutcome::Replay(ref replayed)
            if replayed.identity().attempt_id() == attempt.identity().attempt_id()
    ));
    transaction.commit().await?;

    let changed_contact_command = syrup_rail::EnrollSubscription::new(
        syrup_rail::SubscriptionPaymentContext::new(
            PaymentAttemptId::new(Uuid::now_v7()),
            BillingScopeId::new(account.billing_scope_id),
            SubscriberId::new(subscriber_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            IdempotencyKey::new("same-key")?,
            syrup_rail::PaymentToken::new("refreshed-token")?,
            syrup_rail::BillingContact::new(
                Some("Changed".to_owned()),
                Some("Contact".to_owned()),
                Some("changed@example.test".to_owned()),
            )?,
        ),
        full_price("base_subscription", 1_000),
    );
    let changed_contact_reservation = SubscriptionEnrollmentReservation::from_command(
        &changed_contact_command,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    assert_eq!(
        reserve_subscription_enrollment_in_transaction(
            &mut transaction,
            &TestOfferStore,
            &changed_contact_reservation,
        )
        .await?,
        SubscriptionEnrollmentReservationOutcome::IdempotencyConflict,
    );
    transaction.rollback().await?;

    let changed_plan_command = enrollment_command(
        account,
        subscriber_id,
        Uuid::now_v7(),
        "same-key",
        full_price("premium", 1_000),
    );
    let changed_plan_reservation = SubscriptionEnrollmentReservation::from_command(
        &changed_plan_command,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    assert_eq!(
        reserve_subscription_enrollment_in_transaction(
            &mut transaction,
            &TestOfferStore,
            &changed_plan_reservation,
        )
        .await?,
        SubscriptionEnrollmentReservationOutcome::IdempotencyConflict,
    );
    transaction.rollback().await?;

    let mut transaction = database.pool.begin().await?;
    let admitted = admit_subscription_enrollment_submission_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &replay_reservation,
    )
    .await?;
    assert!(matches!(
        admitted,
        SubscriptionEnrollmentSubmissionOutcome::Admitted(ref admitted)
            if admitted.identity().attempt_id() == attempt.identity().attempt_id()
                && admitted.state().timestamps().submitted_at().is_some()
    ));
    transaction.commit().await?;
    database.cleanup().await
}

#[tokio::test]
async fn same_key_stale_replay_expires_at_the_exact_boundary_without_a_live_offer()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("enroll_stale").await?;
    install_host_offers(&database).await?;
    let account = create_gateway_account(&database.pool, "nmi").await?;
    let plan_key = "base_subscription";
    set_offer(&database, account.billing_scope_id, plan_key, 1_000).await?;
    let gateway = resolved_gateway(account);

    let before_boundary_subscriber = Uuid::now_v7();
    let before_boundary = SubscriptionEnrollmentReservation::from_command(
        &enrollment_command(
            account,
            before_boundary_subscriber,
            Uuid::now_v7(),
            "before-boundary",
            full_price(plan_key, 1_000),
        ),
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    let before_boundary_attempt = match reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &before_boundary,
    )
    .await?
    {
        SubscriptionEnrollmentReservationOutcome::Reserved(attempt) => attempt,
        other => return Err(format!("unexpected reservation outcome: {other:?}").into()),
    };
    transaction.commit().await?;
    sqlx::query(
            "UPDATE billing_payment_attempts SET created_at = clock_timestamp() - interval '29 minutes 59 seconds' WHERE id = $1",
        )
        .bind(before_boundary_attempt.identity().attempt_id().as_uuid())
        .execute(&database.pool)
        .await?;
    sqlx::query(
        "DELETE FROM host_subscription_offers WHERE billing_scope_id = $1 AND plan_key = $2",
    )
    .bind(account.billing_scope_id)
    .bind(plan_key)
    .execute(&database.pool)
    .await?;
    let mut transaction = database.pool.begin().await?;
    assert_eq!(
        reserve_subscription_enrollment_in_transaction(
            &mut transaction,
            &TestOfferStore,
            &before_boundary,
        )
        .await?,
        SubscriptionEnrollmentReservationOutcome::Rejected(
            SubscriptionEnrollmentReservationRejection::EnrollmentTermsChanged,
        )
    );
    transaction.rollback().await?;
    let before_boundary_status: String =
        sqlx::query_scalar("SELECT status FROM billing_payment_attempts WHERE id = $1")
            .bind(before_boundary_attempt.identity().attempt_id().as_uuid())
            .fetch_one(&database.pool)
            .await?;
    assert_eq!(before_boundary_status, "pending");

    set_offer(&database, account.billing_scope_id, plan_key, 1_000).await?;
    let boundary_subscriber = Uuid::now_v7();
    let boundary = SubscriptionEnrollmentReservation::from_command(
        &enrollment_command(
            account,
            boundary_subscriber,
            Uuid::now_v7(),
            "at-boundary",
            full_price(plan_key, 1_000),
        ),
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    let boundary_attempt = match reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &boundary,
    )
    .await?
    {
        SubscriptionEnrollmentReservationOutcome::Reserved(attempt) => attempt,
        other => return Err(format!("unexpected reservation outcome: {other:?}").into()),
    };
    transaction.commit().await?;
    sqlx::query(
            "UPDATE billing_payment_attempts SET created_at = clock_timestamp() - interval '30 minutes' WHERE id = $1",
        )
        .bind(boundary_attempt.identity().attempt_id().as_uuid())
        .execute(&database.pool)
        .await?;
    sqlx::query(
        "DELETE FROM host_subscription_offers WHERE billing_scope_id = $1 AND plan_key = $2",
    )
    .bind(account.billing_scope_id)
    .bind(plan_key)
    .execute(&database.pool)
    .await?;
    let boundary_replay = SubscriptionEnrollmentReservation::from_command(
        &enrollment_command(
            account,
            boundary_subscriber,
            Uuid::now_v7(),
            "at-boundary",
            full_price(plan_key, 1_000),
        ),
        &gateway,
        GatewayAccountMode::Live,
    )?;

    let mut transaction = database.pool.begin().await?;
    let replay = reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &boundary_replay,
    )
    .await?;
    let expired = match replay {
        SubscriptionEnrollmentReservationOutcome::Replay(attempt) => attempt,
        other => return Err(format!("unexpected stale replay outcome: {other:?}").into()),
    };
    assert_eq!(
        expired.identity().attempt_id(),
        boundary_attempt.identity().attempt_id()
    );
    assert_eq!(expired.status(), PaymentAttemptStatus::Failed);
    assert_eq!(
        expired.phase(),
        syrup_rail::PaymentAttemptPhase::ReservationExpired
    );
    assert_eq!(
        expired.state().resolution_code(),
        Some(PaymentResolutionCode::SubscriptionInitialPreparedAttemptExpired)
    );
    assert!(expired.state().timestamps().submitted_at().is_none());
    transaction.commit().await?;
    database.cleanup().await
}

#[tokio::test]
async fn legacy_unsubmitted_review_replay_expires_before_live_policy() -> Result<(), Box<dyn Error>>
{
    let database = TestDatabase::start("enroll_review").await?;
    install_host_offers(&database).await?;
    let account = create_gateway_account(&database.pool, "nmi").await?;
    let plan_key = "base_subscription";
    set_offer(&database, account.billing_scope_id, plan_key, 1_000).await?;
    let gateway = resolved_gateway(account);
    let subscriber_id = Uuid::now_v7();
    let command = enrollment_command(
        account,
        subscriber_id,
        Uuid::now_v7(),
        "legacy-review",
        full_price(plan_key, 1_000),
    );
    let reservation = SubscriptionEnrollmentReservation::from_command(
        &command,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    let prepared = match reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &reservation,
    )
    .await?
    {
        SubscriptionEnrollmentReservationOutcome::Reserved(attempt) => attempt,
        other => return Err(format!("unexpected reservation outcome: {other:?}").into()),
    };
    transaction.commit().await?;
    sqlx::query(
        r#"
        UPDATE billing_payment_attempts
        SET status = 'review_required',
            gateway_transaction_id = 'stale-approved-sale', gateway_response_code = '100',
            gateway_response_text = 'Approved subscription enrollment is missing required processor identity.',
            created_at = clock_timestamp() - interval '31 minutes'
        WHERE id = $1
        "#,
    )
    .bind(prepared.identity().attempt_id().as_uuid())
    .execute(&database.pool)
    .await?;
    let mut observation = database.pool.begin().await?;
    crate::observe_processor_charge_in_transaction(
        &mut observation,
        prepared.identity().attempt_id(),
        prepared.request().gateway_order_id(),
        &ProcessorEvidence::new(
            Some(GatewayTransactionId::new("stale-approved-sale")?),
            None,
            None,
            None,
            None,
            None,
            Default::default(),
        ),
        syrup_rail::ProcessorChargeProgression::ReconciliationRequired,
    )
    .await?;
    observation.commit().await?;
    sqlx::query(
        "DELETE FROM host_subscription_offers WHERE billing_scope_id = $1 AND plan_key = $2",
    )
    .bind(account.billing_scope_id)
    .bind(plan_key)
    .execute(&database.pool)
    .await?;

    // A charge-only expiry park survives the same sweep that retires ordinary stale reservations.
    let mut parked = database.pool.begin().await?;
    sqlx::query("UPDATE billing_payment_attempts SET status = 'pending', review_required_at = NULL WHERE id = $1")
        .bind(prepared.identity().attempt_id().as_uuid()).execute(&mut *parked).await?;
    sqlx::query("UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
        reconciliation_required_at = NULL, external_reversal_required_at = now(), state_code = 'subscription_approved_period_expired'
        WHERE attempt_id = $1")
        .bind(prepared.identity().attempt_id().as_uuid()).execute(&mut *parked).await?;
    let identity = prepared.identity();
    let deletion = syrup_rail::DeletionBlockerQuery::new(
        identity.billing_scope_id(),
        identity.subscriber_id(),
    );
    let entitlement = syrup_rail::EntitlementQuery::new(
        identity.billing_scope_id(),
        identity.subscriber_id(),
        reservation.plan_key().clone(),
    );
    for attempt_side in [false, true] {
        if attempt_side {
            sqlx::query(
                "UPDATE billing_processor_charges SET state_code = NULL WHERE attempt_id = $1",
            )
            .bind(identity.attempt_id().as_uuid())
            .execute(&mut *parked)
            .await?;
            sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required', resolution_code = 'subscription_approved_period_expired' WHERE id = $1")
                .bind(identity.attempt_id().as_uuid()).execute(&mut *parked).await?;
        }
        assert!(
            crate::billing_deletion_blockers(&mut parked, deletion)
                .await?
                .unresolved_payment()
        );
        assert!(matches!(
            crate::entitlement::entitlement_on_connection(&mut parked, &entitlement).await?,
            syrup_rail::Entitlement::Missing {
                next_action: syrup_rail::MissingSubscriptionAction::ConfirmInitialPayment,
                ..
            }
        ));
        assert_eq!(
            expire_stale_initial_attempts(
                &mut parked,
                prepared.identity().billing_scope_id(),
                prepared.identity().subscriber_id(),
                reservation.plan_key()
            )
            .await?,
            0
        );
    }
    parked.rollback().await?;

    // A temporary park describes the sale. The terminal reason describes the reservation.
    let mut stale_conflict = database.pool.begin().await?;
    let conflict = PaymentResolutionCode::SubscriptionInitialCurrentGrantConflict;
    sqlx::query("UPDATE billing_payment_attempts SET resolution_code = $2 WHERE id = $1")
        .bind(identity.attempt_id().as_uuid())
        .bind(conflict.as_str())
        .execute(&mut *stale_conflict)
        .await?;
    sqlx::query("UPDATE billing_processor_charges SET state_code = 'processor_charge_external_reversal_required', progression_state = 'external_reversal_required',
        reconciliation_required_at = NULL, external_reversal_required_at = now() WHERE attempt_id = $1")
        .bind(identity.attempt_id().as_uuid()).execute(&mut *stale_conflict).await?;
    let replay =
        preflight_subscription_enrollment_in_transaction(&mut stale_conflict, &command).await?;
    let SubscriptionEnrollmentPreflightOutcome::Replay(expired) = replay else {
        panic!("expected expired enrollment")
    };
    assert_eq!(
        expired.phase(),
        syrup_rail::PaymentAttemptPhase::ReservationExpired
    );
    assert_eq!(
        expired.reversal_review(),
        Some(syrup_rail::ChargeReversalReview::Primary(
            syrup_rail::ApprovalPark::StateConflict(conflict)
        ))
    );
    stale_conflict.rollback().await?;

    // Background evidence may reach the charge ledger before anyone updates the attempt row.
    sqlx::query("UPDATE billing_payment_attempts SET status = 'pending', review_required_at = NULL WHERE id = $1")
        .bind(prepared.identity().attempt_id().as_uuid()).execute(&database.pool).await?;
    let replay_command = enrollment_command(
        account,
        subscriber_id,
        Uuid::now_v7(),
        "legacy-review",
        full_price(plan_key, 1_000),
    );
    let mut transaction = database.pool.begin().await?;
    let replay =
        preflight_subscription_enrollment_in_transaction(&mut transaction, &replay_command).await?;
    let SubscriptionEnrollmentPreflightOutcome::Replay(expired) = replay else {
        return Err(format!("unexpected legacy review replay: {replay:?}").into());
    };
    assert_eq!(
        expired.identity().attempt_id(),
        prepared.identity().attempt_id()
    );
    assert_eq!(
        expired.reversal_review(),
        Some(syrup_rail::ChargeReversalReview::Primary(
            syrup_rail::ApprovalPark::ChargeReversalRequired
        ))
    );
    assert_eq!(expired.status(), PaymentAttemptStatus::Failed);
    assert_eq!(
        expired.phase(),
        syrup_rail::PaymentAttemptPhase::ReservationExpired
    );
    assert_eq!(
        expired.state().resolution_code(),
        Some(PaymentResolutionCode::SubscriptionInitialPreparedAttemptExpired)
    );
    assert!(expired.state().timestamps().submitted_at().is_none());
    transaction.commit().await?;

    set_offer(&database, account.billing_scope_id, plan_key, 1_000).await?;
    let replacement = SubscriptionEnrollmentReservation::from_command(
        &enrollment_command(
            account,
            subscriber_id,
            Uuid::now_v7(),
            "replacement-key",
            full_price(plan_key, 1_000),
        ),
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    assert!(matches!(
        reserve_subscription_enrollment_in_transaction(
            &mut transaction,
            &TestOfferStore,
            &replacement,
        )
        .await?,
        SubscriptionEnrollmentReservationOutcome::Rejected(
            SubscriptionEnrollmentReservationRejection::UnresolvedProcessorCharge
        )
    ));
    transaction.commit().await?;
    database.cleanup().await
}

#[tokio::test]
async fn saved_discount_survives_repricing_but_not_pre_submission_expiry()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("enroll_discount").await?;
    install_host_offers(&database).await?;
    let account = create_gateway_account(&database.pool, "nmi").await?;
    let plan_key = "base_subscription";
    set_offer(&database, account.billing_scope_id, plan_key, 1_000).await?;
    let code_id = create_discount_code(&database, account.billing_scope_id, plan_key).await?;
    let gateway = resolved_gateway(account);

    let subscriber_a = Uuid::now_v7();
    let claim_a = create_saved_claim(
        &database,
        account.billing_scope_id,
        subscriber_a,
        plan_key,
        code_id,
    )
    .await?;
    let command_a = enrollment_command(
        account,
        subscriber_a,
        Uuid::now_v7(),
        "discount-a",
        discounted_expected(plan_key),
    );
    let reservation_a = SubscriptionEnrollmentReservation::from_command(
        &command_a,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    let attempt_a = match reserve_subscription_enrollment_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &reservation_a,
    )
    .await?
    {
        SubscriptionEnrollmentReservationOutcome::Reserved(attempt) => attempt,
        other => return Err(format!("unexpected discounted reservation: {other:?}").into()),
    };
    transaction.commit().await?;
    let discount = attempt_a
        .request()
        .target()
        .enrollment_discount()
        .expect("saved discount should be snapshotted");
    assert_eq!(discount.claim_id().as_uuid(), &claim_a);
    assert_eq!(discount.code_id().as_uuid(), &code_id);
    assert_eq!(attempt_a.request().amount().cents(), 800);
    assert_eq!(
        attempt_a.request().fingerprint().expose(),
        format!(
            "subscription_initial:v2:base_subscription:start:recurring_immediately:trial:none:recurring:1000:USD:calendar_months:1:dunning:[]:remain_past_due:suspend_immediately:initial:800:USD:discount:{claim_a}:{code_id}:SAVE20:percent_off:none:2000:USD:1000:800:limited_months:3"
        )
    );
    let debug = format!("{attempt_a:?}");
    assert!(!debug.contains("SAVE20"));
    assert!(!debug.contains("Sensitive campaign"));

    set_offer(&database, account.billing_scope_id, plan_key, 1_400).await?;
    let mut transaction = database.pool.begin().await?;
    assert!(matches!(
        admit_subscription_enrollment_submission_in_transaction(
            &mut transaction,
            &TestOfferStore,
            &reservation_a,
        )
        .await?,
        SubscriptionEnrollmentSubmissionOutcome::Admitted(_)
    ));
    transaction.commit().await?;

    let subscriber_b = Uuid::now_v7();
    let claim_b = create_saved_claim(
        &database,
        account.billing_scope_id,
        subscriber_b,
        plan_key,
        code_id,
    )
    .await?;
    let command_b = enrollment_command(
        account,
        subscriber_b,
        Uuid::now_v7(),
        "discount-b",
        discounted_expected(plan_key),
    );
    let reservation_b = SubscriptionEnrollmentReservation::from_command(
        &command_b,
        &gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = database.pool.begin().await?;
    assert!(matches!(
        reserve_subscription_enrollment_in_transaction(
            &mut transaction,
            &TestOfferStore,
            &reservation_b,
        )
        .await?,
        SubscriptionEnrollmentReservationOutcome::Reserved(_)
    ));
    transaction.commit().await?;
    sqlx::query("UPDATE billing_subscription_discount_claims SET status = 'expired' WHERE id = $1")
        .bind(claim_b)
        .execute(&database.pool)
        .await?;
    let mut transaction = database.pool.begin().await?;
    let rejected = admit_subscription_enrollment_submission_in_transaction(
        &mut transaction,
        &TestOfferStore,
        &reservation_b,
    )
    .await?;
    assert!(matches!(
        rejected,
        SubscriptionEnrollmentSubmissionOutcome::Rejected {
            ref attempt,
            reason: SubscriptionEnrollmentSubmissionRejection::EnrollmentTermsChanged,
        } if attempt.status() == PaymentAttemptStatus::Failed
            && attempt.state().timestamps().submitted_at().is_none()
    ));
    transaction.commit().await?;
    database.cleanup().await
}
