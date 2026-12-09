use std::{
    error::Error,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use super::*;
use crate::test_support::{TestDatabase, create_gateway_account};
use crate::transactions::{BillingTransaction, BillingTransactionSubjectState};
use tokio::sync::Mutex;

#[derive(Debug)]
struct InjectedTestError;

impl fmt::Display for InjectedTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("injected test error")
    }
}

impl Error for InjectedTestError {}

#[derive(Clone)]
struct TestCoordinator {
    pool: PgPool,
    events: Arc<Mutex<Vec<BillingEvent>>>,
    fail_event: bool,
}

#[async_trait]
impl BillingTransactionCoordinator for TestCoordinator {
    async fn begin(
        &self,
        _subject: BillingEventSubject,
        _lock_timeout: Duration,
    ) -> Result<Box<dyn BillingTransaction>, BillingTransactionError> {
        Ok(Box::new(TestTransaction {
            transaction: Some(
                self.pool
                    .begin()
                    .await
                    .map_err(BillingTransactionError::new)?,
            ),
            events: Arc::clone(&self.events),
            fail_event: self.fail_event,
        }))
    }
}

struct TestTransaction {
    transaction: Option<Transaction<'static, Postgres>>,
    events: Arc<Mutex<Vec<BillingEvent>>>,
    fail_event: bool,
}

#[async_trait]
impl BillingTransaction for TestTransaction {
    fn connection(&mut self) -> &mut PgConnection {
        &mut *self.transaction.as_mut().expect("active test transaction")
    }

    fn subject_state(&self) -> BillingTransactionSubjectState {
        BillingTransactionSubjectState::LiveRecipient
    }

    async fn append_event(&mut self, event: &BillingEvent) -> Result<(), BillingEventWriteError> {
        if self.fail_event {
            return Err(BillingEventWriteError::new(InjectedTestError));
        }
        self.events.lock().await.push(event.clone());
        Ok(())
    }

    async fn commit(mut self: Box<Self>) -> Result<(), BillingTransactionError> {
        self.transaction
            .take()
            .expect("active test transaction")
            .commit()
            .await
            .map_err(BillingTransactionError::new)
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), BillingTransactionError> {
        self.transaction
            .take()
            .expect("active test transaction")
            .rollback()
            .await
            .map_err(BillingTransactionError::new)
    }
}

struct ExactManualFailureHost;

#[async_trait]
impl ManualAttemptFailureHostStore for ExactManualFailureHost {
    async fn lock_payment_failure_target(
        &self,
        connection: &mut PgConnection,
        charge: ManualFailureHostCharge,
    ) -> Result<(), ManualAttemptFailureHostStoreError> {
        sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM manual_failure_host_targets WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 FOR UPDATE",
            )
            .bind(charge.target_id().as_uuid())
            .bind(charge.billing_scope_id().as_uuid())
            .bind(charge.subscriber_id().as_uuid())
            .fetch_optional(connection)
            .await
            .map_err(ManualAttemptFailureHostStoreError::new)?;
        Ok(())
    }

    async fn mark_payment_failed(
        &self,
        connection: &mut PgConnection,
        charge: ManualFailureHostCharge,
    ) -> Result<ManualAttemptFailureHostTransitionOutcome, ManualAttemptFailureHostStoreError> {
        let result = sqlx::query(
                "UPDATE manual_failure_host_targets SET status = 'payment_failed' WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 AND status = 'pending'",
            )
            .bind(charge.target_id().as_uuid())
            .bind(charge.billing_scope_id().as_uuid())
            .bind(charge.subscriber_id().as_uuid())
            .execute(connection)
            .await
            .map_err(ManualAttemptFailureHostStoreError::new)?;
        Ok(if result.rows_affected() == 1 {
            ManualAttemptFailureHostTransitionOutcome::Changed
        } else {
            ManualAttemptFailureHostTransitionOutcome::Unchanged
        })
    }
}

async fn insert_review_renewal(
    database: &TestDatabase,
    account: &crate::test_support::GatewayAccountFixture,
    subscriber_id: Uuid,
    suffix: &str,
) -> Result<(Uuid, Uuid), Box<dyn Error>> {
    let payment_method_id = Uuid::now_v7();
    let subscription_id = Uuid::now_v7();
    let attempt_id = Uuid::now_v7();
    let initial_transaction_id = format!("txn-initial-{suffix}");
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
    .bind(format!("method-{suffix}"))
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            WITH clock AS MATERIALIZED (SELECT clock_timestamp() AS observed_at)
            INSERT INTO billing_subscriptions (
            required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, plan_key, status,
                gateway_account_id, payment_method_id, amount_cents, currency,
                current_period_start_at, current_period_end_at, next_renewal_at,
                initial_transaction_id, phase, recurring_period_kind,
                recurring_period_count, dunning_retry_delays_seconds,
                dunning_exhaustion, past_due_access, next_payment_attempt_at
            ) SELECT
                'live', $1, $2, $3, 'test_plan', 'active', $4, $5, 500, 'USD',
                observed_at - interval '1 month', observed_at, observed_at,
                $6, 'recurring', 'calendar_months', 1, ARRAY[]::bigint[],
                'remain_past_due', 'suspend_immediately', observed_at
            FROM clock
            "#,
    )
    .bind(subscription_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(account.gateway_account_id)
    .bind(payment_method_id)
    .bind(&initial_transaction_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            WITH clock AS MATERIALIZED (SELECT clock_timestamp() AS observed_at)
            INSERT INTO billing_payment_attempts (
                id, billing_scope_id, subscriber_id, plan_key,
                subscription_id, payment_method_id, attempt_kind, status,
                idempotency_key, request_fingerprint, amount_cents, currency,
                billing_period_start_at, billing_period_end_at,
                gateway_account_id, gateway_configuration_id, gateway_order_id,
                submitted_at, review_required_at,
                subscription_expected_payment_method_id,
                subscription_expected_initial_transaction_id,
                subscription_expected_status,
                required_gateway_account_mode
            ) SELECT
                $1, $2, $3, 'test_plan', $4, $5, 'subscription_renewal',
                'review_required', $6, $7, 500, 'USD', subscriptions.next_renewal_at,
                subscriptions.next_renewal_at + interval '1 month', $8, $9, $10,
                observed_at, observed_at, $5, $11, 'active', 'live'
            FROM clock
            CROSS JOIN billing_subscriptions AS subscriptions
            WHERE subscriptions.id = $4
            "#,
    )
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(subscription_id)
    .bind(payment_method_id)
    .bind(format!("idem-{suffix}"))
    .bind(format!("fingerprint-{suffix}"))
    .bind(account.gateway_account_id)
    .bind(account.gateway_configuration_id)
    .bind(format!("order-{suffix}"))
    .bind(initial_transaction_id)
    .execute(&database.pool)
    .await?;
    Ok((subscription_id, attempt_id))
}

#[tokio::test]
async fn unverifiable_historical_attestation_does_not_stall_account_charge_classification()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_op_stall").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let actor = ActorId::new(Uuid::now_v7());
        let bad_attempt = Uuid::now_v7();
        let bad_charge = Uuid::now_v7();
        let bad_order = format!("host-bad-{}", bad_attempt.simple());
        let queued_attempt = Uuid::now_v7();
        let queued_charge = Uuid::now_v7();
        let queued_order = format!("host-queued-{}", queued_attempt.simple());
        let t0 = DateTime::parse_from_rfc3339("2026-04-01T10:00:00Z")?.with_timezone(&Utc);
        let t1 = t0 + chrono::Duration::minutes(5);

        for (attempt_id, order_id, status, code, txn_id, ts) in [
            (
                bad_attempt,
                bad_order.as_str(),
                "failed",
                Some("processor_charge_externally_refunded"),
                Some("txn-stall-bad"),
                t0,
            ),
            (
                queued_attempt,
                queued_order.as_str(),
                "declined",
                None,
                None,
                t1,
            ),
        ] {
            sqlx::query(
                "INSERT INTO billing_payment_attempts (
                    required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                    host_charge_target_id, attempt_kind, status, idempotency_key,
                    request_fingerprint, amount_cents, currency, gateway_account_id,
                    gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                    submitted_at, resolved_at, resolution_code
                ) VALUES (
                    'live', $1, $2, $3, $4, 'host_charge', $5, $6, $7, 500, 'USD',
                    $8, $9, $10, $11, $12, $12, $13
                )",
            )
            .bind(attempt_id)
            .bind(account.billing_scope_id)
            .bind(subscriber_id)
            .bind(Uuid::now_v7())
            .bind(status)
            .bind(format!("idem-{attempt_id}"))
            .bind(format!("fp-{attempt_id}"))
            .bind(account.gateway_account_id)
            .bind(account.gateway_configuration_id)
            .bind(order_id)
            .bind(txn_id)
            .bind(ts)
            .bind(code)
            .execute(&database.pool)
            .await?;
        }

        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, gateway_response_text, charge_role,
                progression_state, state_code, reconciliation_required_at, observed_at,
                attempt_kind, host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-stall-bad', 'Sale  approved', 'primary',
                'reconciliation_required', 'approved_charge_waiting_for_application',
                $6, $6, 'host_charge', $7, 500, 'USD'
            ), (
                $8, $9, $3, $4, $10, 'txn-stall-queued', 'Approved', 'primary',
                'pending', NULL, NULL, $11, 'host_charge', $12, 500, 'USD'
            )",
        )
        .bind(bad_charge)
        .bind(bad_attempt)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&bad_order)
        .bind(t0)
        .bind(Uuid::now_v7())
        .bind(queued_charge)
        .bind(queued_attempt)
        .bind(&queued_order)
        .bind(t1)
        .bind(Uuid::now_v7())
        .execute(&database.pool)
        .await?;

        sqlx::query(
            "INSERT INTO billing_external_reversal_attestations (
                processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
                prior_resolution_code, final_resolution_code, gateway_account_id,
                gateway_configuration_id, gateway_order_id, amount_cents, currency,
                gateway_transaction_id, gateway_response_text, attested_at
            ) VALUES (
                $1, $2, $3, 'refund', 'historical whitespace mismatch',
                'processor_charge_external_reversal_required',
                'processor_charge_externally_refunded', $4, $5, $6, 500, 'USD',
                'txn-stall-bad', 'Sale approved', $7
            )",
        )
        .bind(bad_charge)
        .bind(bad_attempt)
        .bind(actor.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&bad_order)
        .bind(t0)
        .execute(&database.pool)
        .await?;

        sqlx::raw_sql(include_str!(
            "../../schema/v7/repair_terminal_charge_queue.sql"
        ))
        .execute(&database.pool)
        .await?;

        let first = crate::classify_pending_processor_charges(
            &database.pool,
            GatewayAccountId::new(account.gateway_account_id),
            1,
        )
        .await?;
        assert_eq!(first.transitioned(), 1);
        assert_eq!(first.remaining_pending(), 1);

        let second = crate::classify_pending_processor_charges(
            &database.pool,
            GatewayAccountId::new(account.gateway_account_id),
            1,
        )
        .await?;
        assert_eq!(second.transitioned(), 1);
        assert_eq!(second.remaining_pending(), 0);

        let states: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, progression_state FROM billing_processor_charges
             WHERE gateway_account_id = $1 ORDER BY observed_at, id",
        )
        .bind(account.gateway_account_id)
        .fetch_all(&database.pool)
        .await?;
        assert_eq!(
            states,
            vec![
                (bad_charge, "external_reversal_required".to_owned()),
                (queued_charge, "external_reversal_required".to_owned()),
            ]
        );

        let review_ids: Vec<Uuid> =
            processor_charge_review_page(&database.pool, OperatorReviewPageLimit::new(10)?, None)
                .await?
                .into_items()
                .into_iter()
                .map(|entry| entry.charge().id().into_uuid())
                .collect();
        assert_eq!(review_ids, vec![bad_charge, queued_charge]);

        sqlx::query(
            "UPDATE billing_processor_charges
             SET progression_state = 'pending', state_code = NULL,
                 external_reversal_required_at = NULL
             WHERE id = $1",
        )
        .bind(bad_charge)
        .execute(&database.pool)
        .await?;
        let mut promotion = database.pool.begin().await?;
        crate::processor_charges::promote_reversal_charges(&mut promotion, &[bad_attempt]).await?;
        promotion.commit().await?;
        let promoted_state: String = sqlx::query_scalar(
            "SELECT progression_state FROM billing_processor_charges WHERE id = $1",
        )
        .bind(bad_charge)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(promoted_state, "external_reversal_required");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

mod external_reversal;
mod manual_failure;
mod renewal_retry;
mod reversal_fences;
mod reversal_identity;
