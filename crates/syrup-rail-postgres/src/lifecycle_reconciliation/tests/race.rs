use super::*;

struct ApproveHostChargeAfterFirstRead {
    pool: PgPool,
    attempt_id: Uuid,
    target_id: Uuid,
    transaction_id: &'static str,
    calls: AtomicU64,
}

#[async_trait]
impl CandidateReadRaceHook for ApproveHostChargeAfterFirstRead {
    async fn after_unlocked_candidate_read(&self) {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            sqlx::query("UPDATE host_charge_targets SET status = 'paid' WHERE id = $1")
                .bind(self.target_id)
                .execute(&self.pool)
                .await
                .expect("concurrent target paid update");
            sqlx::query(
                r#"
                UPDATE billing_payment_attempts
                SET status = 'approved',
                    gateway_transaction_id = $2,
                    resolved_at = clock_timestamp(),
                    updated_at = clock_timestamp()
                WHERE id = $1
                "#,
            )
            .bind(self.attempt_id)
            .bind(self.transaction_id)
            .execute(&self.pool)
            .await
            .expect("concurrent attempt approval update");
        }
    }
}

#[tokio::test]
async fn reversal_matching_retries_in_fresh_transaction_when_host_charge_becomes_eligible()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_life_race").await?;
    let result = async {
        let fixture = create_gateway_account(&database.pool, "nmi").await?;
        let account = lifecycle_account(fixture, "nmi");
        sqlx::query(
            r#"
            CREATE TABLE host_charge_targets (
                id uuid PRIMARY KEY,
                billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL,
                status text NOT NULL,
                reversal_kind text,
                reversed_at timestamptz
            )
            "#,
        )
        .execute(&database.pool)
        .await?;

        // 1. 0-to-1 approval race: attempt starts `pending` during unlocked Read,
        // commits `approved` before LockForUpdate, rolls back, retries in a fresh
        // transaction locking target before attempts, and allows later batch items.
        let subscriber_id = Uuid::now_v7();
        let raced_target_id = Uuid::now_v7();
        let raced_attempt_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'pending')",
        )
        .bind(raced_target_id)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, submitted_at
            ) VALUES (
                'live',
                $1, $2, $3, $4, 'host_charge', 'pending', $5, $6,
                750, 'USD', $7, $8, $9, clock_timestamp()
            )
            "#,
        )
        .bind(raced_attempt_id)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .bind(raced_target_id)
        .bind(format!("idem-{raced_attempt_id}"))
        .bind(format!("fp-{raced_attempt_id}"))
        .bind(fixture.gateway_account_id)
        .bind(fixture.gateway_configuration_id)
        .bind(format!("order-{}", raced_attempt_id.simple()))
        .execute(&database.pool)
        .await?;

        let second_target_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'paid')",
        )
        .bind(second_target_id)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        let now = Utc::now();
        insert_host_attempt(
            &database.pool,
            fixture,
            subscriber_id,
            second_target_id,
            "txn-race-following",
            600,
            now,
        )
        .await?;

        let host_targets = ExactHostTargets::default();
        let hook = ApproveHostChargeAfterFirstRead {
            pool: database.pool.clone(),
            attempt_id: raced_attempt_id,
            target_id: raced_target_id,
            transaction_id: "txn-race-0-to-1",
            calls: AtomicU64::new(0),
        };
        let raced_evidence = GatewayLifecycleEvidence::new(
            Some(GatewayTransactionId::new("txn-race-0-to-1")?),
            None,
            GatewayLifecycleState::Refunded {
                cumulative_refunded_cents: CumulativeRefundCents::new(750)?,
            },
            Some(GatewayDiagnostic::new("complete")),
            Some(GatewayDiagnostic::new("refund")),
            Some(now),
        )?;
        let following_evidence = GatewayLifecycleEvidence::new(
            Some(GatewayTransactionId::new("txn-race-following")?),
            None,
            GatewayLifecycleState::Refunded {
                cumulative_refunded_cents: CumulativeRefundCents::new(600)?,
            },
            Some(GatewayDiagnostic::new("complete")),
            Some(GatewayDiagnostic::new("refund")),
            Some(now),
        )?;

        let mut summary = GatewayLifecycleReconciliationSummary::default();
        for item in [&raced_evidence, &following_evidence] {
            let app = apply_or_stage_evidence_inner(
                &database.pool,
                &host_targets,
                &account,
                StoredEvidence::from(item),
                None,
                Some(&hook),
            )
            .await?;
            summary.record_application(app);
        }
        assert_eq!(hook.calls.load(Ordering::SeqCst), 3);
        assert_eq!(host_targets.locks.load(Ordering::SeqCst), 2);
        assert_eq!(host_targets.calls.load(Ordering::SeqCst), 2);
        assert_eq!(summary.applied(), 2);
        assert_eq!(summary.staged(), 0);
        assert_eq!(summary.skipped(), 0);

        let raced_state: (Option<String>, Option<i32>, String) = sqlx::query_as(
            "SELECT attempts.gateway_lifecycle_status, attempts.refunded_amount_cents, targets.status FROM billing_payment_attempts attempts INNER JOIN host_charge_targets targets ON targets.id = attempts.host_charge_target_id WHERE attempts.id = $1",
        )
        .bind(raced_attempt_id)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(
            raced_state,
            (Some("refunded".to_owned()), Some(750), "reversed".to_owned())
        );

        // 2. Candidate-switch race: unlocked Read locks Target A via order-id
        // fallback (transaction_id IS NULL), then Attempt B on Target B commits
        // `approved` with the exact gateway_transaction_id before LockForUpdate.
        let order_target_a = Uuid::now_v7();
        let order_attempt_a = Uuid::now_v7();
        let shared_order_id = format!("order-switch-{}", order_attempt_a.simple());
        sqlx::query(
            "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'paid')",
        )
        .bind(order_target_a)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id,
                submitted_at, resolved_at
            ) VALUES (
                'live',
                $1, $2, $3, $4, 'host_charge', 'approved', $5, $6,
                500, 'USD', $7, $8, $9,
                clock_timestamp(), clock_timestamp()
            )
            "#,
        )
        .bind(order_attempt_a)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .bind(order_target_a)
        .bind(format!("idem-{order_attempt_a}"))
        .bind(format!("fp-{order_attempt_a}"))
        .bind(fixture.gateway_account_id)
        .bind(fixture.gateway_configuration_id)
        .bind(&shared_order_id)
        .execute(&database.pool)
        .await?;

        let switch_target_b = Uuid::now_v7();
        let switch_attempt_b = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'pending')",
        )
        .bind(switch_target_b)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, submitted_at
            ) VALUES (
                'live',
                $1, $2, $3, $4, 'host_charge', 'pending', $5, $6,
                500, 'USD', $7, $8, $9, clock_timestamp()
            )
            "#,
        )
        .bind(switch_attempt_b)
        .bind(fixture.billing_scope_id)
        .bind(subscriber_id)
        .bind(switch_target_b)
        .bind(format!("idem-{switch_attempt_b}"))
        .bind(format!("fp-{switch_attempt_b}"))
        .bind(fixture.gateway_account_id)
        .bind(fixture.gateway_configuration_id)
        .bind(format!("order-{}", switch_attempt_b.simple()))
        .execute(&database.pool)
        .await?;

        let switch_hook = ApproveHostChargeAfterFirstRead {
            pool: database.pool.clone(),
            attempt_id: switch_attempt_b,
            target_id: switch_target_b,
            transaction_id: "txn-race-switch",
            calls: AtomicU64::new(0),
        };
        let switch_evidence = GatewayLifecycleEvidence::new(
            Some(GatewayTransactionId::new("txn-race-switch")?),
            Some(GatewayOrderId::from_correlation(&shared_order_id)?),
            GatewayLifecycleState::Voided,
            Some(GatewayDiagnostic::new("canceled")),
            Some(GatewayDiagnostic::new("void")),
            Some(now),
        )?;
        let switch_app = apply_or_stage_evidence_inner(
            &database.pool,
            &host_targets,
            &account,
            StoredEvidence::from(&switch_evidence),
            None,
            Some(&switch_hook),
        )
        .await?;
        assert_eq!(switch_app.outcome, GatewayLifecycleApplyOutcome::Applied);
        assert_eq!(switch_hook.calls.load(Ordering::SeqCst), 2);
        let target_a_status: String =
            sqlx::query_scalar("SELECT status FROM host_charge_targets WHERE id = $1")
                .bind(order_target_a)
                .fetch_one(&database.pool)
                .await?;
        let target_b_status: String =
            sqlx::query_scalar("SELECT status FROM host_charge_targets WHERE id = $1")
                .bind(switch_target_b)
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(target_a_status, "paid");
        assert_eq!(target_b_status, "reversed");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}
