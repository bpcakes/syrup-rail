use std::{
    error::Error,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::*;
use crate::host_charges::{
    HostChargeReservationDecision, HostChargeSubmissionAdmission, HostChargeSubmissionDecision,
    HostChargeTargetReservation, UnconfiguredHostChargeTargetStore,
};
use crate::test_support::{TestDatabase, create_gateway_account};
use crate::transactions::{BillingTransaction, BillingTransactionSubjectState};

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

#[derive(Default)]
struct ExactManualFailureHost {
    locks: AtomicU64,
    transitions: AtomicU64,
}

#[async_trait]
impl HostChargeTargetStore for ExactManualFailureHost {
    async fn lock_target(
        &self,
        connection: &mut PgConnection,
        target: HostChargeTargetLock,
    ) -> Result<(), HostChargeTargetError> {
        self.locks.fetch_add(1, Ordering::SeqCst);
        let locked_attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM pg_locks WHERE pid = pg_backend_pid() AND mode <> 'AccessShareLock' AND relation = 'billing_payment_attempts'::regclass",
        )
        .fetch_one(&mut *connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        assert_eq!(
            locked_attempts, 0,
            "host target lock must precede billing_payment_attempts locks"
        );
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM manual_failure_host_targets WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 FOR UPDATE",
        )
        .bind(target.target_id().as_uuid())
        .bind(target.billing_scope_id().as_uuid())
        .bind(target.subscriber_id().as_uuid())
        .fetch_optional(connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        Ok(())
    }

    async fn preflight_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &HostChargeTargetReservation,
    ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
        unreachable!("operator review never preflights reservation")
    }

    async fn reserve_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &HostChargeTargetReservation,
    ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
        unreachable!("operator review never reserves target")
    }

    async fn ensure_submission_admitted(
        &self,
        _connection: &mut PgConnection,
        _admission: &HostChargeSubmissionAdmission,
    ) -> Result<HostChargeSubmissionDecision, HostChargeTargetError> {
        unreachable!("operator review never admits submission")
    }

    async fn apply_transition(
        &self,
        connection: &mut PgConnection,
        transition: HostChargeTargetTransition,
    ) -> Result<HostChargeTargetTransitionOutcome, HostChargeTargetError> {
        self.transitions.fetch_add(1, Ordering::SeqCst);
        let current = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT attempt_id, status FROM manual_failure_host_targets WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 FOR UPDATE",
        )
        .bind(transition.target_id().as_uuid())
        .bind(transition.billing_scope_id().as_uuid())
        .bind(transition.subscriber_id().as_uuid())
        .fetch_optional(&mut *connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        let Some((attempt_id, status)) = current else {
            return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::Missing,
            });
        };
        if attempt_id != transition.attempt_id().into_uuid() {
            return Ok(HostChargeTargetTransitionOutcome::StaleTarget);
        }
        let next_status = match transition.kind() {
            HostChargeTargetTransitionKind::ReleasedBeforeSubmission => {
                "released_before_submission"
            }
            HostChargeTargetTransitionKind::PaymentFailed => "payment_failed",
            _ => {
                return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                    reason: HostChargeTargetNoChange::InapplicableState,
                });
            }
        };
        if status == next_status {
            return Ok(HostChargeTargetTransitionOutcome::ExactReplay);
        }
        if status != "pending" {
            return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::InapplicableState,
            });
        }
        sqlx::query("UPDATE manual_failure_host_targets SET status = $2 WHERE id = $1")
            .bind(transition.target_id().as_uuid())
            .bind(next_status)
            .execute(connection)
            .await
            .map_err(HostChargeTargetError::new)?;
        Ok(HostChargeTargetTransitionOutcome::Applied)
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

mod external_reversal;
mod manual_failure;

mod renewal_retry;
