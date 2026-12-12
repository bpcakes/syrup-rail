use std::error::Error;

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sqlx::PgConnection;
use syrup_rail::{
    BillingScopeId, GatewayAccountId, HostChargeTargetNoChange, HostChargeTargetTransition,
    HostChargeTargetTransitionKind, HostChargeTargetTransitionOutcome, SubscriberId,
};
use uuid::Uuid;

use super::fail_stale_unsubmitted_host_charges;
use crate::{
    HostChargeLedgerAdmission, HostChargeLedgerAdmissionMode, HostChargeLedgerAdmissionQuery,
    HostChargeReservationDecision, HostChargeSubmissionAdmission, HostChargeSubmissionDecision,
    HostChargeTargetError, HostChargeTargetReservation, HostChargeTargetStore,
    host_charge_ledger_admission,
    test_support::{GatewayAccountFixture, TestDatabase, create_gateway_account},
};

mod progress;

struct ReconciliationTargets;

#[async_trait]
impl HostChargeTargetStore for ReconciliationTargets {
    async fn preflight_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &HostChargeTargetReservation,
    ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
        unreachable!("host-charge cleanup never performs reservation preflight")
    }

    async fn reserve_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &HostChargeTargetReservation,
    ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
        unreachable!("host-charge cleanup never reserves a target")
    }

    async fn ensure_submission_admitted(
        &self,
        _connection: &mut PgConnection,
        _admission: &HostChargeSubmissionAdmission,
    ) -> Result<HostChargeSubmissionDecision, HostChargeTargetError> {
        unreachable!("host-charge cleanup never admits submission")
    }

    async fn apply_transition(
        &self,
        connection: &mut PgConnection,
        transition: HostChargeTargetTransition,
    ) -> Result<HostChargeTargetTransitionOutcome, HostChargeTargetError> {
        let current = sqlx::query_as::<_, (Uuid, String)>(
            r#"
            SELECT attempt_id, status
            FROM host_reconciliation_targets
            WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
            FOR UPDATE
            "#,
        )
        .bind(transition.target_id().as_uuid())
        .bind(transition.billing_scope_id().as_uuid())
        .bind(transition.subscriber_id().as_uuid())
        .fetch_optional(&mut *connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        let Some((attempt_id, status)) = current else {
            return Ok(HostChargeTargetTransitionOutcome::StaleTarget);
        };
        if attempt_id != transition.attempt_id().into_uuid()
            || transition.kind() != HostChargeTargetTransitionKind::ReleasedBeforeSubmission
        {
            return Ok(HostChargeTargetTransitionOutcome::StaleTarget);
        }
        match status.as_str() {
            "reserved" => {
                sqlx::query(
                    "UPDATE host_reconciliation_targets SET status = 'released' WHERE id = $1",
                )
                .bind(transition.target_id().as_uuid())
                .execute(&mut *connection)
                .await
                .map_err(HostChargeTargetError::new)?;
                Ok(HostChargeTargetTransitionOutcome::Applied)
            }
            "released" => Ok(HostChargeTargetTransitionOutcome::ExactReplay),
            _ => Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::InapplicableState,
            }),
        }
    }
}

#[tokio::test]
async fn stale_host_charge_cleanup_releases_target_without_gateway_io() -> Result<(), Box<dyn Error>>
{
    let database = TestDatabase::start("host_stale").await?;
    let result = async {
        install_reconciliation_targets(&database.pool).await?;
        let account = create_gateway_account(&database.pool, "host_reconciliation").await?;
        let sibling = create_gateway_account(&database.pool, "host_reconciliation").await?;
        let stale =
            insert_host_charge(&database.pool, account, Utc::now() - Duration::minutes(31)).await?;
        let fresh = insert_host_charge(&database.pool, account, Utc::now()).await?;
        let sibling_stale =
            insert_host_charge(&database.pool, sibling, Utc::now() - Duration::minutes(31)).await?;

        let summary = fail_stale_unsubmitted_host_charges(
            &database.pool,
            &ReconciliationTargets,
            GatewayAccountId::new(account.gateway_account_id),
        )
        .await?;
        assert_eq!(summary.failed(), 1);
        assert_eq!(summary.skipped(), 0);
        assert_eq!(attempt_status(&database.pool, stale.0).await?, "failed");
        assert_eq!(target_status(&database.pool, stale.1).await?, "released");
        assert_eq!(attempt_status(&database.pool, fresh.0).await?, "pending");
        assert_eq!(target_status(&database.pool, fresh.1).await?, "reserved");
        assert_eq!(
            attempt_status(&database.pool, sibling_stale.0).await?,
            "pending"
        );
        assert_eq!(
            target_status(&database.pool, sibling_stale.1).await?,
            "reserved"
        );

        let mut connection = database.pool.acquire().await?;
        assert_eq!(
            host_charge_ledger_admission(
                &mut connection,
                &HostChargeLedgerAdmissionQuery::new(
                    BillingScopeId::new(account.billing_scope_id),
                    SubscriberId::new(stale.2),
                    syrup_rail::HostChargeTargetId::new(stale.1),
                    HostChargeLedgerAdmissionMode::Release,
                ),
            )
            .await?,
            HostChargeLedgerAdmission::Safe
        );
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn unreleasable_oldest_targets_do_not_starve_later_cleanup() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("host_stale_skip").await?;
    let result = async {
        install_reconciliation_targets(&database.pool).await?;
        let account = create_gateway_account(&database.pool, "host_reconciliation").await?;
        let missing =
            insert_host_charge(&database.pool, account, Utc::now() - Duration::minutes(33)).await?;
        let inapplicable =
            insert_host_charge(&database.pool, account, Utc::now() - Duration::minutes(32)).await?;
        let releasable =
            insert_host_charge(&database.pool, account, Utc::now() - Duration::minutes(31)).await?;
        sqlx::query("DELETE FROM host_reconciliation_targets WHERE id = $1")
            .bind(missing.1)
            .execute(&database.pool)
            .await?;
        sqlx::query("UPDATE host_reconciliation_targets SET status = 'paid' WHERE id = $1")
            .bind(inapplicable.1)
            .execute(&database.pool)
            .await?;

        let summary = fail_stale_unsubmitted_host_charges(
            &database.pool,
            &ReconciliationTargets,
            GatewayAccountId::new(account.gateway_account_id),
        )
        .await?;
        assert_eq!(summary.failed(), 1);
        assert_eq!(summary.skipped(), 2);
        assert_eq!(attempt_status(&database.pool, missing.0).await?, "pending");
        assert_eq!(
            attempt_status(&database.pool, inapplicable.0).await?,
            "pending"
        );
        assert_eq!(target_status(&database.pool, inapplicable.1).await?, "paid");
        assert_eq!(
            attempt_status(&database.pool, releasable.0).await?,
            "failed"
        );
        assert_eq!(
            target_status(&database.pool, releasable.1).await?,
            "released"
        );
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

async fn install_reconciliation_targets(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE host_reconciliation_targets (
            id uuid PRIMARY KEY,
            billing_scope_id uuid NOT NULL,
            subscriber_id uuid NOT NULL,
            attempt_id uuid NOT NULL,
            status text NOT NULL
        )
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_host_charge(
    pool: &sqlx::PgPool,
    account: GatewayAccountFixture,
    created_at: chrono::DateTime<Utc>,
) -> Result<(Uuid, Uuid, Uuid), sqlx::Error> {
    let attempt_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    let subscriber_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO host_reconciliation_targets (
            id, billing_scope_id, subscriber_id, attempt_id, status
        ) VALUES ($1, $2, $3, $4, 'reserved')
        "#,
    )
    .bind(target_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(attempt_id)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO billing_payment_attempts (
            required_gateway_account_mode,
            id, billing_scope_id, subscriber_id, host_charge_target_id,
            attempt_kind, status, idempotency_key, request_fingerprint,
            amount_cents, currency, gateway_account_id,
            gateway_configuration_id, gateway_order_id, created_at, updated_at
        ) VALUES (
            'live',
            $1, $2, $3, $4, 'host_charge', 'pending', $5, $6,
            100, 'USD', $7, $8, $9, $10, $10
        )
        "#,
    )
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(target_id)
    .bind(format!("idem_{}", attempt_id.simple()))
    .bind(format!("host_charge:{target_id}:100:USD"))
    .bind(account.gateway_account_id)
    .bind(account.gateway_configuration_id)
    .bind(format!("order_{}", attempt_id.simple()))
    .bind(created_at)
    .execute(pool)
    .await?;
    Ok((attempt_id, target_id, subscriber_id))
}

async fn attempt_status(pool: &sqlx::PgPool, attempt_id: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT status FROM billing_payment_attempts WHERE id = $1")
        .bind(attempt_id)
        .fetch_one(pool)
        .await
}

async fn target_status(pool: &sqlx::PgPool, target_id: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT status FROM host_reconciliation_targets WHERE id = $1")
        .bind(target_id)
        .fetch_one(pool)
        .await
}

#[tokio::test]
async fn stale_host_charge_cleanup_preserves_open_attested_reversal_for_settlement_replay()
-> Result<(), Box<dyn Error>> {
    struct NoopReversalHost;

    #[async_trait]
    impl crate::ExternalReversalHostStore for NoopReversalHost {
        async fn lock_target(
            &self,
            _connection: &mut PgConnection,
            _target: syrup_rail::ExternalReversalHostChargeRelease,
        ) -> Result<(), crate::ExternalReversalHostStoreError> {
            Ok(())
        }

        async fn release(
            &self,
            _connection: &mut PgConnection,
            _release: syrup_rail::ExternalReversalHostChargeRelease,
        ) -> Result<
            crate::ExternalReversalHostTransitionOutcome,
            crate::ExternalReversalHostStoreError,
        > {
            Ok(crate::ExternalReversalHostTransitionOutcome::Unchanged)
        }
    }

    let database = TestDatabase::start("host_stale_rev").await?;
    let result = async {
        install_reconciliation_targets(&database.pool).await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let stale_at = Utc::now() - Duration::minutes(31);
        let (attempt_id, target_id, _) =
            insert_host_charge(&database.pool, account, stale_at).await?;
        let own_txn = "host-own-attested";
        sqlx::query(
            "UPDATE billing_payment_attempts
             SET status = 'review_required', gateway_transaction_id = $2,
                 review_required_at = $3
             WHERE id = $1",
        )
        .bind(attempt_id)
        .bind(own_txn)
        .bind(stale_at)
        .execute(&database.pool)
        .await?;
        let order_id = format!("order_{}", attempt_id.simple());
        for sale in ["host-other-sale", own_txn] {
            crate::store_compensating_processor_charge(
                &database.pool,
                syrup_rail::PaymentAttemptId::new(attempt_id),
                &syrup_rail::GatewayOrderId::from_correlation(&order_id)?,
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
        .bind(attempt_id)
        .fetch_one(&database.pool)
        .await?;
        sqlx::query(
            "UPDATE billing_processor_charges
             SET progression_state = 'external_reversal_required',
                 reconciliation_required_at = NULL,
                 external_reversal_required_at = clock_timestamp()
             WHERE id = $1",
        )
        .bind(own_charge)
        .execute(&database.pool)
        .await?;
        let actor = syrup_rail::ActorId::new(Uuid::now_v7());
        let reason = syrup_rail::ExternalReversalReason::new("verified host refund")?;
        let crate::ExternalReversalAttestationOutcome::Attested { attestation, .. } =
            crate::attest_external_reversal(
                &database.pool,
                &NoopReversalHost,
                syrup_rail::ProcessorChargeId::new(own_charge),
                actor,
                syrup_rail::ExternalReversalKind::Refund,
                &syrup_rail::GatewayTransactionId::new(own_txn)?,
                &reason,
            )
            .await?
        else {
            return Err("expected matching host charge attestation".into());
        };
        sqlx::query(
            "UPDATE billing_payment_attempts
             SET status = 'review_required', resolution_code = NULL,
                 resolved_at = NULL, submitted_at = NULL,
                 created_at = $2, updated_at = $2
             WHERE id = $1",
        )
        .bind(attempt_id)
        .bind(stale_at)
        .execute(&database.pool)
        .await?;

        let summary = fail_stale_unsubmitted_host_charges(
            &database.pool,
            &ReconciliationTargets,
            GatewayAccountId::new(account.gateway_account_id),
        )
        .await?;
        assert_eq!(summary.failed(), 0);
        assert_eq!(
            attempt_status(&database.pool, attempt_id).await?,
            "review_required"
        );
        assert_eq!(target_status(&database.pool, target_id).await?, "reserved");

        let crate::ExternalReversalAttestationOutcome::Replayed { attempt, .. } =
            crate::attest_external_reversal(
                &database.pool,
                &NoopReversalHost,
                syrup_rail::ProcessorChargeId::new(own_charge),
                actor,
                syrup_rail::ExternalReversalKind::Refund,
                &syrup_rail::GatewayTransactionId::new(own_txn)?,
                &reason,
            )
            .await?
        else {
            return Err("expected host charge settlement replay".into());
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
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn stale_host_charge_cleanup_skips_release_when_sibling_reversal_is_unverified()
-> Result<(), Box<dyn Error>> {
    struct NoopReversalHost;

    #[async_trait]
    impl crate::ExternalReversalHostStore for NoopReversalHost {
        async fn lock_target(
            &self,
            _connection: &mut PgConnection,
            _target: syrup_rail::ExternalReversalHostChargeRelease,
        ) -> Result<(), crate::ExternalReversalHostStoreError> {
            Ok(())
        }

        async fn release(
            &self,
            _connection: &mut PgConnection,
            _release: syrup_rail::ExternalReversalHostChargeRelease,
        ) -> Result<
            crate::ExternalReversalHostTransitionOutcome,
            crate::ExternalReversalHostStoreError,
        > {
            Ok(crate::ExternalReversalHostTransitionOutcome::Unchanged)
        }
    }

    let database = TestDatabase::start("host_stale_sib").await?;
    let result = async {
        install_reconciliation_targets(&database.pool).await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let stale_at = Utc::now() - Duration::minutes(31);
        let (stale_attempt_id, target_id, subscriber_id) =
            insert_host_charge(&database.pool, account, stale_at).await?;

        // Seed an older failed sibling attempt on the same target with an unverified reversal.
        let sibling_attempt_id = Uuid::now_v7();
        let sibling_order = format!("order_sib_{}", sibling_attempt_id.simple());
        let own_charge_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, resolved_at, resolution_code, created_at, updated_at
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'failed', 'idem-sib-unverified',
                $5, 100, 'USD', $6, $7, $8, 'txn-sib-own',
                $9, $9, 'processor_charge_externally_refunded', $9, $9
            )",
        )
        .bind(sibling_attempt_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(target_id)
        .bind(format!("host_charge:{target_id}:100:USD"))
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&sibling_order)
        .bind(stale_at - Duration::minutes(10))
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state, state_code,
                external_reversal_required_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-sib-own', 'primary', 'external_reversal_required',
                'processor_charge_external_reversal_required', clock_timestamp(),
                clock_timestamp(), 'host_charge', $6, 100, 'USD'
            )",
        )
        .bind(own_charge_id)
        .bind(sibling_attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&sibling_order)
        .bind(target_id)
        .execute(&database.pool)
        .await?;

        let summary = fail_stale_unsubmitted_host_charges(
            &database.pool,
            &ReconciliationTargets,
            GatewayAccountId::new(account.gateway_account_id),
        )
        .await?;
        assert_eq!(summary.failed(), 0);
        assert_eq!(summary.skipped(), 1);
        assert_eq!(
            attempt_status(&database.pool, stale_attempt_id).await?,
            "pending"
        );
        assert_eq!(target_status(&database.pool, target_id).await?, "reserved");

        // Once the sibling's own sale is attested, stale cleanup may release the target.
        let reason = syrup_rail::ExternalReversalReason::new("sibling own sale refunded")?;
        crate::attest_external_reversal(
            &database.pool,
            &NoopReversalHost,
            syrup_rail::ProcessorChargeId::new(own_charge_id),
            syrup_rail::ActorId::new(Uuid::now_v7()),
            syrup_rail::ExternalReversalKind::Refund,
            &syrup_rail::GatewayTransactionId::new("txn-sib-own")?,
            &reason,
        )
        .await?;
        sqlx::query("UPDATE billing_payment_attempts SET updated_at = $2 WHERE id = $1")
            .bind(stale_attempt_id)
            .bind(stale_at)
            .execute(&database.pool)
            .await?;

        let summary_after = fail_stale_unsubmitted_host_charges(
            &database.pool,
            &ReconciliationTargets,
            GatewayAccountId::new(account.gateway_account_id),
        )
        .await?;
        assert_eq!(summary_after.failed(), 1);
        assert_eq!(summary_after.skipped(), 0);
        assert_eq!(
            attempt_status(&database.pool, stale_attempt_id).await?,
            "failed"
        );
        assert_eq!(target_status(&database.pool, target_id).await?, "released");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}
