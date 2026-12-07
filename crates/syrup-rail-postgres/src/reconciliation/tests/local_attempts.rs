use chrono::{DateTime, Duration, Utc};

use super::*;

#[tokio::test]
async fn legacy_unsubmitted_initial_review_is_failed_locally_and_unblocks_enrollment()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("recon_init_rev").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "test_gateway").await?;
        let subscriber_id = Uuid::now_v7();
        let plan_key = "legacy_review";
        let legacy =
            insert_stale_enrollment(&database.pool, account, subscriber_id, plan_key).await?;
        sqlx::query(
            r#"
            UPDATE billing_payment_attempts
            SET status = 'review_required',
                gateway_response_text = 'legacy empty exact-query observation'
            WHERE id = $1
            "#,
        )
        .bind(legacy)
        .execute(&database.pool)
        .await?;

        assert!(
            claim_exact_reconciliation_attempts(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id),
            )
            .await?
            .is_empty()
        );
        assert_eq!(
            fail_stale_unsubmitted_subscription_enrollments(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id),
            )
            .await?,
            1
        );
        let state: (String, Option<String>, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT status, resolution_code, submitted_at FROM billing_payment_attempts WHERE id = $1",
        )
        .bind(legacy)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(state.0, "failed");
        assert_eq!(
            state.1.as_deref(),
            Some("subscription_initial_prepared_attempt_expired")
        );
        assert!(state.2.is_none());

        insert_stale_enrollment(&database.pool, account, subscriber_id, plan_key).await?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn stale_local_subscription_charges_fail_without_exact_query() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("recon_charge").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "test_gateway").await?;
        let sibling = create_gateway_account(&database.pool, "test_gateway").await?;
        let stale_at = Utc::now() - Duration::minutes(31);
        let renewal = insert_subscription_charge_attempt(
            &database.pool,
            account,
            "subscription_renewal",
            "pending",
            stale_at,
        )
        .await?;
        let recovery = insert_subscription_charge_attempt(
            &database.pool,
            account,
            "subscription_recovery",
            "review_required",
            stale_at,
        )
        .await?;
        let fresh = insert_subscription_charge_attempt(
            &database.pool,
            account,
            "subscription_renewal",
            "pending",
            Utc::now(),
        )
        .await?;
        let sibling_attempt = insert_subscription_charge_attempt(
            &database.pool,
            sibling,
            "subscription_recovery",
            "pending",
            stale_at,
        )
        .await?;

        assert!(
            claim_exact_reconciliation_attempts(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id),
            )
            .await?
            .is_empty()
        );
        let order =
            syrup_rail::GatewayOrderId::from_correlation(&format!("order_{}", renewal.simple()))?;
        crate::store_compensating_processor_charge(
            &database.pool,
            syrup_rail::PaymentAttemptId::new(renewal),
            &order,
            &syrup_rail::ProcessorEvidence::new(
                Some(syrup_rail::GatewayTransactionId::new("held-renewal")?),
                None,
                None,
                None,
                None,
                None,
                Default::default(),
            ),
        )
        .await?;
        let mut held = database.pool.begin().await?;
        sqlx::query("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 FOR UPDATE")
            .bind(renewal)
            .execute(&mut *held)
            .await?;
        let mut foreground = database.pool.acquire().await?;
        sqlx::query("BEGIN").execute(&mut *foreground).await?;
        let subscription = sqlx::query_scalar(
            "SELECT subscription_id FROM billing_payment_attempts WHERE id = $1",
        )
        .bind(renewal)
        .fetch_one(&mut *foreground)
        .await?;
        assert_eq!(
            crate::attempts::fail_stale_unsubmitted_subscription_charges(
                &mut foreground,
                syrup_rail::SubscriptionId::new(subscription)
            )
            .await?,
            0
        );
        let before: i64 = sqlx::query_scalar("SELECT txid_current()")
            .fetch_one(&mut *foreground)
            .await?;
        // A coordinator may own an explicit SQL transaction outside SQLx's depth tracking.
        held.rollback().await?;
        assert_eq!(
            crate::attempts::fail_stale_unsubmitted_subscription_charges(
                &mut foreground,
                syrup_rail::SubscriptionId::new(subscription)
            )
            .await?,
            1
        );
        let after: i64 = sqlx::query_scalar("SELECT txid_current()")
            .fetch_one(&mut *foreground)
            .await?;
        assert_eq!(after, before);
        sqlx::query("ROLLBACK").execute(&mut *foreground).await?;
        assert_eq!(attempt_status(&database.pool, renewal).await?, "pending");
        let mut held = database.pool.begin().await?;
        sqlx::query("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 FOR UPDATE")
            .bind(renewal)
            .execute(&mut *held)
            .await?;
        assert_eq!(
            fail_stale_unsubmitted_subscription_charges(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id)
            )
            .await?,
            1
        );
        assert_eq!(attempt_status(&database.pool, recovery).await?, "failed");
        assert_eq!(attempt_status(&database.pool, renewal).await?, "pending");
        held.rollback().await?;
        assert_eq!(
            fail_stale_unsubmitted_subscription_charges(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id),
            )
            .await?,
            1
        );
        assert_eq!(attempt_status(&database.pool, renewal).await?, "failed");
        assert_eq!(attempt_status(&database.pool, recovery).await?, "failed");
        assert_eq!(attempt_status(&database.pool, fresh).await?, "pending");
        assert_eq!(
            attempt_status(&database.pool, sibling_attempt).await?,
            "pending"
        );
        let messages: Vec<String> = sqlx::query_scalar(
            r#"
            SELECT gateway_response_text
            FROM billing_payment_attempts
            WHERE id IN ($1, $2)
            ORDER BY attempt_kind
            "#,
        )
        .bind(renewal)
        .bind(recovery)
        .fetch_all(&database.pool)
        .await?;
        assert_eq!(
            messages,
            vec![
                "Subscription recovery was abandoned before gateway submission.".to_owned(),
                "Subscription renewal was abandoned before gateway submission.".to_owned(),
            ]
        );
        let mut ddl = database.pool.begin().await?;
        sqlx::query("LOCK TABLE billing_processor_charges IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *ddl)
            .await?;
        let blocked = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            fail_stale_unsubmitted_subscription_charges(
                &database.pool,
                GatewayAccountId::new(account.gateway_account_id),
            ),
        )
        .await?
        .expect_err("ledger lock must respect the phase timeout");
        assert!(super::super::is_lock_not_available(&blocked));
        ddl.rollback().await?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn stale_empty_query_for_submitted_unknown_renewal_requires_review_without_dunning()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("recon_renew_unk").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "test_gateway").await?;
        let attempt_id = insert_subscription_charge_attempt(
            &database.pool,
            account,
            "subscription_renewal",
            "unknown",
            Utc::now() - Duration::minutes(31),
        )
        .await?;
        sqlx::query("UPDATE billing_payment_attempts SET submitted_at = created_at WHERE id = $1")
            .bind(attempt_id)
            .execute(&database.pool)
            .await?;
        let subscription_before: (String, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT status, next_payment_attempt_at FROM billing_subscriptions \
             WHERE id = (SELECT subscription_id FROM billing_payment_attempts WHERE id = $1)",
        )
        .bind(attempt_id)
        .fetch_one(&database.pool)
        .await?;

        let claimed = claim_exact_reconciliation_attempts(
            &database.pool,
            GatewayAccountId::new(account.gateway_account_id),
        )
        .await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(*claimed[0].identity().attempt_id().as_uuid(), attempt_id);
        assert!(
            apply_exact_query_observation(
                &database.pool,
                &claimed[0],
                ExactQueryObservation::NoTransaction,
            )
            .await?
        );
        assert_eq!(
            attempt_status(&database.pool, attempt_id).await?,
            "review_required"
        );
        let subscription_after: (String, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT status, next_payment_attempt_at FROM billing_subscriptions \
             WHERE id = (SELECT subscription_id FROM billing_payment_attempts WHERE id = $1)",
        )
        .bind(attempt_id)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(subscription_after, subscription_before);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn exact_reconciliation_revalidates_a_charge_only_expiry_after_claim()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("recon_park_claim").await?;
    let result = async {
        let pool = &database.pool;
        let account = create_gateway_account(pool, "test_gateway").await?;
        let gateway = GatewayAccountId::new(account.gateway_account_id);
        let id = insert_subscription_charge_attempt(
            pool, account, "subscription_renewal", "pending", Utc::now() - Duration::minutes(31),
        ).await?;
        sqlx::query("UPDATE billing_payment_attempts SET submitted_at = created_at WHERE id = $1")
            .bind(id).execute(pool).await?;
        let claimed = claim_exact_reconciliation_attempts(pool, gateway).await?;
        assert_eq!(claimed.len(), 1);
        let attempt = &claimed[0];
        crate::store_compensating_processor_charge(
            pool, attempt.identity().attempt_id(), attempt.request().gateway_order_id(),
            &syrup_rail::ProcessorEvidence::new(
                Some(syrup_rail::GatewayTransactionId::new("parked-at-claim")?),
                None, None, None, None, None, Default::default(),
            ),
        ).await?;
        sqlx::query("UPDATE billing_payment_attempts SET updated_at = created_at WHERE id = $1")
            .bind(id).execute(pool).await?;
        // Publish the independent charge change between the candidate query and its fresh read.
        sqlx::raw_sql(
            "CREATE FUNCTION park_charge_on_claim() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
                    state_code = 'subscription_approved_period_expired', reconciliation_required_at = NULL,
                    external_reversal_required_at = clock_timestamp() WHERE attempt_id = NEW.id;
                RETURN NEW;
            END $$;
            CREATE TRIGGER park_on_claim AFTER UPDATE OF updated_at ON billing_payment_attempts
            FOR EACH ROW EXECUTE FUNCTION park_charge_on_claim();"
        ).execute(pool).await?;
        assert!(claim_exact_reconciliation_attempts(pool, gateway).await?.is_empty());
        let code: String = sqlx::query_scalar("SELECT state_code FROM billing_processor_charges WHERE attempt_id = $1")
            .bind(id).fetch_one(pool).await?;
        assert_eq!(code, "subscription_approved_period_expired");
        sqlx::query("DROP TRIGGER park_on_claim ON billing_payment_attempts").execute(pool).await?;
        sqlx::query("UPDATE billing_processor_charges SET progression_state = 'pending',
            state_code = NULL, external_reversal_required_at = NULL WHERE attempt_id = $1")
            .bind(id).execute(pool).await?;
        let mut writer = pool.begin().await?;
        sqlx::query("UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
            state_code = 'subscription_approved_period_expired', external_reversal_required_at = clock_timestamp()
            WHERE attempt_id = $1").bind(id).execute(&mut *writer).await?;
        let blocked = apply_exact_query_observation(pool, attempt, ExactQueryObservation::NoTransaction)
            .await.expect_err("an in-flight park fences a negative exact observation");
        assert!(matches!(blocked, crate::PaymentAttemptStoreError::Sql(ref e) if crate::reconciliation::is_lock_not_available(e)));
        writer.commit().await?;
        for observation in [ExactQueryObservation::NoTransaction, ExactQueryObservation::MalformedResponse] {
            assert!(!apply_exact_query_observation(pool, attempt, observation).await?);
        }
        assert_eq!(attempt_status(pool, id).await?, "pending");
        Ok::<_, Box<dyn Error>>(())
    }.await;
    database.cleanup().await?;
    result
}

#[tokio::test]
async fn stale_cleanup_preserves_open_attempts_with_a_matching_attested_reversal()
-> Result<(), Box<dyn Error>> {
    struct NoopReversalHost;

    #[async_trait::async_trait]
    impl crate::ExternalReversalHostStore for NoopReversalHost {
        async fn lock_target(
            &self,
            _connection: &mut sqlx::PgConnection,
            _target: syrup_rail::ExternalReversalHostChargeRelease,
        ) -> Result<(), crate::ExternalReversalHostStoreError> {
            Ok(())
        }

        async fn release(
            &self,
            _connection: &mut sqlx::PgConnection,
            _release: syrup_rail::ExternalReversalHostChargeRelease,
        ) -> Result<
            crate::ExternalReversalHostTransitionOutcome,
            crate::ExternalReversalHostStoreError,
        > {
            Ok(crate::ExternalReversalHostTransitionOutcome::Unchanged)
        }
    }

    let database = TestDatabase::start("recon_stale_rev").await?;
    let result = async {
        let pool = &database.pool;
        let account = create_gateway_account(pool, "test_gateway").await?;
        let gateway = GatewayAccountId::new(account.gateway_account_id);
        let stale_at = Utc::now() - Duration::minutes(31);
        let initial =
            insert_stale_enrollment(pool, account, Uuid::now_v7(), "attested_initial").await?;
        let renewal = insert_subscription_charge_attempt(
            pool,
            account,
            "subscription_renewal",
            "review_required",
            stale_at,
        )
        .await?;
        let recovery = insert_subscription_charge_attempt(
            pool,
            account,
            "subscription_recovery",
            "review_required",
            stale_at,
        )
        .await?;

        let actor = syrup_rail::ActorId::new(Uuid::now_v7());
        let reason = syrup_rail::ExternalReversalReason::new("refunded matching sale")?;
        let mut replay_targets = Vec::new();
        for id in [initial, renewal, recovery] {
            let own_txn = format!("own_sale_{}", id.simple());
            let other_txn = format!("other_sale_{}", id.simple());
            sqlx::query(
                "UPDATE billing_payment_attempts
                 SET status = 'review_required', gateway_transaction_id = $2,
                     review_required_at = created_at
                 WHERE id = $1",
            )
            .bind(id)
            .bind(&own_txn)
            .execute(pool)
            .await?;
            let order_id: String = sqlx::query_scalar(
                "SELECT gateway_order_id FROM billing_payment_attempts WHERE id = $1",
            )
            .bind(id)
            .fetch_one(pool)
            .await?;
            for sale in [&other_txn, &own_txn] {
                crate::store_compensating_processor_charge(
                    pool,
                    syrup_rail::PaymentAttemptId::new(id),
                    &syrup_rail::GatewayOrderId::from_generated_attempt(
                        &order_id,
                        syrup_rail::PaymentAttemptId::new(id),
                    )
                    .or_else(|_| syrup_rail::GatewayOrderId::from_correlation(&order_id))?,
                    &syrup_rail::ProcessorEvidence::new(
                        Some(syrup_rail::GatewayTransactionId::new(sale)?),
                        None,
                        None,
                        None,
                        None,
                        None,
                        Default::default(),
                    ),
                )
                .await?;
            }
            let own_charge: Uuid = sqlx::query_scalar(
                "SELECT id FROM billing_processor_charges
                 WHERE attempt_id = $1 AND charge_role = 'additional'",
            )
            .bind(id)
            .fetch_one(pool)
            .await?;
            sqlx::query(
                "UPDATE billing_processor_charges
                 SET progression_state = 'external_reversal_required',
                     reconciliation_required_at = NULL,
                     external_reversal_required_at = clock_timestamp()
                 WHERE id = $1",
            )
            .bind(own_charge)
            .execute(pool)
            .await?;
            let crate::ExternalReversalAttestationOutcome::Attested { attestation, .. } =
                crate::attest_external_reversal(
                    pool,
                    &NoopReversalHost,
                    syrup_rail::ProcessorChargeId::new(own_charge),
                    actor,
                    syrup_rail::ExternalReversalKind::Refund,
                    &syrup_rail::GatewayTransactionId::new(&own_txn)?,
                    &reason,
                )
                .await?
            else {
                return Err("expected matching additional charge attestation".into());
            };
            // Recreate the open unsubmitted review state left by an older writer.
            sqlx::query(
                "UPDATE billing_payment_attempts
                 SET status = 'review_required', resolution_code = NULL,
                     resolved_at = NULL, submitted_at = NULL,
                     created_at = $2, updated_at = $2
                 WHERE id = $1",
            )
            .bind(id)
            .bind(stale_at)
            .execute(pool)
            .await?;
            replay_targets.push((id, own_charge, own_txn, attestation));
        }

        assert_eq!(
            fail_stale_unsubmitted_subscription_enrollments(pool, gateway).await?,
            0
        );
        assert_eq!(
            fail_stale_unsubmitted_subscription_charges(pool, gateway).await?,
            0
        );

        for (id, own_charge, own_txn, attestation) in replay_targets {
            assert_eq!(attempt_status(pool, id).await?, "review_required");
            let crate::ExternalReversalAttestationOutcome::Replayed { attempt, .. } =
                crate::attest_external_reversal(
                    pool,
                    &NoopReversalHost,
                    syrup_rail::ProcessorChargeId::new(own_charge),
                    actor,
                    syrup_rail::ExternalReversalKind::Refund,
                    &syrup_rail::GatewayTransactionId::new(own_txn)?,
                    &reason,
                )
                .await?
            else {
                return Err("expected settlement replay after stale scan".into());
            };
            assert_eq!(attempt.status(), syrup_rail::PaymentAttemptStatus::Failed);
            assert_eq!(
                attempt.state().resolution_code(),
                Some(attestation.final_resolution_code())
            );
            assert_eq!(
                attempt.state().timestamps().resolved_at(),
                Some(attestation.attested_at())
            );
        }
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    database.cleanup().await?;
    result
}

async fn insert_subscription_charge_attempt(
    pool: &sqlx::PgPool,
    account: crate::test_support::GatewayAccountFixture,
    kind: &str,
    status: &str,
    created_at: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let subscriber_id = Uuid::now_v7();
    let payment_method_id = Uuid::now_v7();
    let subscription_id = Uuid::now_v7();
    let attempt_id = Uuid::now_v7();
    let transaction_id = format!("initial_{}", attempt_id.simple());
    let period_start_at = Utc::now() - Duration::days(1);
    sqlx::query(
        r#"
        INSERT INTO billing_payment_methods (
            id, billing_scope_id, subscriber_id, gateway_account_id,
            gateway_payment_method_reference, status
        ) VALUES ($1, $2, $3, $4, $5, 'active')
        "#,
    )
    .bind(payment_method_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(account.gateway_account_id)
    .bind(format!("method_{}", attempt_id.simple()))
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO billing_subscriptions (
            required_gateway_account_mode,
            id, billing_scope_id, subscriber_id, plan_key, status,
            gateway_account_id, payment_method_id, amount_cents, currency,
            current_period_start_at, current_period_end_at, next_renewal_at,
            initial_transaction_id, phase, recurring_period_kind,
            recurring_period_count, dunning_retry_delays_seconds,
            dunning_exhaustion, past_due_access, next_payment_attempt_at
        ) VALUES (
            'live',
            $1, $2, $3, 'test_plan', 'active', $4, $5, 100, 'USD',
            $6 - interval '1 month', $6, $6, $7, 'recurring',
            'calendar_months', 1, ARRAY[]::bigint[], 'remain_past_due',
            'suspend_immediately', $6
        )
        "#,
    )
    .bind(subscription_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(account.gateway_account_id)
    .bind(payment_method_id)
    .bind(period_start_at)
    .bind(&transaction_id)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO billing_payment_attempts (
            required_gateway_account_mode,
            id, billing_scope_id, subscriber_id, plan_key, subscription_id,
            payment_method_id, attempt_kind, status, idempotency_key,
            request_fingerprint, amount_cents, currency,
            billing_period_start_at, billing_period_end_at,
            gateway_account_id, gateway_configuration_id, gateway_order_id,
            subscription_expected_payment_method_id,
            subscription_expected_initial_transaction_id,
            subscription_expected_status, created_at, updated_at
        ) VALUES (
            'live',
            $1, $2, $3, 'test_plan', $4, $5, $6, $7, $8, $9, 100, 'USD',
            $10, $10 + interval '1 month', $11, $12, $13,
            $5, $14, 'active', $15, $15
        )
        "#,
    )
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(subscription_id)
    .bind(payment_method_id)
    .bind(kind)
    .bind(status)
    .bind(format!("idem_{}", attempt_id.simple()))
    .bind(format!("fingerprint_{}", attempt_id.simple()))
    .bind(period_start_at)
    .bind(account.gateway_account_id)
    .bind(account.gateway_configuration_id)
    .bind(format!("order_{}", attempt_id.simple()))
    .bind(transaction_id)
    .bind(created_at)
    .execute(pool)
    .await?;
    Ok(attempt_id)
}
