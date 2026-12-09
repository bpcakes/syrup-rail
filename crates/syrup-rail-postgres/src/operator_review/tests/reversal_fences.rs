use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sqlx::PgConnection;
use syrup_rail::{
    AttemptSaleAttestation, BillingContact, ChargeRenewal, CurrencyCode, DeletionBlockerQuery,
    GatewayAccountMode, GatewayConfigurationId, GatewayLifecycleCursorKey,
    GatewayLifecycleQueryPolicy, GatewayMutationReferenceFactory, GatewayOrderId,
    GatewayProviderKey, HostChargePaymentOutcome, HostChargePaymentResult, IdempotencyKey,
    PaymentAttemptId, PaymentAttemptKind, PaymentGateway, PaymentToken, PlanKey,
    RecoverSubscriptionPayment, ResolvedGateway, SubscriptionId, SubscriptionPaymentContext,
    SubscriptionRecoveryReservationOutcome, SubscriptionRecoveryReservationRejection,
    SubscriptionRenewalReservationOutcome, SubscriptionRenewalReservationRejection,
};

use super::*;

struct NoopReversalHost;

#[async_trait]
impl ExternalReversalHostStore for NoopReversalHost {
    async fn lock_target(
        &self,
        _connection: &mut PgConnection,
        _target: ExternalReversalHostChargeRelease,
    ) -> Result<(), ExternalReversalHostStoreError> {
        Ok(())
    }

    async fn release(
        &self,
        _connection: &mut PgConnection,
        _release: ExternalReversalHostChargeRelease,
    ) -> Result<ExternalReversalHostTransitionOutcome, ExternalReversalHostStoreError> {
        Ok(ExternalReversalHostTransitionOutcome::Unchanged)
    }
}

struct TestOrderFactory;

impl GatewayMutationReferenceFactory for TestOrderFactory {
    fn for_attempt(
        &self,
        _kind: PaymentAttemptKind,
        attempt_id: PaymentAttemptId,
    ) -> GatewayOrderId {
        GatewayOrderId::from_generated_attempt(
            format!("sr_test_{}", attempt_id.as_uuid().simple()),
            attempt_id,
        )
        .expect("canonical generated order ID")
    }
}

struct PanickingGateway;

#[async_trait]
impl PaymentGateway for PanickingGateway {
    async fn account_mode(
        &self,
    ) -> Result<syrup_rail::GatewayAccountMode, syrup_rail::GatewayError> {
        panic!("reservation must not call provider")
    }

    async fn sale(
        &self,
        _request: syrup_rail::GatewaySaleRequest,
    ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
        panic!("reservation must not call provider")
    }

    async fn store_payment_method(
        &self,
        _request: syrup_rail::GatewayStorePaymentMethodRequest,
    ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
        panic!("reservation must not call provider")
    }

    async fn query_transaction(
        &self,
        _request: syrup_rail::GatewayQueryRequest,
    ) -> Result<Option<syrup_rail::GatewayPaymentOutcome>, syrup_rail::GatewayError> {
        panic!("reservation must not call provider")
    }

    async fn query_transaction_reports(
        &self,
        _request: syrup_rail::GatewayTransactionReportRequest,
    ) -> Result<Vec<syrup_rail::GatewayTransactionReport>, syrup_rail::GatewayError> {
        panic!("reservation must not call provider")
    }
}

fn test_gateway(account: &crate::test_support::GatewayAccountFixture) -> ResolvedGateway {
    ResolvedGateway::new(
        BillingScopeId::new(account.billing_scope_id),
        GatewayAccountId::new(account.gateway_account_id),
        GatewayConfigurationId::new(account.gateway_configuration_id),
        GatewayProviderKey::new("nmi").expect("valid provider"),
        GatewayLifecycleQueryPolicy::new(
            GatewayLifecycleCursorKey::new("test_cursor").expect("valid cursor"),
            Duration::minutes(1),
            10,
            2,
            2,
            20,
        )
        .expect("valid policy"),
        Arc::new(TestOrderFactory),
        Arc::new(PanickingGateway),
    )
}

#[tokio::test]
async fn unverified_renewal_reversal_blocks_due_dispatch_renewal_recovery_and_deletion_until_verified()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_ren_fence").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let (subscription_id, attempt_id) =
            insert_review_renewal(&database, &account, subscriber_id, "ren-fence").await?;
        let period_start_at: DateTime<Utc> =
            sqlx::query_scalar("SELECT next_renewal_at FROM billing_subscriptions WHERE id = $1")
                .bind(subscription_id)
                .fetch_one(&database.pool)
                .await?;

        let other_charge_id = Uuid::now_v7();
        let own_charge_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state, state_code,
                external_reversal_required_at, externally_reversed_at, observed_at,
                attempt_kind, plan_key, amount_cents, currency
            ) VALUES
            ($1, $3, $4, $5, 'order-ren-fence', 'txn-ren-other', 'additional', 'externally_reversed',
             'processor_charge_external_reversal_required', clock_timestamp(), clock_timestamp(),
             clock_timestamp(), 'subscription_renewal', 'test_plan', 500, 'USD'),
            ($2, $3, $4, $5, 'order-ren-fence', 'txn-ren-own', 'primary', 'external_reversal_required',
             'processor_charge_external_reversal_required', clock_timestamp(), NULL,
             clock_timestamp(), 'subscription_renewal', 'test_plan', 500, 'USD')",
        )
        .bind(other_charge_id)
        .bind(own_charge_id)
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .execute(&database.pool)
        .await?;
        let actor = ActorId::new(Uuid::now_v7());
        sqlx::query(
            "INSERT INTO billing_external_reversal_attestations (
                processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
                prior_resolution_code, final_resolution_code, gateway_account_id,
                gateway_configuration_id, gateway_order_id, amount_cents, currency,
                gateway_transaction_id, attested_at
            ) VALUES (
                $1, $2, $3, 'refund', 'other sale refund',
                'processor_charge_external_reversal_required',
                'processor_charge_externally_refunded', $4, $5, 'order-ren-fence',
                500, 'USD', 'txn-ren-other', clock_timestamp()
            )",
        )
        .bind(other_charge_id)
        .bind(attempt_id)
        .bind(actor.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "UPDATE billing_payment_attempts
             SET status = 'failed', gateway_transaction_id = 'txn-ren-own',
                 resolution_code = 'processor_charge_externally_refunded',
                 resolved_at = clock_timestamp()
             WHERE id = $1",
        )
        .bind(attempt_id)
        .execute(&database.pool)
        .await?;

        assert!(crate::due_renewals(&database.pool).await?.is_empty());
        assert!(
            crate::due_renewals_for_mode(&database.pool, GatewayAccountMode::Live)
                .await?
                .is_empty()
        );
        let gateway = test_gateway(&account);
        let mut tx = database.pool.begin().await?;
        let state = crate::renewal_attempt_state(
            &mut tx,
            SubscriptionId::new(subscription_id),
            period_start_at,
            None,
        )
        .await?;
        assert!(state.has_blocking_attempt);
        let renewal_outcome = crate::reserve_subscription_renewal_in_transaction(
            &mut tx,
            ChargeRenewal::new(
                BillingScopeId::new(account.billing_scope_id),
                SubscriptionId::new(subscription_id),
                period_start_at,
            ),
            &gateway,
            GatewayAccountMode::Live,
        )
        .await?;
        assert!(matches!(
            renewal_outcome,
            SubscriptionRenewalReservationOutcome::Rejected(
                SubscriptionRenewalReservationRejection::AttemptInProgress
            )
        ));
        tx.rollback().await?;

        // Check recovery admission and entitlement guidance under past_due, and deletion once canceled.
        sqlx::query("UPDATE billing_subscriptions SET status = 'past_due' WHERE id = $1")
            .bind(subscription_id)
            .execute(&database.pool)
            .await?;
        let past_due_entitlement = crate::entitlement(
            &database.pool,
            &syrup_rail::EntitlementQuery::new(
                BillingScopeId::new(account.billing_scope_id),
                SubscriberId::new(subscriber_id),
                PlanKey::new("test_plan")?,
            ),
        )
        .await?;
        assert!(matches!(
            past_due_entitlement,
            syrup_rail::Entitlement::PastDue {
                next_action: syrup_rail::PastDueAction::ConfirmRecoveryPayment,
                ..
            }
        ));
        let mut tx = database.pool.begin().await?;
        let recovery_cmd = RecoverSubscriptionPayment::new(
            SubscriptionPaymentContext::new(
                PaymentAttemptId::new(Uuid::now_v7()),
                BillingScopeId::new(account.billing_scope_id),
                SubscriberId::new(subscriber_id),
                GatewayConfigurationId::new(account.gateway_configuration_id),
                IdempotencyKey::new("idem-recover-fenced")?,
                PaymentToken::new("tok-recover")?,
                BillingContact::new(
                    Some("Test".to_owned()),
                    Some("User".to_owned()),
                    Some("test@example.test".to_owned()),
                )?,
            ),
            PlanKey::new("test_plan")?,
        );
        let recovery_outcome = crate::reserve_subscription_recovery_in_transaction(
            &mut tx,
            &recovery_cmd,
            &gateway,
            GatewayAccountMode::Live,
        )
        .await?;
        assert!(matches!(
            recovery_outcome,
            SubscriptionRecoveryReservationOutcome::Rejected(
                SubscriptionRecoveryReservationRejection::AttemptInProgress
            )
        ));
        tx.rollback().await?;

        sqlx::query(
            "UPDATE billing_subscriptions
             SET status = 'canceled', canceled_at = clock_timestamp(), next_payment_attempt_at = NULL
             WHERE id = $1",
        )
        .bind(subscription_id)
        .execute(&database.pool)
        .await?;
        let mut conn = database.pool.acquire().await?;
        let blockers = crate::billing_deletion_blockers(
            &mut conn,
            DeletionBlockerQuery::new(
                BillingScopeId::new(account.billing_scope_id),
                SubscriberId::new(subscriber_id),
            ),
        )
        .await?;
        assert!(!blockers.active_subscription());
        assert!(blockers.unresolved_payment());

        // Attesting the attempt's own sale clears both deletion and renewal blockers.
        let reason = ExternalReversalReason::new("own sale refunded")?;
        let ExternalReversalAttestationOutcome::Attested { attempt, .. } = attest_external_reversal(
            &database.pool,
            &NoopReversalHost,
            ProcessorChargeId::new(own_charge_id),
            actor,
            ExternalReversalKind::Refund,
            &GatewayTransactionId::new("txn-ren-own")?,
            &reason,
        )
        .await?
        else {
            return Err("expected own-sale attestation".into());
        };
        assert_eq!(attempt.sale_attestation(), AttemptSaleAttestation::Verified);
        let blockers_after = crate::billing_deletion_blockers(
            &mut conn,
            DeletionBlockerQuery::new(
                BillingScopeId::new(account.billing_scope_id),
                SubscriberId::new(subscriber_id),
            ),
        )
        .await?;
        assert!(!blockers_after.unresolved_payment());
        drop(conn);

        sqlx::query(
            "UPDATE billing_subscriptions
             SET status = 'active', canceled_at = NULL,
                 next_payment_attempt_at = next_renewal_at
             WHERE id = $1",
        )
        .bind(subscription_id)
        .execute(&database.pool)
        .await?;
        assert_eq!(crate::due_renewals(&database.pool).await?.len(), 1);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    database.cleanup().await?;
    result
}

#[tokio::test]
async fn attestation_preserves_unnormalized_charge_evidence_and_rejects_normalized_mismatch()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_raw_ev_att").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_a = Uuid::now_v7();
        let attempt_a = Uuid::now_v7();
        let charge_a = Uuid::now_v7();
        let order_a = format!("host-order-{}", attempt_a.simple());
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, review_required_at
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'review_required', 'idem-raw-a',
                'fp-raw-a', 500, 'USD', $5, $6, $7, 'txn-raw-a',
                clock_timestamp(), clock_timestamp()
            )",
        )
        .bind(attempt_a)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(target_a)
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_a)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, gateway_response_text, charge_role, progression_state,
                state_code, external_reversal_required_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-raw-a', 'Sale  approved', 'primary',
                'external_reversal_required', 'processor_charge_external_reversal_required',
                clock_timestamp(), clock_timestamp(), 'host_charge', $6, 500, 'USD'
            )",
        )
        .bind(charge_a)
        .bind(attempt_a)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_a)
        .bind(target_a)
        .execute(&database.pool)
        .await?;

        let actor = ActorId::new(Uuid::now_v7());
        let reason = ExternalReversalReason::new("historical raw text refund")?;
        let ExternalReversalAttestationOutcome::Attested { attempt, .. } =
            attest_external_reversal(
                &database.pool,
                &NoopReversalHost,
                ProcessorChargeId::new(charge_a),
                actor,
                ExternalReversalKind::Refund,
                &GatewayTransactionId::new("txn-raw-a")?,
                &reason,
            )
            .await?
        else {
            return Err("expected attestation of historical raw text charge".into());
        };
        assert_eq!(attempt.sale_attestation(), AttemptSaleAttestation::Verified);
        assert_eq!(
            HostChargePaymentResult::new(attempt)?.decision().outcome,
            HostChargePaymentOutcome::ExternallyReversed {
                code: PaymentResolutionCode::ProcessorChargeExternallyRefunded
            }
        );
        let stored_text: Option<String> = sqlx::query_scalar(
            "SELECT gateway_response_text FROM billing_external_reversal_attestations
             WHERE processor_charge_id = $1",
        )
        .bind(charge_a)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(stored_text.as_deref(), Some("Sale  approved"));

        let mut conn = database.pool.acquire().await?;
        assert_eq!(
            crate::host_charge_ledger_admission(
                &mut conn,
                &crate::HostChargeLedgerAdmissionQuery::new(
                    BillingScopeId::new(account.billing_scope_id),
                    SubscriberId::new(subscriber_id),
                    HostChargeTargetId::new(target_a),
                    crate::HostChargeLedgerAdmissionMode::Reserve {
                        idempotency_key: IdempotencyKey::new("idem-raw-next")?,
                    },
                ),
            )
            .await?,
            crate::HostChargeLedgerAdmission::Safe
        );
        drop(conn);

        // Now verify replay refuses an existing attestation whose stored text differs by whitespace.
        let target_b = Uuid::now_v7();
        let attempt_b = Uuid::now_v7();
        let charge_b = Uuid::now_v7();
        let order_b = format!("host-order-{}", attempt_b.simple());
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, review_required_at
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'review_required', 'idem-raw-b',
                'fp-raw-b', 500, 'USD', $5, $6, $7, 'txn-raw-b',
                clock_timestamp(), clock_timestamp()
            )",
        )
        .bind(attempt_b)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(target_b)
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_b)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, gateway_response_text, charge_role, progression_state,
                state_code, external_reversal_required_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-raw-b', 'Sale  approved', 'primary',
                'external_reversal_required', 'processor_charge_external_reversal_required',
                clock_timestamp(), clock_timestamp(), 'host_charge', $6, 500, 'USD'
            )",
        )
        .bind(charge_b)
        .bind(attempt_b)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_b)
        .bind(target_b)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_external_reversal_attestations (
                processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
                prior_resolution_code, final_resolution_code, gateway_account_id,
                gateway_configuration_id, gateway_order_id, amount_cents, currency,
                gateway_transaction_id, gateway_response_text, attested_at
            ) VALUES (
                $1, $2, $3, 'refund', $4,
                'processor_charge_external_reversal_required',
                'processor_charge_externally_refunded', $5, $6, $7, 500, 'USD',
                'txn-raw-b', 'Sale approved', clock_timestamp()
            )",
        )
        .bind(charge_b)
        .bind(attempt_b)
        .bind(actor.as_uuid())
        .bind(reason.expose())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_b)
        .execute(&database.pool)
        .await?;

        let replay = attest_external_reversal(
            &database.pool,
            &NoopReversalHost,
            ProcessorChargeId::new(charge_b),
            actor,
            ExternalReversalKind::Refund,
            &GatewayTransactionId::new("txn-raw-b")?,
            &reason,
        )
        .await?;
        assert_eq!(replay, ExternalReversalAttestationOutcome::ReplayConflict);
        let status_b: String =
            sqlx::query_scalar("SELECT status FROM billing_payment_attempts WHERE id = $1")
                .bind(attempt_b)
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(status_b, "review_required");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    database.cleanup().await?;
    result
}

#[tokio::test]
async fn audit_returns_own_sale_charge_id_when_later_void_was_not_projected_onto_failed_attempt()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_aud_own").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_id = Uuid::now_v7();
        let attempt_id = Uuid::now_v7();
        let other_charge_id = Uuid::now_v7();
        let own_charge_id = Uuid::now_v7();
        let order_id = format!("host-order-{}", attempt_id.simple());
        let t1 = Utc::now() - Duration::minutes(10);
        let t2 = Utc::now() - Duration::minutes(5);
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, resolved_at, resolution_code
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'failed', 'idem-aud-own',
                'fp-aud-own', 500, 'USD', $5, $6, $7, 'txn-aud-own',
                $8, $8, 'processor_charge_externally_refunded'
            )",
        )
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(target_id)
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_id)
        .bind(t1)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state, state_code,
                externally_reversed_at, observed_at, attempt_kind, host_charge_target_id,
                amount_cents, currency
            ) VALUES
            ($1, $3, $4, $5, $6, 'txn-aud-other', 'additional', 'externally_reversed',
             'processor_charge_external_reversal_required', $8, $8, 'host_charge', $7, 500, 'USD'),
            ($2, $3, $4, $5, $6, 'txn-aud-own', 'primary', 'externally_reversed',
             'processor_charge_external_reversal_required', $9, $8, 'host_charge', $7, 500, 'USD')",
        )
        .bind(other_charge_id)
        .bind(own_charge_id)
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_id)
        .bind(target_id)
        .bind(t1)
        .bind(t2)
        .execute(&database.pool)
        .await?;
        let actor = ActorId::new(Uuid::now_v7());
        let void_reason = ExternalReversalReason::new("own sale voided")?;
        sqlx::query(
            "INSERT INTO billing_external_reversal_attestations (
                processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
                prior_resolution_code, final_resolution_code, gateway_account_id,
                gateway_configuration_id, gateway_order_id, amount_cents, currency,
                gateway_transaction_id, attested_at
            ) VALUES
            ($1, $3, $4, 'refund', 'other sale refund',
             'processor_charge_external_reversal_required',
             'processor_charge_externally_refunded', $5, $6, $7, 500, 'USD',
             'txn-aud-other', $8),
            ($2, $3, $4, 'void', $9,
             'processor_charge_external_reversal_required',
             'processor_charge_externally_voided', $5, $6, $7, 500, 'USD',
             'txn-aud-own', $10)",
        )
        .bind(other_charge_id)
        .bind(own_charge_id)
        .bind(attempt_id)
        .bind(actor.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_id)
        .bind(t1)
        .bind(void_reason.expose())
        .bind(t2)
        .execute(&database.pool)
        .await?;

        let audit_before: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(include_str!(
            "../../../schema/v7/audit_reversal_identities.sql"
        ))
        .fetch_all(&database.pool)
        .await?;
        assert_eq!(
            audit_before,
            vec![(account.billing_scope_id, attempt_id, own_charge_id)]
        );

        let ExternalReversalAttestationOutcome::Replayed { attempt, .. } =
            attest_external_reversal(
                &database.pool,
                &NoopReversalHost,
                ProcessorChargeId::new(own_charge_id),
                actor,
                ExternalReversalKind::Void,
                &GatewayTransactionId::new("txn-aud-own")?,
                &void_reason,
            )
            .await?
        else {
            return Err("expected own-sale void replay".into());
        };
        assert_eq!(
            attempt.state().resolution_code(),
            Some(PaymentResolutionCode::ProcessorChargeExternallyVoided)
        );
        assert_eq!(attempt.sale_attestation(), AttemptSaleAttestation::Verified);
        let audit_after: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(include_str!(
            "../../../schema/v7/audit_reversal_identities.sql"
        ))
        .fetch_all(&database.pool)
        .await?;
        assert!(audit_after.is_empty());

        // A same-sale failed closure whose attestation fails raw stored-evidence verification
        // must still be surfaced by the cutover audit for investigation.
        let mismatch_attempt = Uuid::now_v7();
        let mismatch_charge = Uuid::now_v7();
        let mismatch_order = format!("host-order-{}", mismatch_attempt.simple());
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, resolved_at, resolution_code
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'failed', 'idem-aud-mismatch',
                'fp-aud-mismatch', 500, 'USD', $5, $6, $7, 'txn-aud-mismatch',
                $8, $8, 'processor_charge_externally_refunded'
            )",
        )
        .bind(mismatch_attempt)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(Uuid::now_v7())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&mismatch_order)
        .bind(t1)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, gateway_response_text, charge_role, progression_state,
                state_code, externally_reversed_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-aud-mismatch', 'Sale  approved', 'primary',
                'externally_reversed', 'processor_charge_external_reversal_required',
                $6, $6, 'host_charge', $7, 500, 'USD'
            )",
        )
        .bind(mismatch_charge)
        .bind(mismatch_attempt)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&mismatch_order)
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
                $1, $2, $3, 'refund', 'whitespace mismatch',
                'processor_charge_external_reversal_required',
                'processor_charge_externally_refunded', $4, $5, $6, 500, 'USD',
                'txn-aud-mismatch', 'Sale approved', $7
            )",
        )
        .bind(mismatch_charge)
        .bind(mismatch_attempt)
        .bind(actor.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&mismatch_order)
        .bind(t1)
        .execute(&database.pool)
        .await?;
        let audit_mismatch: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(include_str!(
            "../../../schema/v7/audit_reversal_identities.sql"
        ))
        .fetch_all(&database.pool)
        .await?;
        assert_eq!(
            audit_mismatch,
            vec![(account.billing_scope_id, mismatch_attempt, mismatch_charge)]
        );
        let _ = CurrencyCode::new("USD")?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    database.cleanup().await?;
    result
}
