use super::*;

pub(super) enum RestartOutcome {
    AwaitingResponse,
    Declined,
}

/// Reserves and admits a full-price restart, optionally declines it, and
/// backdates its submission so the calendar month it would buy has ended.
pub(super) async fn expired_restart(
    harness: &Harness,
    key: &str,
    outcome: RestartOutcome,
) -> Result<(SubscriberId, SubscriptionEnrollmentReservation), Box<dyn Error>> {
    let offer = immediate_offer(
        PlanKey::new("identity_pro")?,
        ChargeAmount::new(2_699, CurrencyCode::new("USD")?)?,
    );
    let offers = StaticOfferStore {
        offer: offer.clone(),
    };
    let subscriber_id = SubscriberId::new(Uuid::now_v7());
    let enrollment = SubscriptionEnrollmentReservation::from_command(
        &syrup_rail::EnrollSubscription::new(
            syrup_rail::SubscriptionPaymentContext::new(
                PaymentAttemptId::new(Uuid::now_v7()),
                harness.scope,
                subscriber_id,
                GatewayConfigurationId::new(harness.account.gateway_configuration_id),
                IdempotencyKey::new(key)?,
                PaymentToken::new("opaque-restart-token")?,
                BillingContact::new(None, None, Some("restart@example.test".to_owned()))?,
            ),
            SubscriptionEnrollmentExpectedTerms::full_price(offer),
        ),
        &harness.gateway,
        GatewayAccountMode::Live,
    )?;
    let mut transaction = harness.pool().begin().await?;
    assert!(matches!(
        reserve_subscription_enrollment_in_transaction(&mut transaction, &offers, &enrollment)
            .await?,
        SubscriptionEnrollmentReservationOutcome::Reserved(_)
    ));
    transaction.commit().await?;
    assert!(matches!(
        admit_subscription_enrollment_submission(harness.pool(), &offers, &enrollment).await?,
        SubscriptionEnrollmentAdmissionOutcome::Admitted(_)
    ));
    if matches!(outcome, RestartOutcome::Declined) {
        apply_subscription_enrollment_gateway_outcome(
            harness.pool(),
            &harness.enforcing,
            &enrollment,
            &declined_outcome(&format!("{key}_decline")),
        )
        .await?;
    }
    sqlx::query(
        r#"
        UPDATE billing_payment_attempts
        SET created_at = created_at - interval '40 days',
            submitted_at = submitted_at - interval '40 days',
            resolved_at = resolved_at - interval '40 days'
        WHERE id = $1
        "#,
    )
    .bind(enrollment.identity().attempt_id().as_uuid())
    .execute(harness.pool())
    .await?;
    Ok((subscriber_id, enrollment))
}

#[tokio::test]
async fn evidence_only_late_approval_of_an_old_declined_restart_reaches_operator_reversal()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::start("pe_old_declined").await?;
    let result = async {
        // Declined 40 days ago, so exact reconciliation no longer rescans it.
        let (subscriber_id, enrollment) =
            expired_restart(&harness, "old-declined-restart", RestartOutcome::Declined).await?;
        let (_, other) =
            expired_restart(&harness, "unidentified-declined", RestartOutcome::Declined).await?;
        let unidentified = GatewayPaymentOutcome::new(
            GatewayPaymentStatus::Approved,
            ProcessorEvidence::default(),
        );
        let unresolved = apply_subscription_enrollment_gateway_outcome(
            harness.pool(),
            &UnavailableCoordinator,
            &other,
            &unidentified,
        )
        .await?;
        assert_eq!(
            unresolved.decision().outcome,
            syrup_rail::SubscriptionPaymentOutcome::ConfirmationPending
        );
        assert!(unresolved.has_unattached_approved_evidence());
        assert_eq!(
            unresolved.attempt().status(),
            PaymentAttemptStatus::Declined
        );
        let attempt_id = enrollment.identity().attempt_id();
        let sale = approved_outcome("old_declined_restart_sale");
        let observe = || {
            apply_subscription_enrollment_gateway_outcome(
                harness.pool(),
                &UnavailableCoordinator,
                &enrollment,
                &sale,
            )
        };
        let mut holder = harness.pool().begin().await?;
        crate::attempts::lock_subscription_aggregate(
            &mut holder,
            subscriber_id,
            enrollment.plan_key(),
        )
        .await?;
        for _ in 0..2 {
            assert!(observe().await?.decision().has_charge_awaiting_reversal);
        }
        holder.rollback().await?;
        // The terminal attempt keeps its status, but its approved money is
        // queued for operator reversal with the typed expiry reason.
        assert_eq!(
            attempt_disposition(harness.pool(), attempt_id).await?.0,
            "declined"
        );
        let charges = attempt_charges(harness.pool(), attempt_id).await?;
        assert_eq!(charges.len(), 1);
        assert_eq!(
            (charges[0].1.as_str(), charges[0].2.as_deref()),
            ("external_reversal_required", Some(EXPIRED_APPROVAL))
        );
        let ExternalReversalAttestationOutcome::Attested {
            attestation,
            attempt,
        } = attest_refund(&harness, charges[0].0, "old_declined_restart_sale").await?
        else {
            return Err("expected attestation".into());
        };
        assert_eq!(attestation.prior_resolution_code(), EXPIRED_APPROVAL);
        assert_eq!(attempt.status(), PaymentAttemptStatus::Declined);
        let mut holder = harness.pool().begin().await?;
        crate::attempts::lock_subscription_aggregate(
            &mut holder,
            subscriber_id,
            enrollment.plan_key(),
        )
        .await?;
        let replay = observe().await?;
        assert_eq!(
            replay.decision().outcome,
            syrup_rail::SubscriptionPaymentOutcome::Declined
        );
        assert!(!replay.decision().has_charge_awaiting_reversal);
        assert!(!replay.has_unattached_approved_evidence());
        holder.rollback().await?;
        let lifecycles: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM billing_subscriptions WHERE subscriber_id = $1",
        )
        .bind(subscriber_id.as_uuid())
        .fetch_one(harness.pool())
        .await?;
        assert_eq!(lifecycles, 0);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = harness.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn expired_restart_keeps_an_unidentified_additional_approval_visible()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::start("pe_separate").await?;
    let result = async {
        let (subscriber, enrollment) = expired_restart(
            &harness,
            "separate-approval",
            RestartOutcome::AwaitingResponse,
        )
        .await?;
        let parked = apply_subscription_enrollment_gateway_outcome(
            harness.pool(),
            &harness.enforcing,
            &enrollment,
            &approved_outcome("parked-primary"),
        )
        .await?;
        let mut held = harness.pool().begin().await?;
        crate::attempts::lock_subscription_aggregate(&mut held, subscriber, enrollment.plan_key())
            .await?;
        let additional = GatewayPaymentOutcome::new(
            GatewayPaymentStatus::Approved,
            ProcessorEvidence::default(),
        );
        let observed = apply_subscription_enrollment_gateway_outcome(
            harness.pool(),
            &UnavailableCoordinator,
            &enrollment,
            &additional,
        )
        .await?;
        assert_eq!(observed.decision().outcome, parked.decision().outcome);
        assert!(observed.has_unattached_approved_evidence());
        assert_eq!(observed.processor_evidence(), additional.evidence());
        held.rollback().await?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = harness.cleanup().await;
    result?;
    cleanup
}

struct SnapshotCoordinator(Mutex<Option<Box<dyn BillingTransaction>>>);

#[async_trait]
impl BillingTransactionCoordinator for SnapshotCoordinator {
    async fn begin(
        &self,
        _: BillingEventSubject,
        _: Duration,
    ) -> Result<Box<dyn BillingTransaction>, BillingTransactionError> {
        Ok(self
            .0
            .lock()
            .await
            .take()
            .expect("single renewal transaction"))
    }
}

#[tokio::test]
async fn stale_renewal_restores_the_expiry_recorded_by_lock_free_compensation()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::start("pe_saved_expiry").await?;
    let result = async {
        let (subscriber, subscription) = harness.trial(suspend_policy()?, "saved-expiry").await?;
        let start = harness.due_period_ending_in(subscription, ChronoDuration::seconds(3)).await?;
        let renewal = reserve_and_admit_renewal(harness.pool(), &harness.gateway, harness.renewal(subscription, start)).await?;
        harness.wait_until_ended(*renewal.period().end_at()).await?;
        let sale = approved_outcome("saved-expiry-sale");
        sqlx::raw_sql("CREATE FUNCTION reject_attempt_review() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RAISE EXCEPTION 'injected attempt write failure'; END $$;
            CREATE TRIGGER reject_review BEFORE UPDATE OF status ON billing_payment_attempts
            FOR EACH ROW WHEN (NEW.status = 'review_required') EXECUTE FUNCTION reject_attempt_review()")
            .execute(harness.pool()).await?;
        let mut stale = harness.permissive.begin(BillingEventSubject::new(harness.scope, subscriber), Duration::from_secs(1)).await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").execute(stale.connection()).await?;
        sqlx::query("SELECT id FROM billing_payment_attempts WHERE id = $1")
            .bind(renewal.identity().attempt_id().as_uuid()).fetch_one(stale.connection()).await?;
        let mut held = harness.pool().begin().await?;
        crate::attempts::lock_subscription_aggregate(&mut held, subscriber, renewal.plan_key()).await?;
        let identity = renewal.identity();
        crate::attempts::lock_payment_attempt_for_outcome(&mut held, identity.billing_scope_id(), identity.attempt_id()).await?;
        let retained = apply_subscription_renewal_gateway_outcome(harness.pool(), &UnavailableCoordinator, &renewal, &sale).await?;
        assert_eq!(retained.attempt().status(), PaymentAttemptStatus::Pending);
        assert!(retained.decision().has_charge_awaiting_reversal);
        assert_eq!(retained.decision().outcome, syrup_rail::SubscriptionPaymentOutcome::ParkedApproval(syrup_rail::ApprovalPark::ExpiredPeriod));
        held.rollback().await?;
        let durable = apply_subscription_renewal_gateway_outcome(harness.pool(), &UnavailableCoordinator, &renewal, &sale).await?;
        assert_eq!(durable.decision(), retained.decision());
        assert_eq!(durable.attempt().status(), PaymentAttemptStatus::Pending);
        sqlx::query("UPDATE billing_payment_attempts SET created_at = created_at - interval '1 hour',
            submitted_at = submitted_at - interval '1 hour', updated_at = updated_at - interval '1 hour' WHERE id = $1")
            .bind(identity.attempt_id().as_uuid()).execute(harness.pool()).await?;
        assert!(!claim_exact_reconciliation_attempts(harness.pool(), identity.gateway_account_id()).await?
            .iter().any(|attempt| attempt.identity() == identity));
        let events_before_decline = harness.events.lock().await.len();
        let stale_decline = apply_subscription_renewal_gateway_outcome(
            harness.pool(), &SnapshotCoordinator(Mutex::new(Some(stale))), &renewal, &declined_outcome("late-decline"),
        ).await;
        assert!(matches!(stale_decline, Err(SubscriptionEnrollmentApplicationError::Sql(sqlx::Error::InvalidArgument(_)))));
        sqlx::query("DROP TRIGGER reject_review ON billing_payment_attempts").execute(harness.pool()).await?;
        assert_eq!(harness.events.lock().await.len(), events_before_decline);
        let declined = apply_subscription_renewal_gateway_outcome(
            harness.pool(), &harness.permissive, &renewal, &declined_outcome("late-decline"),
        ).await?;
        assert_eq!(declined.attempt().status(), PaymentAttemptStatus::Pending);
        assert_eq!(declined.decision(), retained.decision());
        assert_eq!(harness.events.lock().await.len(), events_before_decline);
        let mut aggregate = harness.pool().begin().await?;
        crate::attempts::lock_subscription_aggregate(&mut aggregate, subscriber, renewal.plan_key()).await?;
        let mirrored = apply_subscription_renewal_gateway_outcome(harness.pool(), &UnavailableCoordinator, &renewal, &sale).await?;
        assert_eq!(mirrored.attempt().state().resolution_code(), Some(PaymentResolutionCode::SubscriptionApprovedPeriodExpired));
        aggregate.rollback().await?;
        sqlx::query("UPDATE billing_subscriptions SET initial_transaction_id = 'stale-renewal-anchor' WHERE id = $1")
            .bind(subscription.as_uuid()).execute(harness.pool()).await?;
        let replay = apply_subscription_renewal_gateway_outcome(harness.pool(), &harness.permissive, &renewal, &sale).await?;
        assert_eq!(replay.decision().outcome, syrup_rail::SubscriptionPaymentOutcome::ParkedApproval(syrup_rail::ApprovalPark::ExpiredPeriod));
        let charges = attempt_charges(harness.pool(), identity.attempt_id()).await?;
        assert_eq!(charges[0].2.as_deref(), Some(EXPIRED_APPROVAL));
        Ok::<_, Box<dyn Error>>(())
    }.await;
    let cleanup = harness.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn renewal_admission_checks_expiry_after_a_contending_claim() -> Result<(), Box<dyn Error>> {
    let harness = Harness::start("renew_claim").await?;
    let result = async {
        let (_, subscription) = harness.trial(suspend_policy()?, "renew-claim").await?;
        let start = harness
            .due_period_ending_in(subscription, ChronoDuration::hours(3))
            .await?;
        let pool = harness.pool();
        let mut reserve = pool.begin().await?;
        let SubscriptionRenewalReservationOutcome::Reserved(reservation, attempt) =
            reserve_subscription_renewal_in_transaction(
                &mut reserve,
                harness.renewal(subscription, start),
                &harness.gateway,
                GatewayAccountMode::Live,
            )
            .await?
        else {
            return Err("expected prepared renewal".into());
        };
        reserve.commit().await?;
        sqlx::query("UPDATE billing_payment_attempts SET created_at = now() - interval '31 minutes' WHERE id = $1")
            .bind(attempt.identity().attempt_id().as_uuid()).execute(pool).await?;
        let mut claim = pool.begin().await?;
        sqlx::query("SELECT id FROM billing_payment_attempts WHERE id = $1 FOR UPDATE")
            .bind(attempt.identity().attempt_id().as_uuid()).execute(&mut *claim).await?;
        let mut admission = pool.begin().await?;
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *admission).await?;
        let (decision, release) = tokio::join!(
            crate::admit_subscription_renewal_submission_in_transaction(&mut admission, &reservation),
            crate::test_support::commit_after_lock_wait(claim, pid),
        );
        release?;
        let syrup_rail::SubscriptionRenewalSubmissionOutcome::AlreadyAdmitted(current) = decision? else {
            return Err("expired renewal received submission authority".into());
        };
        assert_eq!(current.status(), PaymentAttemptStatus::Failed);
        assert!(current.state().timestamps().submitted_at().is_none());
        admission.commit().await?;
        Ok::<_, Box<dyn Error>>(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn renewal_admission_waits_for_an_independent_charge() -> Result<(), Box<dyn Error>> {
    let harness = Harness::start("renew_charge").await?;
    let result = async {
        let (_, subscription) = harness.trial(suspend_policy()?, "renew-charge").await?;
        let start = harness
            .due_period_ending_in(subscription, ChronoDuration::hours(3))
            .await?;
        let pool = harness.pool();
        let mut reserve = pool.begin().await?;
        let SubscriptionRenewalReservationOutcome::Reserved(reservation, attempt) =
            reserve_subscription_renewal_in_transaction(
                &mut reserve,
                harness.renewal(subscription, start),
                &harness.gateway,
                GatewayAccountMode::Live,
            )
            .await?
        else {
            return Err("expected prepared renewal".into());
        };
        reserve.commit().await?;
        let mut writer = pool.begin().await?;
        crate::processor_charges::retain_approved_charge(
            &mut writer,
            &attempt,
            approved_outcome("independent-sale").evidence(),
            crate::processor_charges::LockFreeApprovalPolicy::Reconcile,
        )
        .await?;
        let mut admission = pool.begin().await?;
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *admission)
            .await?;
        let (decision, release) = tokio::join!(
            crate::admit_subscription_renewal_submission_in_transaction(
                &mut admission,
                &reservation
            ),
            crate::test_support::commit_after_lock_wait(writer, pid)
        );
        release?;
        let syrup_rail::SubscriptionRenewalSubmissionOutcome::AlreadyAdmitted(current) = decision?
        else {
            return Err("renewal issued authority after an independent charge".into());
        };
        assert_eq!(
            current.phase(),
            syrup_rail::PaymentAttemptPhase::OutcomeUnknown
        );
        assert!(current.is_locally_expirable());
        assert!(current.state().timestamps().submitted_at().is_none());
        admission.rollback().await?;
        // A stale local renewal normally becomes dispatchable. An expiry recorded
        // only on its independent charge must still block this exact period.
        sqlx::query("UPDATE billing_payment_attempts SET created_at = now() - interval '31 minutes' WHERE id = $1")
            .bind(attempt.identity().attempt_id().as_uuid()).execute(pool).await?;
        for parked in [false, true] {
            if parked {
                sqlx::query("UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
                    external_reversal_required_at = now(), reconciliation_required_at = NULL, state_code = $2 WHERE attempt_id = $1")
                    .bind(attempt.identity().attempt_id().as_uuid()).bind(EXPIRED_APPROVAL).execute(pool).await?;
            }
            let mut reader = pool.begin().await?;
            assert_eq!(crate::renewal_attempt_state(&mut reader, subscription, start, None).await?.has_blocking_attempt, parked);
            reader.commit().await?;
            assert_eq!(crate::due_renewals(pool).await?.iter().any(|d| d.subscription_id() == subscription), !parked);
        }
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn expired_sale_with_a_different_transaction_leaves_declined_enrollment_closed()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::start("pe_terminal_init").await?;
    let result = async {
        let (_, enrollment) =
            expired_restart(&harness, "late-declined-restart", RestartOutcome::Declined).await?;
        let id = enrollment.identity().attempt_id();
        let original = attempt_disposition(harness.pool(), id).await?;
        let sale = approved_outcome("late_declined_restart_sale");
        for coordinator in [&harness.enforcing, &harness.permissive] {
            let payment = apply_subscription_enrollment_gateway_outcome(
                harness.pool(),
                coordinator,
                &enrollment,
                &sale,
            )
            .await?;
            assert!(payment.subscription().is_none());
            assert!(payment.decision().has_charge_awaiting_reversal);
            assert_eq!(attempt_disposition(harness.pool(), id).await?, original);
        }
        let charges = attempt_charges(harness.pool(), id).await?;
        assert_eq!(charges.len(), 1);
        assert_eq!(charges[0].2.as_deref(), Some(EXPIRED_APPROVAL));
        assert!(matches!(
            attest_refund(&harness, charges[0].0, "late_declined_restart_sale").await?,
            ExternalReversalAttestationOutcome::Attested { .. }
        ));
        assert_eq!(attempt_disposition(harness.pool(), id).await?, original);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn replay_of_reversed_additional_sale_leaves_primary_enrollment_open()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::start("reversed_extra").await?;
    let result = async {
        let (_, enrollment) = expired_restart(&harness, "reversed-extra", RestartOutcome::AwaitingResponse).await?;
        let primary = approved_outcome("original-sale");
        let extra = approved_outcome("extra-sale");
        let id = enrollment.identity().attempt_id();
        for sale in [&primary, &extra] {
            crate::store_compensating_processor_charge(harness.pool(), id, enrollment.gateway_order_id(), sale.evidence()).await?;
        }
        let charge = sqlx::query_scalar("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 AND charge_role = 'additional'")
            .bind(id.as_uuid()).fetch_one(harness.pool()).await?;
        assert!(matches!(attest_refund(&harness, charge, "extra-sale").await?, ExternalReversalAttestationOutcome::Attested { .. }));
        let replay = apply_subscription_enrollment_gateway_outcome(harness.pool(), &harness.permissive, &enrollment, &extra).await?;
        assert_eq!(replay.attempt().status(), PaymentAttemptStatus::Pending);
        assert!(!replay.decision().has_charge_awaiting_reversal);
        assert!(!replay.has_unattached_approved_evidence());
        let primary = apply_subscription_enrollment_gateway_outcome(harness.pool(), &harness.permissive, &enrollment, &primary).await?;
        assert!(primary.subscription().is_some());
        Ok::<_, Box<dyn Error>>(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn upgrade_restores_exact_review_of_each_subscription_sale() -> Result<(), Box<dyn Error>> {
    let harness = Harness::start("legacy_open").await?;
    let result = async {
        let pool = harness.pool();
        let initial = expired_restart(&harness, "legacy-initial", RestartOutcome::AwaitingResponse).await?.1;
        let (_, renewing) = harness.trial(suspend_policy()?, "legacy-renewing").await?;
        let start = harness.due_period_ending_in(renewing, ChronoDuration::minutes(-1)).await?;
        let renewal = reserve_and_admit_renewal(pool, &harness.gateway, harness.renewal(renewing, start)).await?;
        let (subscriber, recovering) = harness.trial(suspend_policy()?, "legacy-recovering").await?;
        let start = harness.due_period_ending_in(recovering, ChronoDuration::minutes(-1)).await?;
        decline_due_renewal(pool, &harness.gateway, &harness.permissive, harness.scope, recovering, start, "recovery-setup-decline").await?;
        let recovery = reserve_and_admit_recovery(pool, &harness.gateway, &harness.recovery(subscriber, "legacy-recovery")?).await?;
        let (service, _) = harness.service(&harness.enforcing);
        for (identity, already_reversed) in [(initial.identity(), false), (renewal.identity(), true), (recovery.identity(), false)] {
            let id = identity.attempt_id();
            let original = format!("original-{}", id.as_uuid());
            let other = format!("other-{}", id.as_uuid());
            let parked = service.apply_reconciled_outcome(harness.scope, id, &approved_outcome(&other)).await?;
            assert_eq!(parked.attempt().state().resolution_code(), Some(PaymentResolutionCode::SubscriptionApprovedPeriodExpired));
            let charge = attempt_charges(pool, id).await?[0].0;
            let repair = || sqlx::raw_sql(include_str!("../../../schema/v7/repair_terminal_charge_queue.sql")).execute(pool);
            repair().await?;
            assert_eq!(attempt_disposition(pool, id).await?.1.as_deref(), Some(EXPIRED_APPROVAL));
            // An older writer kept the original transaction while parking a different sale.
            sqlx::query("UPDATE billing_payment_attempts SET gateway_transaction_id = $2,
                gateway_payment_method_reference = NULL, gateway_response = NULL, gateway_response_text = NULL,
                gateway_response_code = NULL, gateway_condition = 'unknown' WHERE id = $1")
                .bind(id.as_uuid()).bind(&original).execute(pool).await?;
            if already_reversed {
                assert!(matches!(attest_refund(&harness, charge, &other).await?, ExternalReversalAttestationOutcome::Attested { .. }));
            }
            repair().await?;
            repair().await?;
            if !already_reversed {
                assert!(matches!(attest_refund(&harness, charge, &other).await?, ExternalReversalAttestationOutcome::Attested { .. }));
            }
            sqlx::query("UPDATE billing_payment_attempts SET created_at = created_at - interval '30 minutes',
                submitted_at = submitted_at - interval '30 minutes', review_required_at = review_required_at - interval '30 minutes',
                updated_at = updated_at - interval '30 minutes' WHERE id = $1")
                .bind(id.as_uuid()).execute(pool).await?;
            let claimed = crate::claim_exact_reconciliation_attempts(pool, identity.gateway_account_id()).await?;
            let attempt = claimed.iter().find(|attempt| attempt.identity().attempt_id() == id).ok_or("original transaction missing from exact reconciliation")?;
            assert_eq!(attempt.status(), PaymentAttemptStatus::ReviewRequired);
            assert_eq!(attempt.state().resolution_code(), None);
            assert_eq!(attempt.state().processor_evidence().transaction_id().unwrap().expose(), original);
            let resolved = service.apply_reconciled_outcome(
                harness.scope, id, &declined_outcome(&original),
            ).await?;
            assert_eq!(resolved.decision().outcome, syrup_rail::SubscriptionPaymentOutcome::Declined);
            assert!(!resolved.decision().has_charge_awaiting_reversal);
            // The attempt's own sale can also have been reversed as a physical additional charge.
            crate::store_compensating_processor_charge(pool, id, attempt.request().gateway_order_id(), approved_outcome(&original).evidence()).await?;
            let own: Uuid = sqlx::query_scalar("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 AND gateway_transaction_id = $2")
                .bind(id.as_uuid()).bind(&original).fetch_one(pool).await?;
            let ExternalReversalAttestationOutcome::Attested { attestation, .. } = attest_refund(&harness, own, &original).await? else {
                return Err("expected original sale attestation".into());
            };
            sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required',
                resolution_code = 'subscription_approved_period_expired', resolved_at = NULL WHERE id = $1")
                .bind(id.as_uuid()).execute(pool).await?;
            repair().await?;
            let audit = sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(include_str!("../../../schema/v7/audit_reversal_identities.sql")).fetch_all(pool).await?;
            assert!(audit.contains(&(harness.scope.into_uuid(), id.into_uuid(), own)));
            let ExternalReversalAttestationOutcome::Replayed { attempt, .. } = attest_refund(&harness, own, &original).await? else {
                return Err("expected exact settlement replay".into());
            };
            assert_eq!(attempt.state().resolution_code(), Some(attestation.final_resolution_code()));
            assert_eq!(attempt.state().timestamps().resolved_at(), Some(attestation.attested_at()));
        }
        Ok::<_, Box<dyn Error>>(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn attestation_closes_a_legacy_reopened_initial_expiry_park() -> Result<(), Box<dyn Error>> {
    let harness = Harness::start("legacy_expiry").await?;
    let result = async {
        let (_, enrollment) = expired_restart(&harness, "legacy-expiry", RestartOutcome::Declined).await?;
        let id = enrollment.identity().attempt_id();
        let sale = approved_outcome("legacy-late-sale");
        apply_subscription_enrollment_gateway_outcome(harness.pool(), &harness.enforcing, &enrollment, &sale).await?;
        let charge = attempt_charges(harness.pool(), id).await?[0].0;
        // The released writer reopened the declined row and retained both its transaction ID and resolved_at.
        let reopen = || sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required',
            resolution_code = 'subscription_approved_period_expired' WHERE id = $1 AND resolved_at IS NOT NULL")
            .bind(id.into_uuid()).execute(harness.pool());
        assert_eq!(reopen().await?.rows_affected(), 1);
        let ExternalReversalAttestationOutcome::Attested { attempt, .. } = attest_refund(&harness, charge, "legacy-late-sale").await? else {
            return Err("expected attested legacy charge".into());
        };
        assert_eq!(attempt.status(), PaymentAttemptStatus::Failed);
        assert_eq!(attempt.state().processor_evidence().transaction_id().unwrap().expose(), "legacy-expiry_decline");
        let audit = || sqlx::query_as::<_, (Uuid, Uuid, Uuid)>(include_str!("../../../schema/v7/audit_reversal_identities.sql")).fetch_all(harness.pool());
        assert_eq!(audit().await?, vec![(harness.scope.into_uuid(), id.into_uuid(), charge)]);
        assert_eq!(reopen().await?.rows_affected(), 1);
        assert_eq!(audit().await?, vec![(harness.scope.into_uuid(), id.into_uuid(), charge)]);
        let ExternalReversalAttestationOutcome::Replayed { attempt, .. } = attest_refund(&harness, charge, "legacy-late-sale").await? else {
            return Err("expected replay of legacy attestation".into());
        };
        assert_eq!(attempt.status(), PaymentAttemptStatus::Failed);
        Ok::<_, Box<dyn Error>>(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn attempt_locked_renewal_compensation_routes_a_conflicting_sale_to_reversal()
-> Result<(), Box<dyn Error>> {
    let harness = Harness::start("locked_conflict").await?;
    let result = async {
        let (subscriber, subscription) = harness.trial(suspend_policy()?, "charge-conflict").await?;
        let start = harness.due_period_ending_in(subscription, ChronoDuration::hours(3)).await?;
        let renewal = reserve_and_admit_renewal(harness.pool(), &harness.gateway, harness.renewal(subscription, start)).await?;
        sqlx::query("UPDATE billing_payment_attempts SET status = 'unknown', gateway_transaction_id = 'original-renewal' WHERE id = $1")
            .bind(renewal.identity().attempt_id().into_uuid()).execute(harness.pool()).await?;
        let mut held = harness.pool().begin().await?;
        crate::attempts::lock_subscription_aggregate(&mut held, subscriber, renewal.plan_key()).await?;
        let sale = approved_outcome("other-renewal");
        let retained = apply_subscription_renewal_gateway_outcome(harness.pool(), &UnavailableCoordinator, &renewal, &sale).await?;
        assert_eq!(retained.attempt().reversal_review(), Some(syrup_rail::ChargeReversalReview::Additional));
        assert_eq!(retained.decision().outcome, syrup_rail::SubscriptionPaymentOutcome::ConfirmationPending);
        assert!(retained.decision().has_charge_awaiting_reversal);
        held.rollback().await?;
        Ok::<_, Box<dyn Error>>(())
    }.await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn unidentified_approval_keeps_the_recorded_renewal_decline() -> Result<(), Box<dyn Error>> {
    let harness = Harness::start("sparse_decline").await?;
    let result = async {
        let (_, subscription) = harness.trial(suspend_policy()?, "sparse-decline").await?;
        let start = harness
            .due_period_ending_in(subscription, ChronoDuration::hours(3))
            .await?;
        let renewal = reserve_and_admit_renewal(
            harness.pool(),
            &harness.gateway,
            harness.renewal(subscription, start),
        )
        .await?;
        let decline = apply_subscription_renewal_gateway_outcome(
            harness.pool(),
            &harness.permissive,
            &renewal,
            &declined_outcome("declined-renewal"),
        )
        .await?;
        let sparse = GatewayPaymentOutcome::new(
            GatewayPaymentStatus::Approved,
            ProcessorEvidence::default(),
        );
        let late = apply_subscription_renewal_gateway_outcome(
            harness.pool(),
            &harness.permissive,
            &renewal,
            &sparse,
        )
        .await?;
        assert_eq!(late.decision(), decline.decision());
        assert_eq!(
            late.attempt().charge_disposition(),
            syrup_rail::AttemptChargeDisposition::Unresolved {
                reversal_review: None
            }
        );
        assert!(late.has_unattached_approved_evidence());
        assert_eq!(late.processor_evidence(), sparse.evidence());
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    harness.cleanup().await?;
    result
}

#[tokio::test]
async fn identifying_a_refunded_renewal_cannot_consume_dunning() -> Result<(), Box<dyn Error>> {
    let harness = Harness::start("refund_dunning").await?;
    let result = async {
        let pool = harness.pool();
        for status in [GatewayPaymentStatus::Declined, GatewayPaymentStatus::Failed] {
            let key = format!("late-{status:?}");
            let (_, sub) = harness.trial(suspend_policy()?, &key).await?;
            let start = harness.due_period_ending_in(sub, ChronoDuration::hours(3)).await?;
            let renewal = reserve_and_admit_renewal(pool, &harness.gateway, harness.renewal(sub, start)).await?;
            let id = renewal.identity().attempt_id();
            let txn = format!("{key}-identified");
            for sale in [format!("{key}-unrelated"), txn.clone()] {
                crate::store_compensating_processor_charge(pool, id, renewal.request().gateway_order_id(), approved_outcome(&sale).evidence()).await?;
            }
            let charge = sqlx::query_scalar("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 AND charge_role = 'additional'")
                .bind(id.as_uuid()).fetch_one(pool).await?;
            let ExternalReversalAttestationOutcome::Attested { attempt, attestation } = attest_refund(&harness, charge, &txn).await? else {
                return Err("expected additional sale attestation".into());
            };
            assert_eq!(attempt.status(), PaymentAttemptStatus::Pending);
            let before = subscription_projection(pool, sub).await?;
            let event_count = harness.events.lock().await.len();
            let outcome = GatewayPaymentOutcome::new(status, declined_outcome(&txn).evidence().clone());
            let payment = apply_subscription_renewal_gateway_outcome(pool, &harness.permissive, &renewal, &outcome).await?;
            assert_eq!(payment.decision().outcome, syrup_rail::SubscriptionPaymentOutcome::ExternallyReversed { code: attestation.final_resolution_code() });
            assert!(payment.decision().has_charge_awaiting_reversal);
            assert_eq!(subscription_projection(pool, sub).await?, before);
            assert_eq!(harness.events.lock().await.len(), event_count);

            let primary = sqlx::query_scalar("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 AND charge_role = 'primary'")
                .bind(id.as_uuid()).fetch_one(pool).await?;
            let ExternalReversalAttestationOutcome::Attested { attestation: original, .. } =
                attest_refund(&harness, primary, &format!("{key}-unrelated")).await? else {
                return Err("expected primary sale attestation".into());
            };
            // Both sales were refunded. Only an unidentified attempt falls back to the primary.
            for (recorded, expected) in [(None, &original), (Some(txn.as_str()), &attestation)] {
                sqlx::query("UPDATE billing_payment_attempts SET status = 'pending', resolution_code = NULL,
                    gateway_transaction_id = $2, resolved_at = NULL WHERE id = $1")
                    .bind(id.as_uuid()).bind(recorded).execute(pool).await?;
                let sparse = GatewayPaymentOutcome::new(status, ProcessorEvidence::default());
                let settled = apply_subscription_renewal_gateway_outcome(pool, &harness.permissive, &renewal, &sparse).await?;
                assert_eq!(settled.decision().outcome, syrup_rail::SubscriptionPaymentOutcome::ExternallyReversed { code: expected.final_resolution_code() });
                assert_eq!(settled.attempt().state().timestamps().resolved_at(), Some(expected.attested_at()));
                assert_eq!(subscription_projection(pool, sub).await?, before);
                assert_eq!(harness.events.lock().await.len(), event_count);
            }
        }
        Ok::<_, Box<dyn Error>>(())
    }.await;
    harness.cleanup().await?;
    result
}
