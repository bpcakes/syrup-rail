use std::error::Error;

use syrup_rail::{
    BillingScopeId, GatewayAccountId, GatewayAccountMode, GatewayConfigurationId,
    GatewayDiagnostic, GatewayPaymentDescriptor, GatewayTransactionId, PlanKey, SubscriberId,
};

use super::*;
use crate::test_support::{GatewayAccountFixture, TestDatabase, create_gateway_account};

/// Last-resort immutable evidence write used when another transaction keeps
/// the attempt row locked beyond the bounded application window.
///
/// Database foreign keys and uniqueness constraints remain the authority, so
/// this path can retain processor evidence without mutating or locking the
/// attempt itself.
async fn persist_approved_evidence_without_attempt_lock(
    pool: &PgPool,
    identity: PaymentAttemptIdentity,
    evidence: &ProcessorEvidence,
) -> Result<LockFreeApprovedEvidenceOutcome, Box<dyn Error>> {
    persist_approved_evidence_without_attempt_lock_with_policy(
        pool,
        identity,
        evidence,
        LockFreeApprovalPolicy::Reconcile,
    )
    .await
}

async fn persist_approved_evidence_without_attempt_lock_with_policy(
    pool: &PgPool,
    identity: PaymentAttemptIdentity,
    evidence: &ProcessorEvidence,
    policy: LockFreeApprovalPolicy,
) -> Result<LockFreeApprovedEvidenceOutcome, Box<dyn Error>> {
    let mut transaction = pool.begin().await?;
    let attempt = find_payment_attempt_by_id_on_connection(
        &mut transaction,
        identity.billing_scope_id(),
        identity.attempt_id(),
    )
    .await?
    .expect("fixture attempt");
    let outcome = retain_approved_charge(&mut transaction, &attempt, evidence, policy).await?;
    transaction.commit().await?;
    Ok(outcome)
}

async fn insert_host_charge_attempt(
    pool: &PgPool,
    gateway: GatewayAccountFixture,
    gateway_order_id: &str,
) -> Result<PaymentAttemptId, sqlx::Error> {
    let attempt_id = PaymentAttemptId::new(Uuid::now_v7());
    let host_charge_target_id = Uuid::now_v7();
    sqlx::query(
        r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id
            ) VALUES (
                'live',
                $1, $2, $3, $4, 'host_charge', 'pending', $5, $6,
                100, 'USD', $7, $8, $9
            )
            "#,
    )
    .bind(attempt_id.as_uuid())
    .bind(gateway.billing_scope_id)
    .bind(Uuid::now_v7())
    .bind(host_charge_target_id)
    .bind(format!("charge-test-{attempt_id}"))
    .bind(format!("host_charge:{host_charge_target_id}:100:USD"))
    .bind(gateway.gateway_account_id)
    .bind(gateway.gateway_configuration_id)
    .bind(gateway_order_id)
    .execute(pool)
    .await?;
    Ok(attempt_id)
}

fn approved_evidence(transaction_id: &str) -> ProcessorEvidence {
    approval_with_id(Some(transaction_id))
}

fn approval_with_id(transaction_id: Option<&str>) -> ProcessorEvidence {
    ProcessorEvidence::new(
        transaction_id.map(|id| GatewayTransactionId::new(id).unwrap()),
        None,
        Some(GatewayDiagnostic::new("1")),
        Some(GatewayDiagnostic::new("100")),
        Some(GatewayDiagnostic::new("Approved")),
        Some(GatewayDiagnostic::new("complete")),
        GatewayPaymentDescriptor::default(),
    )
}

async fn insert_subscription_attempt(
    pool: &PgPool,
    gateway: GatewayAccountFixture,
    attempt_kind: PaymentAttemptKind,
    gateway_order: &str,
) -> Result<PaymentAttemptIdentity, Box<dyn Error>> {
    assert!(matches!(
        attempt_kind,
        PaymentAttemptKind::SubscriptionRecovery
            | PaymentAttemptKind::SubscriptionPaymentMethodUpdate
    ));
    let attempt_id = PaymentAttemptId::new(Uuid::now_v7());
    let subscriber_id = SubscriberId::new(Uuid::now_v7());
    let payment_method_id = Uuid::now_v7();
    let subscription_id = Uuid::now_v7();
    let plan_key = PlanKey::new("fallback-plan")?;
    let gateway_order_id = GatewayOrderId::from_correlation(gateway_order)?;
    sqlx::query(
        r#"
            WITH input AS (
                SELECT
                    $1::uuid AS attempt_id,
                    $2::uuid AS billing_scope_id,
                    $3::uuid AS subscriber_id,
                    $4::uuid AS gateway_account_id,
                    $5::uuid AS gateway_configuration_id,
                    $6::text AS plan_key,
                    $7::text AS gateway_order_id,
                    $8::text AS attempt_kind,
                    $9::uuid AS payment_method_id,
                    $10::uuid AS subscription_id,
                    clock_timestamp() AS period_start_at
            ), payment_method AS (
                INSERT INTO billing_payment_methods (
                    id, billing_scope_id, subscriber_id, gateway_account_id,
                    gateway_payment_method_reference, status
                )
                SELECT payment_method_id, billing_scope_id, subscriber_id,
                    gateway_account_id, 'method-' || gateway_order_id, 'active'
                FROM input
                RETURNING id
            ), subscription AS (
                INSERT INTO billing_subscriptions (
            required_gateway_account_mode,
                    id, billing_scope_id, subscriber_id, plan_key, status,
                    gateway_account_id, payment_method_id, amount_cents, currency,
                    current_period_start_at, current_period_end_at, next_renewal_at,
                    initial_transaction_id, phase, recurring_period_kind,
                    recurring_period_count, dunning_retry_delays_seconds,
                    dunning_exhaustion, past_due_access, next_payment_attempt_at
                )
                SELECT 'live', subscription_id, billing_scope_id, subscriber_id, plan_key, 'active',
                    gateway_account_id, payment_method_id, 100, 'USD', period_start_at,
                    period_start_at + interval '30 days',
                    period_start_at + interval '30 days',
                    'initial-' || gateway_order_id, 'recurring',
                    'calendar_months', 1, ARRAY[]::bigint[],
                    'remain_past_due', 'suspend_immediately',
                    period_start_at + interval '30 days'
                FROM input CROSS JOIN payment_method
                RETURNING id
            )
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, plan_key, subscription_id,
                payment_method_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, billing_period_start_at,
                billing_period_end_at, gateway_account_id, gateway_configuration_id,
                gateway_order_id, payment_method_update_expected_payment_method_id,
                payment_method_update_expected_initial_transaction_id,
                subscription_expected_payment_method_id,
                subscription_expected_initial_transaction_id, subscription_expected_status
            )
            SELECT 'live', attempt_id, billing_scope_id, subscriber_id, plan_key, subscription_id,
                payment_method_id, attempt_kind, 'pending', 'fallback-' || attempt_id::text,
                attempt_kind || ':' || subscription_id::text,
                CASE WHEN attempt_kind = 'subscription_payment_method_update' THEN 0 ELSE 100 END,
                'USD',
                CASE WHEN attempt_kind = 'subscription_recovery' THEN period_start_at END,
                CASE WHEN attempt_kind = 'subscription_recovery'
                    THEN period_start_at + interval '30 days' END,
                gateway_account_id, gateway_configuration_id, gateway_order_id,
                CASE WHEN attempt_kind = 'subscription_payment_method_update'
                    THEN payment_method_id END,
                CASE WHEN attempt_kind = 'subscription_payment_method_update'
                    THEN 'initial-' || gateway_order_id END,
                CASE WHEN attempt_kind = 'subscription_recovery' THEN payment_method_id END,
                CASE WHEN attempt_kind = 'subscription_recovery'
                    THEN 'initial-' || gateway_order_id END,
                CASE WHEN attempt_kind = 'subscription_recovery' THEN 'active' END
            FROM input CROSS JOIN subscription
            "#,
    )
    .bind(attempt_id.as_uuid())
    .bind(gateway.billing_scope_id)
    .bind(subscriber_id.as_uuid())
    .bind(gateway.gateway_account_id)
    .bind(gateway.gateway_configuration_id)
    .bind(plan_key.as_str())
    .bind(gateway_order_id.expose())
    .bind(attempt_kind.as_str())
    .bind(payment_method_id)
    .bind(subscription_id)
    .execute(pool)
    .await?;

    Ok(PaymentAttemptIdentity::new(
        attempt_id,
        BillingScopeId::new(gateway.billing_scope_id),
        subscriber_id,
        GatewayAccountId::new(gateway.gateway_account_id),
        GatewayConfigurationId::new(gateway.gateway_configuration_id),
        GatewayAccountMode::Live,
    ))
}

#[tokio::test]
async fn concurrent_approvals_identify_the_same_sale_or_record_a_distinct_charge()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_late_sales").await?;
    let result = async {
        let pool = &database.pool;
        let account = create_gateway_account(pool, "test_gateway").await?;
        for (initial_id, second_id, expected_role) in [
            (Some("late-a"), "late-b", ProcessorChargeRole::Additional),
            (None, "identified-sale", ProcessorChargeRole::Primary),
        ] {
            let identity = insert_subscription_attempt(
                pool, account, PaymentAttemptKind::SubscriptionRecovery, second_id,
            ).await?;
            sqlx::query("UPDATE billing_payment_attempts SET status = 'declined', resolved_at = clock_timestamp() WHERE id = $1")
                .bind(identity.attempt_id().as_uuid())
                .execute(pool).await?;
            let mut holder = pool.begin().await?;
            sqlx::query("SELECT id FROM billing_payment_attempts WHERE id = $1 FOR NO KEY UPDATE")
                .bind(identity.attempt_id().as_uuid())
                .execute(&mut *holder).await?;
            let attempt = find_payment_attempt_by_id_on_connection(
                &mut holder, identity.billing_scope_id(), identity.attempt_id(),
            ).await?.unwrap();
            let progression = ProcessorChargeProgression::ExternalReversalRequired;
            let mut first = pool.begin().await?;
            let first_id = observe_processor_charge(
                &mut first, &attempt, &approval_with_id(initial_id), progression,
            ).await?.owned_id()?;
            let mut second = pool.begin().await?;
            let pid = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *second).await?;
            let next_sale = approved_evidence(second_id);
            let (second_sale, released) = tokio::join!(
                observe_processor_charge(&mut second, &attempt, &next_sale, progression),
                crate::test_support::commit_after_lock_wait(first, pid),
            );
            released?;
            let ObservedCharge::Owned(charge) = second_sale? else {
                return Err("both observations belong to the recovery".into());
            };
            assert_eq!(charge.role, expected_role);
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT gateway_transaction_id FROM billing_processor_charges
                 WHERE attempt_id = $1 AND progression_state = 'external_reversal_required'
                 ORDER BY gateway_transaction_id",
            )
            .bind(identity.attempt_id().as_uuid())
            .fetch_all(&mut *second).await?;
            let expected: Vec<_> = initial_id.into_iter().chain([second_id]).collect();
            assert_eq!(ids, expected);
            second.commit().await?;
            if initial_id.is_none() {
                let fresh = persist_approved_evidence_without_attempt_lock(pool, identity, &ProcessorEvidence::default()).await?;
                assert!(matches!(fresh, LockFreeApprovedEvidenceOutcome::Persisted(id) if id != first_id));
                let snapshot = storage::attempt_with_observed_charge(&mut holder, identity, first_id).await?;
                let original = syrup_rail::GatewayPaymentOutcome::new(syrup_rail::GatewayPaymentStatus::Approved, approval_with_id(None));
                assert!(matches!(snapshot.observation(&original.approved_evidence().unwrap()), Some(syrup_rail::ApprovalObservation::AwaitingReversal(_))));
            }
            holder.rollback().await?;
        }
        Ok::<_, Box<dyn Error>>(())
    }.await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn pending_approval_is_reclassified_after_a_concurrent_decline() -> Result<(), Box<dyn Error>>
{
    let database = TestDatabase::start("rail_race").await?;
    let result = async {
        let pool = &database.pool;
        let account = create_gateway_account(pool, "test_gateway").await?;
        for classify_before_decline in [false, true] {
            let order = if classify_before_decline { "classified-first" } else { "declined-first" };
            let identity = insert_subscription_attempt(
                pool, account, PaymentAttemptKind::SubscriptionRecovery, order,
            ).await?;
            let sale = approved_evidence(order);
            let classify = || crate::classify_pending_processor_charges(pool, identity.gateway_account_id(), 1);
            let retain = || persist_approved_evidence_without_attempt_lock(pool, identity, &sale);
            sqlx::query("UPDATE billing_payment_attempts SET status = 'review_required' WHERE id = $1")
                .bind(identity.attempt_id().as_uuid()).execute(pool).await?;
            let mut decline = pool.begin().await?;
            if classify_before_decline {
                retain().await?;
                assert_eq!(classify().await?.transitioned(), 1);
            }
            let attempt = crate::attempts::lock_payment_attempt_for_outcome(
                &mut decline, identity.billing_scope_id(), identity.attempt_id(),
            ).await?.expect("reserved recovery");
            crate::attempts::persist_attempt_transition(
                &mut decline, &attempt, &ProcessorEvidence::default(),
                crate::attempts::AttemptTransition::Resolved {
                    status: crate::attempts::AttemptResolutionStatus::Declined, resolution_code: None,
                },
            ).await?;
            if !classify_before_decline {
                store_compensating_processor_charge(pool, identity.attempt_id(), attempt.request().gateway_order_id(), &sale).await?;
            }
            decline.commit().await?;
            // Sales committed before the decline were promoted in its transaction.
            // A concurrent insert still has a pending item in the indexed queue.
            assert_eq!(classify().await?.transitioned(), u64::from(!classify_before_decline));
            assert_eq!(classify().await?.transitioned(), 0);

            // Older promotion code retained a reconciliation reason on the reversal queue.
            sqlx::query("UPDATE billing_processor_charges SET state_code = 'approved_charge_waiting_for_application' WHERE attempt_id = $1")
                .bind(identity.attempt_id().as_uuid()).execute(pool).await?;
            retain().await?;
            let (progression, reason): (String, String) = sqlx::query_as(
                "SELECT progression_state, state_code FROM billing_processor_charges WHERE attempt_id = $1",
            ).bind(identity.attempt_id().as_uuid()).fetch_one(pool).await?;
            assert_eq!(progression, "external_reversal_required");
            assert_eq!(reason, ProcessorChargeStateCode::ExternalReversalRequired.as_str());
        }
        let conflict = insert_subscription_attempt(pool, account, PaymentAttemptKind::SubscriptionRecovery, "charge-identity-conflict").await?;
        let sale = approved_evidence("different-sale");
        // The independent writer sees a pending attempt before its unknown outcome records another transaction.
        persist_approved_evidence_without_attempt_lock(pool, conflict, &sale).await?;
        assert_eq!(crate::classify_pending_processor_charges(pool, conflict.gateway_account_id(), 10).await?.transitioned(), 1);
        let mut writer = pool.begin().await?;
        let attempt = crate::attempts::lock_payment_attempt_for_outcome(&mut writer, conflict.billing_scope_id(), conflict.attempt_id()).await?.unwrap();
        crate::attempts::persist_attempt_transition(&mut writer, &attempt,
            &approved_evidence("original-sale"), crate::attempts::AttemptTransition::Resolved {
                status: crate::attempts::AttemptResolutionStatus::Unknown, resolution_code: None
            }).await?;
        let current = crate::attempts::reload_payment_attempt(&mut writer, &attempt).await?;
        assert!(current.reversal_review().is_some());
        let observed = observe_charge_for_review(&mut writer, &current, &sale, ProcessorChargeProgression::ReconciliationRequired).await?;
        assert_eq!(charge_by_id(&mut writer, observed.owned_id()?).await?.progression(), ProcessorChargeProgression::ExternalReversalRequired);
        writer.commit().await?;
        // Prior writers could leave terminal sales and conflicting sales outside the classifier queue.
        sqlx::query("UPDATE billing_processor_charges SET progression_state = 'reconciliation_required',
            reconciliation_required_at = clock_timestamp(), external_reversal_required_at = NULL")
            .execute(pool).await?;
        for _ in 0..2 {
            sqlx::raw_sql(include_str!("../../schema/v7/repair_terminal_charge_queue.sql"))
                .execute(pool).await?;
        }
        let repaired = crate::classify_pending_processor_charges(pool, syrup_rail::GatewayAccountId::new(account.gateway_account_id), 10).await?;
        assert_eq!(repaired.transitioned(), 3);
        Ok::<_, Box<dyn Error>>(())
    }.await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn concurrent_identification_returns_the_committed_owner() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("sale_claim").await?;
    let result = async {
        let pool = &database.pool;
        let account = create_gateway_account(pool, "test_gateway").await?;
        let owner = insert_subscription_attempt(pool, account, PaymentAttemptKind::SubscriptionRecovery, "owner").await?;
        let contender = insert_subscription_attempt(pool, account, PaymentAttemptKind::SubscriptionRecovery, "contender").await?;
        for identity in [owner, contender] {
            persist_approved_evidence_without_attempt_lock(pool, identity, &approval_with_id(None)).await?;
        }
        let sale = approved_evidence("one-transaction");
        let mut winning = pool.begin().await?;
        let attempt = find_payment_attempt_by_id_on_connection(&mut winning, owner.billing_scope_id(), owner.attempt_id()).await?.unwrap();
        retain_approved_charge(&mut winning, &attempt, &sale, LockFreeApprovalPolicy::Reconcile).await?;
        let mut losing = pool.begin().await?;
        let attempt = find_payment_attempt_by_id_on_connection(&mut losing, contender.billing_scope_id(), contender.attempt_id()).await?.unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *losing).await?;
        let (observation, released) = tokio::join!(
            retain_approved_charge(&mut losing, &attempt, &sale, LockFreeApprovalPolicy::Reconcile),
            crate::test_support::commit_after_lock_wait(winning, pid)
        );
        released?;
        assert_eq!(observation?, LockFreeApprovedEvidenceOutcome::OwnedByOtherAttempt);
        let still_sparse: bool = sqlx::query_scalar("SELECT gateway_transaction_id IS NULL FROM billing_processor_charges WHERE attempt_id = $1")
            .bind(contender.attempt_id().as_uuid()).fetch_one(&mut *losing).await?;
        assert!(still_sparse);
        losing.commit().await?;
        Ok::<_, Box<dyn Error>>(())
    }.await;
    database.cleanup().await?;
    result
}

#[tokio::test]
async fn distinct_approval_can_be_retained_while_an_unidentified_charge_is_locked()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_distinct").await?;
    let result = async {
        let pool = &database.pool;
        let account = create_gateway_account(pool, "test_gateway").await?;
        let identity = insert_subscription_attempt(
            pool, account, PaymentAttemptKind::SubscriptionRecovery, "distinct-order",
        ).await?;
        persist_approved_evidence_without_attempt_lock(pool, identity, &ProcessorEvidence::default()).await?;
        let mut holder = pool.begin().await?;
        sqlx::query("SELECT id FROM billing_processor_charges WHERE attempt_id = $1 FOR UPDATE")
            .bind(identity.attempt_id().as_uuid()).execute(&mut *holder).await?;
        let mut writer = pool.begin().await?;
        set_enrollment_timeouts(&mut writer).await?;
        let attempt = find_payment_attempt_by_id_on_connection(
            &mut writer, identity.billing_scope_id(), identity.attempt_id(),
        ).await?.expect("reserved recovery");
        assert!(matches!(
            retain_approved_charge(&mut writer, &attempt, &approved_evidence("distinct-sale"),
                LockFreeApprovalPolicy::Reconcile).await?,
            LockFreeApprovedEvidenceOutcome::Persisted(_),
        ));
        let role: String = sqlx::query_scalar(
            "SELECT charge_role FROM billing_processor_charges WHERE gateway_transaction_id = 'distinct-sale'",
        ).fetch_one(&mut *writer).await?;
        assert_eq!(role, "additional");
        writer.commit().await?;
        holder.rollback().await?;
        Ok::<_, Box<dyn Error>>(())
    }.await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn lock_free_expired_primary_evidence_starts_in_typed_external_reversal()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_lock_exp").await?;
    let result = async {
        let gateway = create_gateway_account(&database.pool, "test_gateway").await?;
        for (expired, order, expected) in [
            (
                true,
                "expired-fallback-order",
                (
                    "external_reversal_required".to_owned(),
                    Some("subscription_approved_period_expired".to_owned()),
                    true,
                ),
            ),
            (
                false,
                "unexpired-fallback-order",
                ("pending".to_owned(), None, false),
            ),
        ] {
            let recovery = insert_subscription_attempt(
                &database.pool,
                gateway,
                PaymentAttemptKind::SubscriptionRecovery,
                order,
            )
            .await?;
            let mut held = database.pool.begin().await?;
            sqlx::query("SELECT id FROM billing_payment_attempts WHERE id = $1 FOR NO KEY UPDATE")
                .bind(recovery.attempt_id().as_uuid()).execute(&mut *held).await?;
            persist_approved_evidence_without_attempt_lock(
                &database.pool, recovery,
                &approval_with_id(None),
            ).await?;
            let mut replay = database.pool.begin().await?;
            let charge_id: Uuid = sqlx::query_scalar("SELECT id FROM billing_processor_charges WHERE attempt_id = $1")
                .bind(recovery.attempt_id().as_uuid()).fetch_one(&mut *replay).await?;
            transition_charge(&mut replay, charge_id, ProcessorChargeProgression::ReconciliationRequired, None).await?;
            assert_eq!(charge_by_id(&mut replay, charge_id).await?.state_code(), Some(ProcessorChargeStateCode::TransactionIdentityRequired));
            replay.rollback().await?;
            let evidence = approved_evidence(&format!("txn_{order}"));
            let mut first_id = None;
            for _ in 0..2 {
                let observed = persist_approved_evidence_without_attempt_lock_with_policy(
                        &database.pool,
                        recovery,
                        &evidence,
                        if expired {
                            LockFreeApprovalPolicy::ReverseExpiredPeriod
                        } else {
                            LockFreeApprovalPolicy::Reconcile
                        },
                    )
                    .await?;
                match (first_id, observed) {
                    (None, LockFreeApprovedEvidenceOutcome::Persisted(id)) => first_id = Some(id),
                    (Some(expected), LockFreeApprovedEvidenceOutcome::ExactReplay(id)) => assert_eq!(expected, id),
                    other => panic!("unexpected observation: {other:?}"),
                }
            }
            held.rollback().await?;
            let counts: (i64, i64) = sqlx::query_as(
                "SELECT count(*), count(*) FILTER (WHERE charge_role = 'primary' AND gateway_transaction_id IS NOT NULL)
                 FROM billing_processor_charges WHERE attempt_id = $1"
            ).bind(recovery.attempt_id().as_uuid()).fetch_one(&database.pool).await?;
            assert_eq!(counts, (1, 1));
            let charge: (String, Option<String>, bool) = sqlx::query_as(
                r#"
                SELECT progression_state, state_code,
                    external_reversal_required_at IS NOT NULL
                FROM billing_processor_charges WHERE attempt_id = $1
                "#,
            )
            .bind(recovery.attempt_id().as_uuid())
            .fetch_one(&database.pool)
            .await?;
            assert_eq!(charge, expected);
            let status: String =
                sqlx::query_scalar("SELECT status FROM billing_payment_attempts WHERE id = $1")
                    .bind(recovery.attempt_id().as_uuid())
                    .fetch_one(&database.pool)
                    .await?;
            assert_eq!(
                status, "pending",
                "the lock-free write never touches the attempt"
            );
        }
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn lock_free_subscription_evidence_preserves_replay_and_ownership()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_lock_fb").await?;
    let result = async {
            let gateway = create_gateway_account(&database.pool, "test_gateway").await?;
            let recovery = insert_subscription_attempt(
                &database.pool,
                gateway,
                PaymentAttemptKind::SubscriptionRecovery,
                "recovery-fallback-order",
            )
            .await?;
            let evidence = approved_evidence("txn_recovery_fallback");
            let LockFreeApprovedEvidenceOutcome::Persisted(id) = persist_approved_evidence_without_attempt_lock(
                &database.pool, recovery, &evidence,
            ).await? else { panic!("expected newly retained charge"); };
            assert_eq!(persist_approved_evidence_without_attempt_lock(&database.pool, recovery, &evidence).await?, LockFreeApprovedEvidenceOutcome::ExactReplay(id));
            let owner = insert_subscription_attempt(
                &database.pool,
                gateway,
                PaymentAttemptKind::SubscriptionPaymentMethodUpdate,
                "replacement-owner-order",
            )
            .await?;
            let contender = insert_subscription_attempt(
                &database.pool,
                gateway,
                PaymentAttemptKind::SubscriptionPaymentMethodUpdate,
                "replacement-contender-order",
            )
            .await?;
            let evidence = approved_evidence("txn_replacement_owner");
            let LockFreeApprovedEvidenceOutcome::Persisted(owner_charge) = persist_approved_evidence_without_attempt_lock(
                &database.pool, owner, &evidence,
            ).await? else { panic!("expected owned validation"); };
            assert_eq!(
                persist_approved_evidence_without_attempt_lock(
                    &database.pool,
                    contender,
                    &evidence,
                )
                .await?,
                LockFreeApprovedEvidenceOutcome::OwnedByOtherAttempt
            );
            let mut tx = database.pool.begin().await?;
            let foreign = storage::attempt_with_observed_charge(&mut tx, contender, owner_charge).await;
            assert!(matches!(foreign, Err(ProcessorChargeStoreError::InvalidState(FOREIGN_APPROVAL))));
            tx.rollback().await?;
            let dimensions: (String, Option<Uuid>, i32, String, String) = sqlx::query_as(
                "SELECT attempt_kind, host_charge_target_id, amount_cents, currency, progression_state FROM billing_processor_charges WHERE attempt_id = $1",
            )
            .bind(owner.attempt_id().as_uuid())
            .fetch_one(&database.pool)
            .await?;
            assert_eq!(
                dimensions,
                (
                    "subscription_payment_method_update".to_owned(),
                    None,
                    0,
                    "USD".to_owned(),
                    "pending".to_owned(),
                )
            );
            let contender_charges: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM billing_processor_charges WHERE attempt_id = $1",
            )
            .bind(contender.attempt_id().as_uuid())
            .fetch_one(&database.pool)
            .await?;
            assert_eq!(contender_charges, 0);
            Ok::<_, Box<dyn Error>>(())
        }
        .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn compensating_store_retries_transient_database_failures() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_chg_retry").await?;
    let result = async {
        let gateway = create_gateway_account(&database.pool, "test_gateway").await?;
        let attempt_id = insert_host_charge_attempt(&database.pool, gateway, "retry-order").await?;
        sqlx::raw_sql(
            r#"
                CREATE SEQUENCE processor_charge_retry_sequence;
                CREATE FUNCTION fail_first_processor_charge_writes()
                RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF nextval('processor_charge_retry_sequence') <= 2 THEN
                        RAISE EXCEPTION 'transient test failure' USING ERRCODE = '40001';
                    END IF;
                    RETURN NEW;
                END;
                $$;
                CREATE TRIGGER fail_first_processor_charge_writes
                BEFORE INSERT ON billing_processor_charges
                FOR EACH ROW EXECUTE FUNCTION fail_first_processor_charge_writes();
                "#,
        )
        .execute(&database.pool)
        .await?;

        let order = GatewayOrderId::from_correlation("retry-order")?;
        let outcome = store_compensating_processor_charge(
            &database.pool,
            attempt_id,
            &order,
            &approved_evidence("txn_retry"),
        )
        .await?;
        assert_eq!(outcome, CompensatingProcessorChargeOutcome::Observed);
        let attempts: i64 =
            sqlx::query_scalar("SELECT last_value::bigint FROM processor_charge_retry_sequence")
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(attempts, 3);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM billing_processor_charges WHERE attempt_id = $1",
        )
        .bind(attempt_id.as_uuid())
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(count, 1);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn transaction_observation_preserves_exact_replay_and_rejects_drift()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_charge_tx").await?;
    let result = async {
        let gateway = create_gateway_account(&database.pool, "test_gateway").await?;
        let attempt_id = insert_host_charge_attempt(&database.pool, gateway, "tx-order").await?;
        let order = GatewayOrderId::from_correlation("tx-order")?;
        let evidence = approved_evidence("txn_transactional");
        let mut transaction = database.pool.begin().await?;
        let observed = observe_processor_charge_in_transaction(
            &mut transaction,
            attempt_id,
            &order,
            &evidence,
            ProcessorChargeProgression::Pending,
        )
        .await?;
        assert!(matches!(
            observed,
            ProcessorChargeObservationOutcome::Observed(_)
        ));
        let promoted = observe_processor_charge_in_transaction(&mut transaction, attempt_id, &order, &evidence,
            ProcessorChargeProgression::ReconciliationRequired).await?;
        assert!(matches!(promoted, ProcessorChargeObservationOutcome::ExactReplay(charge)
            if charge.state_code() == Some(ProcessorChargeStateCode::ApprovedChargeWaitingForApplication)));
        sqlx::query("UPDATE billing_payment_attempts SET status = 'declined', resolved_at = now() WHERE id = $1")
            .bind(attempt_id.as_uuid()).execute(&mut *transaction).await?;
        let replay = observe_processor_charge_in_transaction(
            &mut transaction,
            attempt_id,
            &order,
            &evidence,
            ProcessorChargeProgression::ReconciliationRequired,
        )
        .await?;
        assert!(matches!(
            replay,
            ProcessorChargeObservationOutcome::ExactReplay(charge) if charge.progression() == ProcessorChargeProgression::ExternalReversalRequired
        ));
        let mut changed = approved_evidence("txn_transactional");
        changed = ProcessorEvidence::new(
            changed.transaction_id().cloned(),
            changed.payment_method_reference().cloned(),
            changed.response().cloned(),
            changed.response_code().cloned(),
            Some(GatewayDiagnostic::new("Changed")),
            changed.condition().cloned(),
            changed.descriptor().clone(),
        );
        let drift = observe_processor_charge_in_transaction(
            &mut transaction,
            attempt_id,
            &order,
            &changed,
            ProcessorChargeProgression::ReconciliationRequired,
        )
        .await;
        assert!(matches!(
            drift,
            Err(ProcessorChargeStoreError::InvalidState(
                "processor charge replay evidence changed"
            ))
        ));
        transaction.rollback().await?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn attempt_without_charge_uses_bounded_presence_probes() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("charge_plan").await?;
    let result = async {
        let pool = &database.pool;
        sqlx::raw_sql(include_str!("../payment_method_metadata/query_plan_fixture.sql")).execute(pool).await?;
        sqlx::query("INSERT INTO billing_processor_charges
            (id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
             gateway_transaction_id, charge_role, progression_state, observed_at)
            SELECT id, id, billing_scope_id, gateway_account_id, gateway_order_id,
                CASE WHEN get_byte(uuid_send(id), 0) < 128 THEN gateway_transaction_id END,
                'primary', 'pending', now()
            FROM billing_payment_attempts WHERE gateway_order_id <> 'order_1'")
            .execute(pool).await?;
        sqlx::query("UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
            external_reversal_required_at = now(), state_code = 'subscription_approved_period_expired'
            WHERE gateway_transaction_id IS NOT NULL").execute(pool).await?;
        sqlx::query("ANALYZE billing_processor_charges").execute(pool).await?;
        let query = format!("EXPLAIN (ANALYZE, FORMAT JSON) {} WHERE gateway_order_id = 'order_1' AND gateway_account_id = md5('account')::uuid",
            crate::attempts::PAYMENT_ATTEMPT_SELECT);
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(query)).fetch_one(pool).await?;
        let root = crate::test_support::explain_plan_root(&plan)?;
        for index in ["billing_processor_charges_attempt_transaction_idx", "billing_processor_charges_attempt_transactionless_idx"] {
            let node = crate::test_support::find_plan_index_node(root, index).expect("indexed charge probe");
            assert_eq!(node["Actual Rows"].as_f64(), Some(0.0));
            assert!(node["Index Cond"].as_str().is_some_and(|condition| condition.contains("attempt_id")));
        }
        let dispatch = format!("EXPLAIN (GENERIC_PLAN TRUE, FORMAT JSON) {}", crate::renewal::DUE_RENEWALS_ALL_FIRST_PAGE_SQL);
        let plan: serde_json::Value = sqlx::raw_sql(sqlx::AssertSqlSafe(dispatch.as_str())).fetch_one(pool).await?.try_get(0)?;
        let root = crate::test_support::explain_plan_root(&plan)?;
        let expiry = crate::test_support::find_plan_index_node(root, "billing_processor_charges_attempt_transaction_idx")
            .unwrap_or_else(|| panic!("expected an attempt-indexed expiry probe: {plan}"));
        assert!(expiry["Index Cond"].as_str().is_some_and(|condition| condition.contains("attempt_id")));
        let id: Uuid = sqlx::query_scalar("SELECT id FROM billing_payment_attempts WHERE gateway_order_id = 'order_1'")
            .fetch_one(pool).await?;
        let lock = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", crate::attempts::LOCK_STALE_CHARGES_SQL);
        let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(lock)).bind(&[id][..]).fetch_one(pool).await?;
        let root = crate::test_support::explain_plan_root(&plan)?;
        let probe = crate::test_support::find_plan_index_node(root, "billing_processor_charges_account_order_idx")
            .unwrap_or_else(|| panic!("expected an order-indexed charge lock: {plan}"));
        assert_eq!(probe["Actual Rows"].as_f64(), Some(0.0));
        Ok::<_, Box<dyn Error>>(())
    }.await;
    database.cleanup().await?;
    result
}
