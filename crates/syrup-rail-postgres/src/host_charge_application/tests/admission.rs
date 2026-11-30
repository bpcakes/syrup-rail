use super::*;

#[tokio::test]
async fn submission_admission_validates_identity_and_skips_nonprepared_replay()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_host_ident").await?;
    let result = async {
        sqlx::query(
            r#"
            CREATE TABLE host_charge_targets (
                id uuid PRIMARY KEY,
                billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL,
                status text NOT NULL,
                amount_cents integer NOT NULL,
                currency text NOT NULL,
                paid_at timestamptz
            )
            "#,
        )
        .execute(&database.pool)
        .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets VALUES ($1, $2, $3, 'pending', 1250, 'USD', NULL)",
        )
        .bind(target_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        let gateway = resolved_gateway(
            account,
            Arc::new(ScriptedGateway {
                account_mode: GatewayAccountMode::Live,
                sale_calls: AtomicUsize::new(0),
                outcome: Mutex::new(None),
            }),
        );
        let snapshot = syrup_rail::HostChargeTargetSnapshot::new(
            HostChargeTargetId::new(target_id),
            ChargeAmount::new(1250, CurrencyCode::new("USD")?)?,
        );
        let command = ChargeHostTarget::new(
            syrup_rail::BillingScopeId::new(account.billing_scope_id),
            syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("tok_host_admission_identity")?,
            IdempotencyKey::new("host-admission-identity")?,
            None,
        );
        let attempt_id = PaymentAttemptId::new(Uuid::now_v7());
        let reservation = HostChargeReservation::from_command(
            &command,
            snapshot,
            &gateway,
            attempt_id,
            GatewayAccountMode::Live,
        )?;
        let mut transaction = database.pool.begin().await?;
        assert!(matches!(
            reserve_host_charge_in_transaction(&mut transaction, &TestTargets, &reservation)
                .await?,
            HostChargeReservationOutcome::Reserved(_)
        ));
        transaction.commit().await?;

        let wrong_mode = HostChargeReservation::from_command(
            &command,
            snapshot,
            &gateway,
            attempt_id,
            GatewayAccountMode::Test,
        )?;
        assert!(matches!(
            admit_host_charge_submission(&database.pool, &TestTargets, &wrong_mode).await,
            Err(HostChargeApplicationError::Store(
                HostChargeStoreError::InvalidState
            ))
        ));

        let mut transaction = database.pool.begin().await?;
        let attempt = crate::find_payment_attempt_by_id_in_transaction(
            &mut transaction,
            command.billing_scope_id(),
            attempt_id,
        )
        .await?
        .expect("reserved attempt");
        transaction.commit().await?;
        assert_eq!(attempt.status(), PaymentAttemptStatus::Pending);
        assert!(attempt.state().timestamps().submitted_at().is_none());

        sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required' WHERE id = $1")
            .bind(attempt_id.as_uuid())
            .execute(&database.pool)
            .await?;
        let HostChargeAdmissionOutcome::AlreadyAdmitted(review) =
            admit_host_charge_submission(&database.pool, &AdmissionMustNotRun, &wrong_mode).await?
        else {
            panic!("wrong-mode review replay must return the canonical attempt");
        };
        assert_eq!(review.status(), PaymentAttemptStatus::ReviewRequired);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn reservation_race_replays_equivalent_contact_and_rejects_changed_contact()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_host_race").await?;
    let result = async {
        sqlx::query(
            r#"
            CREATE TABLE host_charge_targets (
                id uuid PRIMARY KEY,
                billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL,
                status text NOT NULL,
                amount_cents integer NOT NULL,
                currency text NOT NULL,
                paid_at timestamptz
            )
            "#,
        )
        .execute(&database.pool)
        .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets VALUES ($1, $2, $3, 'pending', 1250, 'USD', NULL)",
        )
        .bind(target_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        let gateway = resolved_gateway(
            account,
            Arc::new(ScriptedGateway {
                account_mode: GatewayAccountMode::Live,
                sale_calls: AtomicUsize::new(0),
                outcome: Mutex::new(None),
            }),
        );
        let snapshot = syrup_rail::HostChargeTargetSnapshot::new(
            HostChargeTargetId::new(target_id),
            ChargeAmount::new(1250, CurrencyCode::new("USD")?)?,
        );
        let command = ChargeHostTarget::new(
            syrup_rail::BillingScopeId::new(account.billing_scope_id),
            syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("tok_host_winner")?,
            IdempotencyKey::new("host-reservation-race")?,
            Some(BillingContact::new(
                Some("Mary Ann".into()),
                Some("Smith".into()),
                Some("winner@example.test".into()),
            )?),
        );
        let winner_id = PaymentAttemptId::new(Uuid::now_v7());
        let winner = HostChargeReservation::from_command(
            &command,
            snapshot,
            &gateway,
            winner_id,
            GatewayAccountMode::Live,
        )?;
        let mut transaction = database.pool.begin().await?;
        let outcome =
            reserve_host_charge_in_transaction(&mut transaction, &TestTargets, &winner).await?;
        assert!(matches!(outcome, HostChargeReservationOutcome::Reserved(_)));
        transaction.commit().await?;

        let retry = ChargeHostTarget::new(
            command.billing_scope_id(),
            command.subscriber_id(),
            command.target_id(),
            command.gateway_configuration_id(),
            PaymentToken::new("tok_host_retry")?,
            command.idempotency_key().clone(),
            command.billing_contact().cloned(),
        );
        let contender = HostChargeReservation::from_command(
            &retry,
            snapshot,
            &gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;
        let mut transaction = database.pool.begin().await?;
        let outcome =
            reserve_host_charge_in_transaction(&mut transaction, &TestTargets, &contender).await?;
        transaction.commit().await?;
        let HostChargeReservationOutcome::Replay(attempt) = outcome else {
            panic!("matching contender should replay the durable winner");
        };
        assert_eq!(attempt.identity().attempt_id(), winner_id);
        assert_eq!(
            attempt.request().billing_contact().email(),
            Some("winner@example.test")
        );

        let changed_mode_contender = HostChargeReservation::from_command(
            &retry,
            snapshot,
            &gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Test,
        )?;
        let mut transaction = database.pool.begin().await?;
        let outcome = reserve_host_charge_in_transaction(
            &mut transaction,
            &TestTargets,
            &changed_mode_contender,
        )
        .await?;
        transaction.rollback().await?;
        assert_eq!(
            outcome,
            HostChargeReservationOutcome::GatewayAccountModeChanged
        );

        sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required' WHERE id = $1")
            .bind(winner_id.as_uuid())
            .execute(&database.pool)
            .await?;
        let mut transaction = database.pool.begin().await?;
        let outcome = reserve_host_charge_in_transaction(
            &mut transaction,
            &TestTargets,
            &changed_mode_contender,
        )
        .await?;
        transaction.commit().await?;
        let HostChargeReservationOutcome::Replay(review) = outcome else {
            panic!("an unsubmitted review attempt cannot resume provider submission");
        };
        assert_eq!(review.identity().attempt_id(), winner_id);
        assert_eq!(review.status(), PaymentAttemptStatus::ReviewRequired);

        let changed_contact_retry = ChargeHostTarget::new(
            command.billing_scope_id(),
            command.subscriber_id(),
            command.target_id(),
            command.gateway_configuration_id(),
            PaymentToken::new("tok_host_changed_contact")?,
            command.idempotency_key().clone(),
            Some(BillingContact::new(
                Some("Mary".into()),
                Some("Ann Smith".into()),
                Some("winner@example.test".into()),
            )?),
        );
        let changed_contact_contender = HostChargeReservation::from_command(
            &changed_contact_retry,
            snapshot,
            &gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;
        let mut transaction = database.pool.begin().await?;
        let outcome = reserve_host_charge_in_transaction(
            &mut transaction,
            &TestTargets,
            &changed_contact_contender,
        )
        .await?;
        transaction.rollback().await?;
        assert_eq!(outcome, HostChargeReservationOutcome::IdempotencyConflict);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn low_level_host_charge_submission_guard_restores_or_resolves_readiness_and_rejects_savepoints()
-> Result<(), Box<dyn Error>> {
    use sqlx::Acquire;
    use syrup_rail::{
        GatewayDiagnostic, GatewayError, HostChargePaymentDecision, PaymentResolutionCode,
    };

    let database = TestDatabase::start("rail_hc_subguard").await?;
    let result = async {
        sqlx::query(
            r#"
            CREATE TABLE host_charge_targets (
                id uuid PRIMARY KEY,
                billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL,
                status text NOT NULL,
                amount_cents integer NOT NULL,
                currency text NOT NULL,
                paid_at timestamptz
            )
            "#,
        )
        .execute(&database.pool)
        .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets VALUES ($1, $2, $3, 'pending', 1250, 'USD', NULL)",
        )
        .bind(target_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        let provider_key = GatewayProviderKey::new("nmi")?;
        let gateway = resolved_gateway(
            account,
            Arc::new(ScriptedGateway {
                account_mode: GatewayAccountMode::Live,
                sale_calls: AtomicUsize::new(0),
                outcome: Mutex::new(None),
            }),
        );
        let snapshot = syrup_rail::HostChargeTargetSnapshot::new(
            HostChargeTargetId::new(target_id),
            ChargeAmount::new(1250, CurrencyCode::new("USD")?)?,
        );
        let command = ChargeHostTarget::new(
            syrup_rail::BillingScopeId::new(account.billing_scope_id),
            syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("tok_host_subguard")?,
            IdempotencyKey::new("host-subguard-1")?,
            None,
        );
        let reservation = HostChargeReservation::from_command(
            &command,
            snapshot,
            &gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;
        let mut tx = database.pool.begin().await?;
        assert!(matches!(
            reserve_host_charge_in_transaction(&mut tx, &TestTargets, &reservation).await?,
            HostChargeReservationOutcome::Reserved(_)
        ));
        tx.commit().await?;

        // Nested savepoint admission must be rejected before setting `submitted_at`.
        let mut outer = database.pool.begin().await?;
        let nested = outer.begin().await?;
        assert!(matches!(
            crate::admit_host_charge_submission_with_transaction(
                nested,
                &TestTargets,
                &reservation,
            )
            .await,
            Err(HostChargeApplicationError::InvalidState(_))
        ));
        outer.rollback().await?;

        // Transient readiness unavailability retains the prepared attempt and claim.
        let retained = crate::resolve_host_charge_readiness_failure(
            &database.pool,
            &TestTargets,
            &reservation,
            &provider_key,
            crate::GatewayAccountModeVerificationError::Gateway(GatewayError::Unavailable(
                GatewayDiagnostic::new("transient control-plane timeout"),
            )),
        )
        .await?;
        assert!(retained.is_retained());

        // Top-level admission mints AdmittedHostCharge; pre-submission restoration
        // clears `submitted_at` and keeps the attempt in `Prepared` state for retry.
        let HostChargeAdmissionOutcome::Admitted(admission) =
            crate::admit_host_charge_submission_with_transaction(
                database.pool.begin().await?,
                &TestTargets,
                &reservation,
            )
            .await?
        else {
            return Err("expected host charge admission".into());
        };
        assert!(
            admission
                .attempt()
                .state()
                .timestamps()
                .submitted_at()
                .is_some()
        );
        let restored =
            crate::restore_admitted_host_charge_before_submission(&database.pool, *admission)
                .await?;
        assert_eq!(restored.decision(), HostChargePaymentDecision::Prepared);
        assert!(
            restored
                .attempt()
                .state()
                .timestamps()
                .submitted_at()
                .is_none()
        );

        // Re-admitting succeeds and post-admission cooldown abort clears `submitted_at`
        // and resolves with `StoppedBeforeSubmission`.
        let HostChargeAdmissionOutcome::Admitted(readmitted) =
            crate::admit_host_charge_submission(&database.pool, &TestTargets, &reservation).await?
        else {
            return Err("expected host charge re-admission after restoration".into());
        };
        let aborted = crate::abort_admitted_host_charge_for_cooldown(
            &database.pool,
            &TestTargets,
            *readmitted,
            &provider_key,
            crate::GatewayMutationCooldownScope::Account,
        )
        .await?;
        assert_eq!(
            aborted.decision(),
            HostChargePaymentDecision::StoppedBeforeSubmission {
                code: PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission,
            }
        );
        assert!(
            aborted
                .attempt()
                .state()
                .timestamps()
                .submitted_at()
                .is_none()
        );

        // Rate-limited readiness on a second reservation records the shared provider cooldown.
        let second_command = ChargeHostTarget::new(
            command.billing_scope_id(),
            command.subscriber_id(),
            command.target_id(),
            command.gateway_configuration_id(),
            PaymentToken::new("tok_host_subguard_2")?,
            IdempotencyKey::new("host-subguard-2")?,
            None,
        );
        let second_reservation = HostChargeReservation::from_command(
            &second_command,
            snapshot,
            &gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;
        let mut tx = database.pool.begin().await?;
        assert!(matches!(
            reserve_host_charge_in_transaction(&mut tx, &TestTargets, &second_reservation).await?,
            HostChargeReservationOutcome::Reserved(_)
        ));
        tx.commit().await?;
        let throttled = crate::resolve_host_charge_readiness_failure(
            &database.pool,
            &TestTargets,
            &second_reservation,
            &provider_key,
            crate::GatewayAccountModeVerificationError::Gateway(GatewayError::RateLimited(
                GatewayDiagnostic::new("readiness rate limit"),
            )),
        )
        .await?;
        let resolved = throttled
            .into_resolved()
            .ok_or("expected rate-limited readiness to resolve")?;
        assert_eq!(
            resolved.decision(),
            HostChargePaymentDecision::StoppedBeforeSubmission {
                code: PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission,
            }
        );
        assert_eq!(
            crate::check_gateway_mutation_cooldown(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id),
                &provider_key,
            )
            .await?,
            Some(crate::GatewayMutationCooldownScope::Provider)
        );

        // Stale submission-authority fencing: if exact reconciliation moves an
        // admitted HostCharge to ReviewRequired while a caller still holds
        // `AdmittedHostCharge`, `submit_admitted_host_charge` must NOT contact
        // the gateway, and `restore_admitted_host_charge_before_submission` on
        // another stalled capability retires `submitted_at` so manual failure
        // becomes eligible.
        let fenced_target = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets VALUES ($1, $2, $3, 'pending', 1250, 'USD', NULL)",
        )
        .bind(fenced_target)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        let scripted = Arc::new(ScriptedGateway {
            account_mode: GatewayAccountMode::Live,
            sale_calls: AtomicUsize::new(0),
            outcome: Mutex::new(Some(approved_outcome("txn_must_not_be_sent"))),
        });
        let fenced_gateway =
            resolved_gateway(account, Arc::clone(&scripted) as Arc<dyn PaymentGateway>);
        let fenced_snapshot = syrup_rail::HostChargeTargetSnapshot::new(
            HostChargeTargetId::new(fenced_target),
            ChargeAmount::new(1250, CurrencyCode::new("USD")?)?,
        );
        let fenced_cmd = ChargeHostTarget::new(
            command.billing_scope_id(),
            command.subscriber_id(),
            HostChargeTargetId::new(fenced_target),
            command.gateway_configuration_id(),
            PaymentToken::new("tok_fenced_stale")?,
            IdempotencyKey::new("host-subguard-fenced")?,
            None,
        );
        let fenced_res = HostChargeReservation::from_command(
            &fenced_cmd,
            fenced_snapshot,
            &fenced_gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;
        let mut tx = database.pool.begin().await?;
        assert!(matches!(
            reserve_host_charge_in_transaction(&mut tx, &TestTargets, &fenced_res).await?,
            HostChargeReservationOutcome::Reserved(_)
        ));
        tx.commit().await?;
        let HostChargeAdmissionOutcome::Admitted(stale_submit_cap) =
            crate::admit_host_charge_submission(&database.pool, &TestTargets, &fenced_res).await?
        else {
            return Err("expected fenced host charge admission".into());
        };
        // Simulate exact reconciliation moving the stale admitted attempt to ReviewRequired.
        sqlx::query(
            "UPDATE billing_payment_attempts SET status = 'review_required', review_required_at = clock_timestamp() WHERE id = $1",
        )
        .bind(fenced_res.identity().attempt_id().as_uuid())
        .execute(&database.pool)
        .await?;
        let verified =
            crate::verify_gateway_account_mode(&fenced_gateway, GatewayAccountMode::Live).await?;
        let coordinator = TestCoordinator {
            pool: database.pool.clone(),
            events: Arc::new(Mutex::new(Vec::new())),
        };
        let fenced_result = crate::submit_admitted_host_charge(
            &database.pool,
            &coordinator,
            &TestTargets,
            *stale_submit_cap,
            &fenced_cmd,
            verified,
        )
        .await?;
        assert_eq!(scripted.sale_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            fenced_result,
            HostChargeProviderResult::Payment(ref p)
                if p.status() == PaymentAttemptStatus::ReviewRequired
        ));

        // Reset to `pending` briefly only to mint a fresh capability, then move
        // to `review_required` again and prove `restore_admitted_host_charge_before_submission`
        // retires `submitted_at` so `review_required_attempt_can_be_manually_failed` unlocks.
        sqlx::query(
            "UPDATE billing_payment_attempts SET status = 'pending', submitted_at = NULL, review_required_at = NULL WHERE id = $1",
        )
        .bind(fenced_res.identity().attempt_id().as_uuid())
        .execute(&database.pool)
        .await?;
        let HostChargeAdmissionOutcome::Admitted(retire_cap) =
            crate::admit_host_charge_submission(&database.pool, &TestTargets, &fenced_res).await?
        else {
            return Err("expected second admission for retirement check".into());
        };
        sqlx::query(
            "UPDATE billing_payment_attempts SET status = 'review_required', review_required_at = clock_timestamp() WHERE id = $1",
        )
        .bind(fenced_res.identity().attempt_id().as_uuid())
        .execute(&database.pool)
        .await?;
        let retired =
            crate::restore_admitted_host_charge_before_submission(&database.pool, *retire_cap)
                .await?;
        assert_eq!(retired.status(), PaymentAttemptStatus::ReviewRequired);
        assert!(
            retired
                .attempt()
                .state()
                .timestamps()
                .submitted_at()
                .is_none()
        );
        assert!(syrup_rail::review_required_attempt_can_be_manually_failed(
            retired.attempt()
        ));
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}
