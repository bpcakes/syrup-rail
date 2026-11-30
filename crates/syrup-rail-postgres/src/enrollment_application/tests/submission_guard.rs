use sqlx::Acquire;
use syrup_rail::{
    GatewayNotSubmittedError, PaymentResolutionCode, ReplaceSubscriptionPaymentMethod,
    SubscriptionPaymentDecision, SubscriptionPeriodExpiryPolicy,
    SubscriptionRenewalReservationRejection,
};

use crate::SubscriptionRecoveryReadinessResolution::{Resolved, Retained};

use super::*;

#[tokio::test]
async fn low_level_enrollment_submission_guard_restores_and_resolves_readiness()
-> Result<(), Box<dyn Error>> {
    let fixture = enrollment_fixture("enr_subguard").build().await?;
    let mut tx = fixture.database.pool.begin().await?;
    assert!(matches!(
        reserve_subscription_enrollment_in_transaction(
            &mut tx,
            &TestOfferStore,
            &fixture.reservation
        )
        .await?,
        SubscriptionEnrollmentReservationOutcome::Reserved(_)
    ));
    tx.commit().await?;

    // Savepoint admission is rejected before mutating `submitted_at`.
    let mut outer = fixture.database.pool.begin().await?;
    let nested = outer.begin().await?;
    assert!(matches!(
        crate::admit_subscription_enrollment_submission_with_transaction(
            nested,
            &TestOfferStore,
            &fixture.reservation,
        )
        .await,
        Err(SubscriptionEnrollmentApplicationError::InvalidState(_))
    ));
    outer.rollback().await?;

    // Transient readiness unavailability retains the prepared enrollment attempt.
    let retained = crate::resolve_subscription_enrollment_readiness_failure(
        &fixture.database.pool,
        &fixture.reservation,
        crate::GatewayAccountModeVerificationError::Gateway(GatewayError::Unavailable(
            GatewayDiagnostic::new("transient outage"),
        )),
    )
    .await?;
    assert!(retained.is_retained());

    // Top-level admission mints AdmittedSubscriptionEnrollment; pre-submission
    // restoration clears `submitted_at` so re-admission succeeds.
    let SubscriptionEnrollmentAdmissionOutcome::Admitted(admission) =
        crate::admit_subscription_enrollment_submission_with_transaction(
            fixture.database.pool.begin().await?,
            &TestOfferStore,
            &fixture.reservation,
        )
        .await?
    else {
        return Err("expected enrollment admission".into());
    };
    let restored = crate::restore_admitted_subscription_enrollment_before_submission(
        &fixture.database.pool,
        *admission,
    )
    .await?;
    assert_eq!(restored.decision(), SubscriptionPaymentDecision::Prepared);
    assert!(
        restored
            .attempt()
            .state()
            .timestamps()
            .submitted_at()
            .is_none()
    );

    let SubscriptionEnrollmentAdmissionOutcome::Admitted(readmitted) =
        admit_subscription_enrollment_submission(
            &fixture.database.pool,
            &TestOfferStore,
            &fixture.reservation,
        )
        .await?
    else {
        return Err("expected enrollment re-admission after restoration".into());
    };
    let aborted = crate::abort_admitted_subscription_enrollment_for_cooldown(
        &fixture.database.pool,
        *readmitted,
        crate::GatewayMutationCooldownScope::Account,
    )
    .await?;
    assert_eq!(
        aborted.decision(),
        SubscriptionPaymentDecision::StoppedBeforeSubmission {
            code: PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission,
        }
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn low_level_renewal_recovery_and_replacement_guards_enforce_policy_and_restoration()
-> Result<(), Box<dyn Error>> {
    let fixture = application_fixture("sub_guards_all").build().await?;
    let initial = apply_subscription_enrollment_gateway_outcome(
        &fixture.database.pool,
        &fixture.coordinator,
        &fixture.reservation,
        &approved_outcome("txn_sub_guards_initial"),
    )
    .await?;
    let subscription_id = initial
        .subscription()
        .ok_or("expected initial subscription")?
        .id();
    let provider_key = GatewayProviderKey::new("nmi")?;
    let gateway = Arc::new(ScriptedGateway::new(Ok(approved_outcome(
        "txn_sub_guards_unused",
    ))));
    let resolved = scripted_resolved_gateway(fixture.gateway_account, Arc::clone(&gateway));

    // 1. Payment-method replacement: top-level admission + pre-I/O restoration.
    let replace_cmd = ReplaceSubscriptionPaymentMethod::new(
        syrup_rail::SubscriptionPaymentContext::new(
            PaymentAttemptId::new(Uuid::now_v7()),
            fixture.command.billing_scope_id(),
            fixture.command.subscriber_id(),
            fixture.command.gateway_configuration_id(),
            IdempotencyKey::new("pm-replace-guard")?,
            PaymentToken::new("pm-replace-token")?,
            fixture.command.billing_contact().clone(),
        ),
        fixture.command.plan_key().clone(),
    );
    let mut tx = fixture.database.pool.begin().await?;
    let syrup_rail::SubscriptionPaymentMethodReplacementReservationOutcome::Reserved(pm_res, _) =
        crate::reserve_subscription_payment_method_replacement_in_transaction(
            &mut tx,
            &replace_cmd,
            &resolved,
            GatewayAccountMode::Live,
        )
        .await?
    else {
        return Err("expected payment-method replacement reservation".into());
    };
    tx.commit().await?;
    let SubscriptionPaymentMethodReplacementAdmissionOutcome::Admitted(pm_admitted) =
        crate::admit_subscription_payment_method_replacement_with_transaction(
            fixture.database.pool.begin().await?,
            &pm_res,
        )
        .await?
    else {
        return Err("expected payment-method replacement admission".into());
    };
    let pm_restored =
        crate::restore_admitted_subscription_payment_method_replacement_before_submission(
            &fixture.database.pool,
            *pm_admitted,
        )
        .await?;
    assert_eq!(
        pm_restored.decision(),
        SubscriptionPaymentDecision::Prepared
    );
    let pm_resolved = crate::resolve_subscription_payment_method_replacement_readiness_failure(
        &fixture.database.pool,
        &pm_res,
        crate::GatewayAccountModeVerificationError::AccountModeMismatch {
            required: GatewayAccountMode::Live,
            observed: GatewayAccountMode::Test,
        },
    )
    .await?
    .into_resolved()
    .ok_or("expected mode mismatch readiness to resolve")?;
    assert_eq!(
        pm_resolved.decision(),
        SubscriptionPaymentDecision::StoppedBeforeSubmission {
            code: PaymentResolutionCode::GatewayLiveReadinessFailedBeforeSubmission,
        }
    );

    // 2. Renewal: explicit expiry policy rejects expired period; active period admits
    // and `abort_admitted_subscription_renewal_before_submission` resolves terminally
    // without advancing dunning!
    let expired_due_at = chrono::Utc::now() - ChronoDuration::days(40);
    sqlx::query(
        r#"
        UPDATE billing_subscriptions
        SET current_period_start_at = $2,
            current_period_end_at = $3,
            next_renewal_at = $3,
            next_payment_attempt_at = $3,
            updated_at = clock_timestamp()
        WHERE id = $1
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(expired_due_at - ChronoDuration::days(30))
    .bind(expired_due_at)
    .execute(&fixture.database.pool)
    .await?;
    let mut tx = fixture.database.pool.begin().await?;
    let expired_outcome = crate::reserve_subscription_renewal_with_policy_in_transaction(
        &mut tx,
        ChargeRenewal::new(
            fixture.command.billing_scope_id(),
            subscription_id,
            expired_due_at,
        ),
        &resolved,
        GatewayAccountMode::Live,
        SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods,
    )
    .await?;
    tx.commit().await?;
    assert!(matches!(
        expired_outcome,
        syrup_rail::SubscriptionRenewalReservationOutcome::Rejected(
            SubscriptionRenewalReservationRejection::BillingPeriodExpired
        )
    ));

    let live_due_at = chrono::Utc::now() - ChronoDuration::hours(1);
    sqlx::query(
        r#"
        UPDATE billing_subscriptions
        SET current_period_start_at = $2,
            current_period_end_at = $3,
            next_renewal_at = $3,
            next_payment_attempt_at = $3,
            updated_at = clock_timestamp()
        WHERE id = $1
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(live_due_at - ChronoDuration::days(30))
    .bind(live_due_at)
    .execute(&fixture.database.pool)
    .await?;
    let mut tx = fixture.database.pool.begin().await?;
    let syrup_rail::SubscriptionRenewalReservationOutcome::Reserved(renewal_res, _) =
        crate::reserve_subscription_renewal_with_policy_in_transaction(
            &mut tx,
            ChargeRenewal::new(
                fixture.command.billing_scope_id(),
                subscription_id,
                live_due_at,
            ),
            &resolved,
            GatewayAccountMode::Live,
            SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods,
        )
        .await?
    else {
        return Err("expected active renewal reservation".into());
    };
    tx.commit().await?;
    let SubscriptionRenewalAdmissionOutcome::Admitted(renewal_admitted) =
        crate::admit_subscription_renewal_submission_with_policy(
            &fixture.database.pool,
            &renewal_res,
            SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods,
        )
        .await?
    else {
        return Err("expected renewal admission".into());
    };
    let renewal_aborted = crate::abort_admitted_subscription_renewal_before_submission(
        &fixture.database.pool,
        &fixture.coordinator,
        *renewal_admitted,
        &GatewayNotSubmittedError::NotTransmitted(GatewayDiagnostic::new(
            "local circuit breaker prevented transmission",
        )),
    )
    .await?;
    assert_eq!(
        renewal_aborted.decision(),
        SubscriptionPaymentDecision::StoppedBeforeSubmission {
            code: PaymentResolutionCode::GatewayUnavailableBeforeSubmission,
        }
    );
    assert!(
        renewal_aborted
            .attempt()
            .state()
            .timestamps()
            .submitted_at()
            .is_none()
    );
    let subscription_status: String =
        sqlx::query_scalar("SELECT status FROM billing_subscriptions WHERE id = $1")
            .bind(subscription_id.as_uuid())
            .fetch_one(&fixture.database.pool)
            .await?;
    assert_eq!(subscription_status, "active");

    // 3. Recovery: pre-I/O restoration + explicit policy pool admission + cooldown recording.
    sqlx::query("UPDATE billing_subscriptions SET status = 'past_due' WHERE id = $1")
        .bind(subscription_id.as_uuid())
        .execute(&fixture.database.pool)
        .await?;
    let rec_cmd = RecoverSubscriptionPayment::new(
        syrup_rail::SubscriptionPaymentContext::new(
            PaymentAttemptId::new(Uuid::now_v7()),
            fixture.command.billing_scope_id(),
            fixture.command.subscriber_id(),
            fixture.command.gateway_configuration_id(),
            IdempotencyKey::new("rec-guard")?,
            PaymentToken::new("rec-token")?,
            fixture.command.billing_contact().clone(),
        ),
        fixture.command.plan_key().clone(),
    );
    let mut tx = fixture.database.pool.begin().await?;
    let SubscriptionRecoveryReservationOutcome::Reserved(rec_res, _) =
        reserve_subscription_recovery_in_transaction(
            &mut tx,
            &rec_cmd,
            &resolved,
            GatewayAccountMode::Live,
        )
        .await?
    else {
        return Err("expected recovery reservation".into());
    };
    tx.commit().await?;
    let SubscriptionRecoveryAdmissionOutcome::Admitted(rec_admitted) =
        crate::admit_subscription_recovery_submission_with_policy(
            &fixture.database.pool,
            &rec_res,
            SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods,
        )
        .await?
    else {
        return Err("expected recovery admission".into());
    };
    let rec_restored = crate::restore_admitted_subscription_recovery_before_submission(
        &fixture.database.pool,
        *rec_admitted,
    )
    .await?;
    assert_eq!(
        rec_restored.decision(),
        SubscriptionPaymentDecision::Prepared
    );

    let rec_retained = crate::resolve_subscription_recovery_readiness_failure(
        &fixture.database.pool,
        &rec_res,
        crate::GatewayAccountModeVerificationError::Gateway(GatewayError::Unavailable(
            GatewayDiagnostic::new("transient recovery outage"),
        )),
    )
    .await?;
    assert!(matches!(rec_retained, Retained));
    assert!(!matches!(rec_retained, Resolved(_)));

    crate::record_gateway_provider_rate_limit_cooldown(
        &fixture.database.pool,
        fixture.command.billing_scope_id(),
        GatewayAccountId::new(fixture.gateway_account.gateway_account_id),
        &provider_key,
    )
    .await?;
    assert_eq!(
        crate::check_gateway_mutation_cooldown(
            &fixture.database.pool,
            GatewayAccountId::new(fixture.gateway_account.gateway_account_id),
            &provider_key,
        )
        .await?,
        Some(crate::GatewayMutationCooldownScope::Provider)
    );
    fixture.cleanup().await
}
