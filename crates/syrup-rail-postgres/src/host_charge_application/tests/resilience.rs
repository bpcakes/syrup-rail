use super::*;

#[tokio::test]
async fn unreserved_rate_limit_avoids_attempt_and_extends_provider_cooldown()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_host_rate").await?;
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

        let gateway = Arc::new(RateLimitedAfterReservationGateway {
            readiness_calls: AtomicUsize::new(0),
            sale_calls: AtomicUsize::new(0),
        });
        let resolver = Arc::new(StaticResolver {
            gateway: resolved_gateway(account, gateway.clone()),
            calls: AtomicUsize::new(0),
        });
        let admission = Arc::new(PermitAdmission {
            calls: AtomicUsize::new(0),
        });
        let service = SubscriptionBillingService::new(
            database.pool.clone(),
            Arc::new(UnusedOffers),
            resolver,
            admission.clone(),
            Arc::new(TestCoordinator {
                pool: database.pool.clone(),
                events: Arc::new(Mutex::new(Vec::new())),
            }),
        )
        .with_host_charge_targets(Arc::new(TestTargets));
        let command = ChargeHostTarget::new(
            syrup_rail::BillingScopeId::new(account.billing_scope_id),
            syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("tok_host_throttled")?,
            IdempotencyKey::new("host-throttled")?,
            None,
        );

        let error = service
            .charge_host_target(command)
            .await
            .expect_err("provider throttle must be reported");
        assert!(matches!(
            error,
            crate::SubscriptionBillingServiceError::GatewayMutationCooldown {
                scope: crate::GatewayMutationCooldownScope::Provider
            }
        ));
        assert_eq!(gateway.readiness_calls.load(Ordering::SeqCst), 1);
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 0);

        let attempt_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM billing_payment_attempts \
             WHERE billing_scope_id = $1 AND subscriber_id = $2",
        )
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(attempt_count, 0);
        assert_eq!(admission.calls.load(Ordering::SeqCst), 0);
        let cooldown_is_active: bool = sqlx::query_scalar(
            "SELECT rate_limited_until > clock_timestamp() FROM billing_gateway_provider_rate_limits WHERE provider_key = 'nmi'",
        )
        .fetch_one(&database.pool)
        .await?;
        assert!(cooldown_is_active);
        let target_status: String =
            sqlx::query_scalar("SELECT status FROM host_charge_targets WHERE id = $1")
                .bind(target_id)
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(target_status, "pending");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn terminal_approval_race_does_not_mark_host_target_paid() -> Result<(), Box<dyn Error>> {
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

        let gateway = Arc::new(TerminalRaceGateway {
            pool: database.pool.clone(),
            sale_calls: AtomicUsize::new(0),
        });
        let resolver = Arc::new(StaticResolver {
            gateway: resolved_gateway(account, gateway.clone()),
            calls: AtomicUsize::new(0),
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let service = SubscriptionBillingService::new(
            database.pool.clone(),
            Arc::new(UnusedOffers),
            resolver,
            Arc::new(PermitAdmission {
                calls: AtomicUsize::new(0),
            }),
            Arc::new(TestCoordinator {
                pool: database.pool.clone(),
                events: Arc::clone(&events),
            }),
        )
        .with_host_charge_targets(Arc::new(TestTargets));
        let command = ChargeHostTarget::new(
                syrup_rail::BillingScopeId::new(account.billing_scope_id),
                syrup_rail::SubscriberId::new(subscriber_id),
                HostChargeTargetId::new(target_id),
                GatewayConfigurationId::new(account.gateway_configuration_id),
                PaymentToken::new("tok_host_race")?,
                IdempotencyKey::new("host-race")?,
                None,
            );
        let payment = service.charge_host_target(command.clone()).await?;

        assert_eq!(payment.status(), PaymentAttemptStatus::Unknown);
        assert_eq!(payment.attempt().status(), PaymentAttemptStatus::Failed);
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 1);
        assert!(events.lock().await.is_empty());
        let target_status: String =
            sqlx::query_scalar("SELECT status FROM host_charge_targets WHERE id = $1")
                .bind(target_id)
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(target_status, "pending");
        let charge_state: String = sqlx::query_scalar(
            "SELECT progression_state FROM billing_processor_charges WHERE attempt_id = $1",
        )
        .bind(payment.attempt().identity().attempt_id().as_uuid())
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(charge_state, "external_reversal_required");
        assert!(payment.decision().has_charge_awaiting_reversal);
        assert!(matches!(payment.decision().outcome, syrup_rail::HostChargePaymentOutcome::Failed { .. }));
        assert_eq!(service.charge_host_target(command).await?.decision(), payment.decision());
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 1);
        let identity = payment.attempt().identity();
        let additional = service.apply_reconciled_host_charge_outcome(
            identity.billing_scope_id(), identity.attempt_id(), &approved_outcome("host_additional_sale"),
        ).await?;
        assert!(matches!(additional.decision().outcome, syrup_rail::HostChargePaymentOutcome::Failed { .. }));
        assert!(additional.decision().has_charge_awaiting_reversal);
        assert!(additional.has_unattached_approved_evidence());
        // Replay the ledger snapshot left by a primary refund attestation.
        struct NoopReversalRelease;

        #[async_trait]
        impl crate::ExternalReversalHostStore for NoopReversalRelease {
            async fn lock_target(
                &self,
                _connection: &mut PgConnection,
                _target: syrup_rail::ExternalReversalHostChargeRelease,
            ) -> Result<(), crate::ExternalReversalHostStoreError> {
                Ok(())
            }

            async fn release(
                &self,
                _: &mut PgConnection,
                _: syrup_rail::ExternalReversalHostChargeRelease,
            ) -> Result<
                crate::ExternalReversalHostTransitionOutcome,
                crate::ExternalReversalHostStoreError,
            > {
                Ok(crate::ExternalReversalHostTransitionOutcome::Unchanged)
            }
        }

        let primary_charge: Uuid = sqlx::query_scalar(
            "SELECT id FROM billing_processor_charges WHERE attempt_id = $1 AND charge_role = 'primary'",
        )
        .bind(identity.attempt_id().as_uuid())
        .fetch_one(&database.pool)
        .await?;
        let crate::ExternalReversalAttestationOutcome::Attested { attestation, .. } =
            crate::attest_external_reversal(
                &database.pool,
                &NoopReversalRelease,
                syrup_rail::ProcessorChargeId::new(primary_charge),
                syrup_rail::ActorId::new(Uuid::now_v7()),
                syrup_rail::ExternalReversalKind::Refund,
                &GatewayTransactionId::new("host_txn_terminal_race")?,
                &syrup_rail::ExternalReversalReason::new("verified primary refund")?,
            )
            .await?
        else {
            return Err("expected primary refund attestation".into());
        };
        let code = attestation.final_resolution_code();
        sqlx::query("UPDATE billing_payment_attempts SET resolution_code = $2 WHERE id = $1")
            .bind(identity.attempt_id().as_uuid())
            .bind(code.as_str())
            .execute(&database.pool)
            .await?;
        let replay = service
            .apply_reconciled_host_charge_outcome(
                identity.billing_scope_id(),
                identity.attempt_id(),
                &approved_outcome("host_txn_terminal_race"),
            )
            .await?;
        assert_eq!(
            replay.decision(),
            syrup_rail::PaymentDecision {
                outcome: syrup_rail::HostChargePaymentOutcome::ExternallyReversed { code },
                has_charge_awaiting_reversal: true,
            }
        );
        let fallback = durably_park_host_charge_approved(
            &database.pool,
            &TestTargets,
            &HostChargeReservation::from_attempt(payment.attempt())?,
            &approved_outcome("host_txn_terminal_race")
                .approved_evidence()
                .unwrap(),
        )
        .await?;
        assert_eq!(fallback.decision(), replay.decision());
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
async fn matching_retry_resumes_prepared_attempt_without_readiness_loser_overwrite()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_host_resume").await?;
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

        let (readiness_started_tx, readiness_started_rx) = oneshot::channel();
        let (sale_started_tx, sale_started_rx) = oneshot::channel();
        let gateway = Arc::new(RacingPreparedRetryGateway {
            readiness_calls: AtomicUsize::new(0),
            sale_calls: AtomicUsize::new(0),
            blocked_readiness_started: Mutex::new(Some(readiness_started_tx)),
            sale_started: Mutex::new(Some(sale_started_tx)),
            release_readiness: Notify::new(),
            release_sale: Notify::new(),
        });
        let command = ChargeHostTarget::new(
            syrup_rail::BillingScopeId::new(account.billing_scope_id),
            syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("tok_host_resume")?,
            IdempotencyKey::new("host-resume")?,
            None,
        );
        let resolved = resolved_gateway(account, gateway.clone());
        let reservation = HostChargeReservation::from_command(
            &command,
            syrup_rail::HostChargeTargetSnapshot::new(
                HostChargeTargetId::new(target_id),
                ChargeAmount::new(1250, CurrencyCode::new("USD")?)?,
            ),
            &resolved,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;
        let mut transaction = database.pool.begin().await?;
        assert!(matches!(
            reserve_host_charge_in_transaction(&mut transaction, &TestTargets, &reservation,)
                .await?,
            HostChargeReservationOutcome::Reserved(_)
        ));
        transaction.commit().await?;
        let service = SubscriptionBillingService::new(
            database.pool.clone(),
            Arc::new(UnusedOffers),
            Arc::new(StaticResolver {
                gateway: resolved,
                calls: AtomicUsize::new(0),
            }),
            Arc::new(PermitAdmission {
                calls: AtomicUsize::new(0),
            }),
            Arc::new(TestCoordinator {
                pool: database.pool.clone(),
                events: Arc::new(Mutex::new(Vec::new())),
            }),
        )
        .with_host_charge_targets(Arc::new(TestTargets));

        let first_service = service.clone();
        let first_command = command.clone();
        let first =
            tokio::spawn(async move { first_service.charge_host_target(first_command).await });
        readiness_started_rx.await?;
        let retry = ChargeHostTarget::new(
            command.billing_scope_id(),
            command.subscriber_id(),
            command.target_id(),
            command.gateway_configuration_id(),
            PaymentToken::new("tok_host_resume_retry")?,
            command.idempotency_key().clone(),
            command.billing_contact().cloned(),
        );
        let second_service = service.clone();
        let second = tokio::spawn(async move { second_service.charge_host_target(retry).await });
        sale_started_rx.await?;
        gateway.release_readiness.notify_one();
        let first = first.await??;
        assert_eq!(first.status(), PaymentAttemptStatus::Pending);
        assert!(
            first
                .attempt()
                .state()
                .timestamps()
                .submitted_at()
                .is_some()
        );
        gateway.release_sale.notify_one();
        let second = second.await??;
        assert_eq!(second.status(), PaymentAttemptStatus::Approved);
        assert_eq!(first.attempt().identity(), second.attempt().identity());
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 1);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}

struct NoIndependentReversalRelease;

#[async_trait]
impl crate::ExternalReversalHostStore for NoIndependentReversalRelease {
    async fn lock_target(
        &self,
        _connection: &mut PgConnection,
        _target: syrup_rail::ExternalReversalHostChargeRelease,
    ) -> Result<(), crate::ExternalReversalHostStoreError> {
        Ok(())
    }

    async fn release(
        &self,
        _: &mut PgConnection,
        _: syrup_rail::ExternalReversalHostChargeRelease,
    ) -> Result<crate::ExternalReversalHostTransitionOutcome, crate::ExternalReversalHostStoreError>
    {
        panic!("attesting a separate sale does not release an unresolved host target")
    }
}

#[tokio::test]
async fn identifying_an_attested_additional_sale_settles_only_that_sale()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("host_late_id").await?;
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

        let unknown = GatewayPaymentOutcome::new(GatewayPaymentStatus::Unknown, ProcessorEvidence::default());
        let gateway = Arc::new(ScriptedGateway {
            account_mode: GatewayAccountMode::Live, sale_calls: AtomicUsize::new(0),
            outcome: Mutex::new(Some(unknown)),
        });
        let coordinator = Arc::new(TestCoordinator { pool: database.pool.clone(), events: Arc::default() });
        let service = SubscriptionBillingService::new(database.pool.clone(), Arc::new(UnusedOffers),
            Arc::new(StaticResolver { gateway: resolved_gateway(account, gateway.clone()), calls: AtomicUsize::new(0) }),
            Arc::new(PermitAdmission { calls: AtomicUsize::new(0) }), coordinator.clone(),
        ).with_host_charge_targets(Arc::new(TestTargets));
        let scope = syrup_rail::BillingScopeId::new(account.billing_scope_id);
        let command = ChargeHostTarget::new(scope, syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id), GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("opaque")?, IdempotencyKey::new("identified-late")?, None);
        let first = service.charge_host_target(command.clone()).await?;
        let attempt = first.attempt();
        let id = attempt.identity().attempt_id();
        let pool = &database.pool;
        for sale in ["unrelated-sale", "later-identified"] {
            crate::store_compensating_processor_charge(pool, id, attempt.request().gateway_order_id(), approved_outcome(sale).evidence()).await?;
        }
        let charge = sqlx::query_scalar("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 AND charge_role = 'additional'")
            .bind(id.as_uuid()).fetch_one(pool).await?;
        let txn = GatewayTransactionId::new("later-identified")?;
        let crate::ExternalReversalAttestationOutcome::Attested { attempt, attestation } = crate::attest_external_reversal(
            pool, &NoIndependentReversalRelease, syrup_rail::ProcessorChargeId::new(charge), syrup_rail::ActorId::new(Uuid::now_v7()),
            syrup_rail::ExternalReversalKind::Refund, &txn, &syrup_rail::ExternalReversalReason::new("verified refund")?,
        ).await? else { return Err("expected a verified reversal".into()); };
        assert_eq!(attempt.status(), PaymentAttemptStatus::Unknown);
        let identified = GatewayPaymentOutcome::new(GatewayPaymentStatus::Unknown,
            ProcessorEvidence::new(Some(txn), None, None, None, None, None, Default::default()));
        sqlx::query("UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
            external_reversal_required_at = now(), externally_reversed_at = NULL WHERE id = $1")
            .bind(charge).execute(pool).await?;
        let readonly = service.charge_host_target(command.clone()).await?;
        assert!(!readonly.decision().has_charge_awaiting_reversal);
        let raw: String = sqlx::query_scalar("SELECT progression_state FROM billing_processor_charges WHERE id = $1")
            .bind(charge).fetch_one(pool).await?;
        assert_eq!(raw, "external_reversal_required");
        let restored = apply_reconciled_host_charge_gateway_outcome(pool, coordinator.as_ref(),
            &TestTargets, scope, id, &approved_outcome("later-identified")).await?;
        assert_eq!(restored.attempt().status(), PaymentAttemptStatus::Unknown);
        assert!(!restored.decision().has_charge_awaiting_reversal);
        assert_eq!(restored.decision(), service.charge_host_target(command.clone()).await?.decision());

        let sibling = Uuid::now_v7();
        sqlx::query("INSERT INTO billing_payment_attempts (
            id, required_gateway_account_mode, billing_scope_id, subscriber_id, host_charge_target_id,
            attempt_kind, status, idempotency_key, request_fingerprint, amount_cents, currency,
            gateway_account_id, gateway_configuration_id, gateway_order_id, resolved_at)
            SELECT $2, required_gateway_account_mode, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, 'failed', 'earlier-key', request_fingerprint, amount_cents, currency,
                gateway_account_id, gateway_configuration_id, 'earlier-host-order', now()
            FROM billing_payment_attempts WHERE id = $1")
            .bind(id.as_uuid()).bind(sibling).execute(pool).await?;
        for owner in [id.into_uuid(), sibling] {
            let mut inserting = pool.begin().await?;
            sqlx::query("INSERT INTO billing_processor_charges
                (id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id, gateway_transaction_id,
                 charge_role, progression_state, observed_at, attempt_kind, host_charge_target_id, amount_cents, currency)
                SELECT $2, id, billing_scope_id, gateway_account_id, gateway_order_id, 'in-flight-extra',
                    'additional', 'pending', now(), attempt_kind, host_charge_target_id, amount_cents, currency
                FROM billing_payment_attempts WHERE id = $1")
                .bind(owner).bind(Uuid::now_v7()).execute(&mut *inserting).await?;
            let blocked = apply_reconciled_host_charge_gateway_outcome(pool, coordinator.as_ref(),
                &TestTargets, scope, id, &identified).await.expect_err("the uncommitted sale must fence reversal settlement");
            assert!(matches!(blocked, HostChargeApplicationError::Attempt(PaymentAttemptStoreError::Sql(ref error))
                | HostChargeApplicationError::Sql(ref error) if crate::reconciliation::is_lock_not_available(error)));
            inserting.rollback().await?;
        }
        let resolved = apply_reconciled_host_charge_gateway_outcome(pool, coordinator.as_ref(), &TestTargets, scope, id, &identified).await?;
        assert_eq!(resolved.decision().outcome, syrup_rail::HostChargePaymentOutcome::ExternallyReversed { code: attestation.final_resolution_code() });
        assert_eq!(resolved.attempt().state().timestamps().resolved_at(), Some(attestation.attested_at()));
        assert!(resolved.decision().has_charge_awaiting_reversal);
        for outcome in [
            approved_outcome("later-identified"),
            GatewayPaymentOutcome::new(GatewayPaymentStatus::Declined, identified.evidence().clone()),
            GatewayPaymentOutcome::new(GatewayPaymentStatus::Failed, ProcessorEvidence::default()),
        ] {
            if outcome.evidence().transaction_id().is_none() {
                sqlx::query("UPDATE host_charge_targets SET status = 'reversed' WHERE id = $1")
                    .bind(target_id).execute(pool).await?;
            }
            // Recreate the open state left by a writer that only settled physical primaries.
            sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required',
                resolution_code = NULL, resolved_at = NULL, review_required_at = now() WHERE id = $1")
                .bind(id.as_uuid()).execute(pool).await?;
            let replay = apply_reconciled_host_charge_gateway_outcome(pool, coordinator.as_ref(), &TestTargets, scope, id, &outcome).await?;
            assert_eq!(replay.decision(), resolved.decision());
            assert_eq!(replay.attempt().state().timestamps().resolved_at(), Some(attestation.attested_at()));
        }
        sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required',
            resolution_code = NULL, resolved_at = NULL WHERE id = $1")
            .bind(id.as_uuid()).execute(pool).await?;
        let sparse = GatewayPaymentOutcome::new(GatewayPaymentStatus::Approved,
            ProcessorEvidence::new(None, None, Some(GatewayDiagnostic::new("1")), None, None, None, Default::default()));
        let refused = apply_reconciled_host_charge_gateway_outcome(pool, coordinator.as_ref(),
            &RefusingTransitionTargets(HostChargeTargetNoChange::InapplicableState), scope, id, &sparse).await?;
        assert_eq!(refused.attempt().status(), PaymentAttemptStatus::ReviewRequired);
        let parked = apply_reconciled_host_charge_gateway_outcome(pool, coordinator.as_ref(), &TestTargets, scope, id, &sparse).await?;
        assert_eq!(parked.decision(), resolved.decision());
        assert_eq!(parked.attempt().state().timestamps().resolved_at(), Some(attestation.attested_at()));
        let unresolved: i64 = sqlx::query_scalar("SELECT count(*) FROM billing_processor_charges
            WHERE attempt_id = $1 AND gateway_transaction_id IS NULL AND progression_state = 'reconciliation_required'")
            .bind(id.as_uuid()).fetch_one(pool).await?;
        assert_eq!(unresolved, 1);
        // A terminal winner can already be visible when the target-first retry locks.
        let other = approved_outcome("unrelated-sale");
        let winner = unknown::settle_identified_host_reversal(pool, &TestTargets,
            &HostChargeReservation::from_attempt(parked.attempt())?, other.evidence()).await?;
        assert_eq!(winner.decision(), resolved.decision());
        assert_eq!(winner.observation_diagnostics(), &[GatewayPaymentDiagnostic::InvalidOrConflictingTransactionIdentifier]);
        assert_eq!(service.charge_host_target(command).await?.decision(), resolved.decision());
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 1);
        Ok::<_, Box<dyn Error>>(())
    }.await;
    database.cleanup().await?;
    result
}
