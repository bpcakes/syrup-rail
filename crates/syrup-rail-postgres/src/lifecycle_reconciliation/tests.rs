use std::{
    error::Error,
    sync::atomic::{AtomicU64, Ordering},
};

use super::*;
use crate::test_support::{TestDatabase, create_gateway_account};
use async_trait::async_trait;
use sqlx::PgConnection;
use syrup_rail::{
    GatewayAccountId, GatewayDiagnostic, GatewayProviderKey, GatewayReferenceValueError,
    HostChargeTargetLock, HostChargeTargetNoChange, HostChargeTargetTransitionOutcome,
};

#[derive(Default)]
struct ExactHostTargets {
    locks: AtomicU64,
    calls: AtomicU64,
}

#[async_trait]
impl HostChargeTargetStore for ExactHostTargets {
    async fn lock_target(
        &self,
        connection: &mut PgConnection,
        target: HostChargeTargetLock,
    ) -> Result<(), crate::HostChargeTargetError> {
        let held_attempt_locks: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM pg_locks
            WHERE pid = pg_backend_pid()
                AND granted
                AND mode <> 'AccessShareLock'
                AND relation = 'billing_payment_attempts'::regclass
            "#,
        )
        .fetch_one(&mut *connection)
        .await
        .map_err(crate::HostChargeTargetError::new)?;
        assert_eq!(
            held_attempt_locks, 0,
            "lock_target must run before holding row locks on billing_payment_attempts"
        );
        self.locks.fetch_add(1, Ordering::SeqCst);
        sqlx::query_scalar::<_, Uuid>(
            r#"
            SELECT id FROM host_charge_targets
            WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
            FOR UPDATE
            "#,
        )
        .bind(target.target_id().as_uuid())
        .bind(target.billing_scope_id().as_uuid())
        .bind(target.subscriber_id().as_uuid())
        .fetch_optional(connection)
        .await
        .map_err(crate::HostChargeTargetError::new)?;
        Ok(())
    }

    async fn preflight_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &crate::HostChargeTargetReservation,
    ) -> Result<crate::HostChargeReservationDecision, crate::HostChargeTargetError> {
        Ok(crate::HostChargeReservationDecision::Rejected {
            reason: syrup_rail::HostChargeTargetRejection::TargetUnavailable,
        })
    }

    async fn reserve_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &crate::HostChargeTargetReservation,
    ) -> Result<crate::HostChargeReservationDecision, crate::HostChargeTargetError> {
        Ok(crate::HostChargeReservationDecision::Rejected {
            reason: syrup_rail::HostChargeTargetRejection::TargetUnavailable,
        })
    }

    async fn ensure_submission_admitted(
        &self,
        _connection: &mut PgConnection,
        _admission: &crate::HostChargeSubmissionAdmission,
    ) -> Result<crate::HostChargeSubmissionDecision, crate::HostChargeTargetError> {
        Ok(crate::HostChargeSubmissionDecision::Rejected {
            reason: syrup_rail::HostChargeTargetRejection::TargetUnavailable,
        })
    }

    async fn apply_transition(
        &self,
        connection: &mut PgConnection,
        transition: HostChargeTargetTransition,
    ) -> Result<HostChargeTargetTransitionOutcome, crate::HostChargeTargetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let kind = match transition.kind() {
            HostChargeTargetTransitionKind::Reversed { kind } => match kind {
                syrup_rail::PaymentReversalKind::Refunded => "refunded",
                syrup_rail::PaymentReversalKind::Voided => "voided",
                syrup_rail::PaymentReversalKind::Chargeback => "chargeback",
            },
            _ => {
                return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                    reason: HostChargeTargetNoChange::InapplicableState,
                });
            }
        };
        let result = sqlx::query(
            r#"
            UPDATE host_charge_targets
            SET status = 'reversed',
                reversal_kind = $4,
                reversed_at = $5
            WHERE id = $1
                AND billing_scope_id = $2
                AND subscriber_id = $3
                AND status = 'paid'
            "#,
        )
        .bind(transition.target_id().as_uuid())
        .bind(transition.billing_scope_id().as_uuid())
        .bind(transition.subscriber_id().as_uuid())
        .bind(kind)
        .bind(transition.effective_at())
        .execute(connection)
        .await
        .map_err(crate::HostChargeTargetError::new)?;
        Ok(if result.rows_affected() == 1 {
            HostChargeTargetTransitionOutcome::Applied
        } else {
            HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::InapplicableState,
            }
        })
    }
}

fn lifecycle_account(
    fixture: crate::test_support::GatewayAccountFixture,
    provider: &str,
) -> GatewayLifecycleAccount {
    GatewayLifecycleAccount::new(
        BillingScopeId::new(fixture.billing_scope_id),
        GatewayAccountId::new(fixture.gateway_account_id),
        GatewayProviderKey::new(provider).unwrap(),
    )
}

fn evidence(
    transaction_id: &str,
    state: GatewayLifecycleState,
    effective_at: DateTime<Utc>,
) -> Result<GatewayTransactionReport, GatewayReferenceValueError> {
    Ok(GatewayTransactionReport::Evidence(
        GatewayLifecycleEvidence::new(
            Some(GatewayTransactionId::new(transaction_id)?),
            None,
            state,
            Some(GatewayDiagnostic::new("condition")),
            Some(GatewayDiagnostic::new("diagnostic action")),
            Some(effective_at),
        )
        .unwrap(),
    ))
}

async fn insert_host_attempt(
    pool: &PgPool,
    fixture: crate::test_support::GatewayAccountFixture,
    subscriber_id: Uuid,
    target_id: Uuid,
    transaction_id: &str,
    amount_cents: i32,
    resolved_at: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let attempt_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO billing_payment_attempts (
            required_gateway_account_mode,
            id,
            billing_scope_id,
            subscriber_id,
            host_charge_target_id,
            attempt_kind,
            status,
            idempotency_key,
            request_fingerprint,
            amount_cents,
            gateway_account_id,
            gateway_configuration_id,
            gateway_order_id,
            gateway_transaction_id,
            submitted_at,
            resolved_at
        ) VALUES (
            'live',
            $1, $2, $3, $4, 'host_charge', 'approved', $5, $6, $7,
            $8, $9, $10, $11, $12, $12
        )
        "#,
    )
    .bind(attempt_id)
    .bind(fixture.billing_scope_id)
    .bind(subscriber_id)
    .bind(target_id)
    .bind(format!("idempotency-{attempt_id}"))
    .bind(format!("fingerprint-{attempt_id}"))
    .bind(amount_cents)
    .bind(fixture.gateway_account_id)
    .bind(fixture.gateway_configuration_id)
    .bind(format!("order-{attempt_id}"))
    .bind(transaction_id)
    .bind(resolved_at)
    .execute(pool)
    .await?;
    Ok(attempt_id)
}

#[tokio::test]
async fn report_lifecycle_is_crash_safe_monotonic_and_exact_targeted() -> Result<(), Box<dyn Error>>
{
    let database = TestDatabase::start("rail_lifecycle").await?;
    let fixture = create_gateway_account(&database.pool, "nmi").await?;
    let account = lifecycle_account(fixture, "nmi");
    let host_targets = ExactHostTargets::default();
    sqlx::query(
        r#"
        CREATE TABLE host_charge_targets (
            id uuid PRIMARY KEY,
            billing_scope_id uuid NOT NULL,
            subscriber_id uuid NOT NULL,
            status text NOT NULL,
            reversal_kind text,
            paid_at timestamptz,
            reversed_at timestamptz
        )
        "#,
    )
    .execute(&database.pool)
    .await?;

    let staged_at = Utc::now() - chrono::Duration::minutes(3);
    let staged = reconcile_gateway_transaction_reports(
        &database.pool,
        &host_targets,
        &account,
        vec![evidence(
            "txn-late",
            GatewayLifecycleState::Settled {
                cumulative_refunded_cents: Some(CumulativeRefundCents::new(125)?),
            },
            staged_at,
        )?],
    )
    .await?;
    assert_eq!(staged.staged(), 1);
    let pending_state: (String, Option<i32>, String) = sqlx::query_as(
        r#"
        SELECT gateway_lifecycle_status, refunded_amount_cents,
            gateway_lifecycle_action
        FROM billing_gateway_lifecycle_pending_updates
        WHERE gateway_account_id = $1
        "#,
    )
    .bind(fixture.gateway_account_id)
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(
        pending_state,
        (
            "settled".to_owned(),
            Some(125),
            "diagnostic action".to_owned()
        )
    );

    let late_subscriber = Uuid::now_v7();
    let late_target = Uuid::now_v7();
    insert_host_attempt(
        &database.pool,
        fixture,
        late_subscriber,
        late_target,
        "txn-late",
        1_000,
        staged_at - chrono::Duration::minutes(1),
    )
    .await?;
    let applied =
        apply_staged_gateway_lifecycle_evidence(&database.pool, &host_targets, &account).await?;
    assert_eq!(applied.applied(), 1);
    let stored: (String, i32, String) = sqlx::query_as(
        r#"
        SELECT gateway_lifecycle_status, refunded_amount_cents,
            gateway_lifecycle_action
        FROM billing_payment_attempts
        WHERE gateway_transaction_id = 'txn-late'
        "#,
    )
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(
        stored,
        ("settled".to_owned(), 125, "diagnostic action".to_owned())
    );
    assert_eq!(host_targets.calls.load(Ordering::SeqCst), 0);

    let subscriber_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'paid')",
    )
    .bind(target_id)
    .bind(fixture.billing_scope_id)
    .bind(subscriber_id)
    .execute(&database.pool)
    .await?;
    insert_host_attempt(
        &database.pool,
        fixture,
        subscriber_id,
        target_id,
        "txn-refund",
        2_500,
        staged_at,
    )
    .await?;
    let refunded_at = Utc::now();
    let report = evidence(
        "txn-refund",
        GatewayLifecycleState::Refunded {
            cumulative_refunded_cents: CumulativeRefundCents::new(2_500)?,
        },
        refunded_at,
    )?;
    let first = reconcile_gateway_transaction_reports(
        &database.pool,
        &host_targets,
        &account,
        vec![report.clone()],
    )
    .await?;
    let replay = reconcile_gateway_transaction_reports(
        &database.pool,
        &host_targets,
        &account,
        vec![report],
    )
    .await?;
    assert_eq!(first.applied(), 1);
    assert_eq!(replay.applied(), 0);
    assert_eq!(host_targets.calls.load(Ordering::SeqCst), 1);
    assert!(host_targets.locks.load(Ordering::SeqCst) >= 1);
    let target: (String, String, DateTime<Utc>) = sqlx::query_as(
        "SELECT status, reversal_kind, reversed_at FROM host_charge_targets WHERE id = $1",
    )
    .bind(target_id)
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(target.0, "reversed");
    assert_eq!(target.1, "refunded");
    assert_eq!(target.2, postgres_timestamp_precision(refunded_at));

    let refused_subscriber_id = Uuid::now_v7();
    let refused_target_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'pending')",
    )
    .bind(refused_target_id)
    .bind(fixture.billing_scope_id)
    .bind(refused_subscriber_id)
    .execute(&database.pool)
    .await?;
    insert_host_attempt(
        &database.pool,
        fixture,
        refused_subscriber_id,
        refused_target_id,
        "txn-refund-refused",
        800,
        staged_at,
    )
    .await?;
    let refused_attempt_before: (Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT gateway_lifecycle_status, refunded_amount_cents FROM billing_payment_attempts WHERE gateway_transaction_id = 'txn-refund-refused'",
    )
    .fetch_one(&database.pool)
    .await?;
    let following_subscriber_id = Uuid::now_v7();
    let following_target_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO host_charge_targets (id, billing_scope_id, subscriber_id, status) VALUES ($1, $2, $3, 'paid')",
    )
    .bind(following_target_id)
    .bind(fixture.billing_scope_id)
    .bind(following_subscriber_id)
    .execute(&database.pool)
    .await?;
    insert_host_attempt(
        &database.pool,
        fixture,
        following_subscriber_id,
        following_target_id,
        "txn-refund-following",
        900,
        staged_at,
    )
    .await?;
    let refused_evidence = evidence(
        "txn-refund-refused",
        GatewayLifecycleState::Refunded {
            cumulative_refunded_cents: CumulativeRefundCents::new(800)?,
        },
        Utc::now(),
    )?;
    let summary = reconcile_gateway_transaction_reports(
        &database.pool,
        &host_targets,
        &account,
        vec![
            refused_evidence.clone(),
            evidence(
                "txn-refund-following",
                GatewayLifecycleState::Refunded {
                    cumulative_refunded_cents: CumulativeRefundCents::new(900)?,
                },
                Utc::now(),
            )?,
        ],
    )
    .await?;
    assert_eq!(summary.skipped(), 1);
    assert_eq!(summary.staged(), 1);
    assert_eq!(summary.applied(), 1);
    let redelivery = reconcile_gateway_transaction_reports(
        &database.pool,
        &host_targets,
        &account,
        vec![refused_evidence],
    )
    .await?;
    assert_eq!(redelivery.skipped(), 1);
    assert_eq!(redelivery.staged(), 0);
    assert_eq!(redelivery.applied(), 0);
    let refused_attempt_state: (Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT gateway_lifecycle_status, refunded_amount_cents FROM billing_payment_attempts WHERE gateway_transaction_id = 'txn-refund-refused'",
    )
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(refused_attempt_state, refused_attempt_before);
    let refused_pending_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM billing_gateway_lifecycle_pending_updates WHERE gateway_account_id = $1 AND gateway_transaction_id = 'txn-refund-refused'",
    )
    .bind(fixture.gateway_account_id)
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(refused_pending_count, 1);
    let staged_retry =
        apply_staged_gateway_lifecycle_evidence(&database.pool, &host_targets, &account).await?;
    assert_eq!(staged_retry.skipped(), 1);
    assert_eq!(staged_retry.staged(), 0);
    let following_target_state: String =
        sqlx::query_scalar("SELECT status FROM host_charge_targets WHERE id = $1")
            .bind(following_target_id)
            .fetch_one(&database.pool)
            .await?;
    assert_eq!(following_target_state, "reversed");

    let cursor_key = GatewayLifecycleCursorKey::new("approved_lifecycle")?;
    let initial =
        gateway_lifecycle_reconciliation_start(&database.pool, &account, &cursor_key).await?;
    assert!(initial.is_some());
    let later = Utc::now() + chrono::Duration::minutes(5);
    save_gateway_lifecycle_reconciliation_cursor(&database.pool, &account, &cursor_key, later)
        .await?;
    save_gateway_lifecycle_reconciliation_cursor(&database.pool, &account, &cursor_key, staged_at)
        .await?;
    assert_eq!(
        gateway_lifecycle_reconciliation_start(&database.pool, &account, &cursor_key).await?,
        Some(postgres_timestamp_precision(later))
    );

    let wrong_provider = lifecycle_account(fixture, "other");
    assert!(matches!(
        gateway_lifecycle_reconciliation_start(&database.pool, &wrong_provider, &cursor_key).await,
        Err(GatewayLifecycleReconciliationError::AccountNotFound)
    ));

    database.cleanup().await?;
    Ok(())
}

mod race;
