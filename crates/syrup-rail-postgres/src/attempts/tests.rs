use std::{error::Error, sync::Arc};

use async_trait::async_trait;
use chrono::Duration;

use super::*;
use crate::test_support::{TestDatabase, create_gateway_account};

struct TestOfferStore;

#[async_trait]
impl crate::SubscriptionOfferStore for TestOfferStore {
    async fn lock_current_offer(
        &self,
        connection: &mut sqlx::PgConnection,
        billing_scope_id: BillingScopeId,
        plan_key: &PlanKey,
    ) -> Result<Option<syrup_rail::SubscriptionOffer>, sqlx::Error> {
        let row = sqlx::query_as::<_, (i32, String)>(
            r#"
                SELECT amount_cents, currency FROM host_subscription_offers
                WHERE billing_scope_id = $1 AND plan_key = $2 FOR SHARE
                "#,
        )
        .bind(billing_scope_id.as_uuid())
        .bind(plan_key.as_str())
        .fetch_optional(connection)
        .await?;
        row.map(|(amount, currency)| {
            let currency = CurrencyCode::new(&currency)
                .map_err(|_| sqlx::Error::Protocol("invalid host currency".to_owned()))?;
            let charge = ChargeAmount::new(amount, currency)
                .map_err(|_| sqlx::Error::Protocol("invalid host charge".to_owned()))?;
            Ok(crate::test_support::immediate_offer(
                plan_key.clone(),
                charge,
            ))
        })
        .transpose()
    }
}

struct TestReferenceFactory;

impl syrup_rail::GatewayMutationReferenceFactory for TestReferenceFactory {
    fn for_attempt(
        &self,
        kind: PaymentAttemptKind,
        attempt_id: PaymentAttemptId,
    ) -> GatewayOrderId {
        assert_eq!(kind, PaymentAttemptKind::SubscriptionInitial);
        GatewayOrderId::from_generated_attempt(
            format!("sr_initial_{}", attempt_id.as_uuid().simple()),
            attempt_id,
        )
        .expect("test order ID should be canonical")
    }
}

struct NeverCalledGateway;

#[async_trait]
impl syrup_rail::PaymentGateway for NeverCalledGateway {
    async fn account_mode(
        &self,
    ) -> Result<syrup_rail::GatewayAccountMode, syrup_rail::GatewayError> {
        panic!("reservation must not perform provider I/O")
    }

    async fn sale(
        &self,
        _request: syrup_rail::GatewaySaleRequest,
    ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
        panic!("reservation must not perform provider I/O")
    }

    async fn store_payment_method(
        &self,
        _request: syrup_rail::GatewayStorePaymentMethodRequest,
    ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
        panic!("reservation must not perform provider I/O")
    }

    async fn query_transaction(
        &self,
        _request: syrup_rail::GatewayQueryRequest,
    ) -> Result<Option<syrup_rail::GatewayPaymentOutcome>, syrup_rail::GatewayError> {
        panic!("reservation must not perform provider I/O")
    }

    async fn query_transaction_reports(
        &self,
        _request: syrup_rail::GatewayTransactionReportRequest,
    ) -> Result<Vec<syrup_rail::GatewayTransactionReport>, syrup_rail::GatewayError> {
        panic!("reservation must not perform provider I/O")
    }
}

async fn install_host_offers(database: &TestDatabase) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
            CREATE TABLE host_subscription_offers (
                billing_scope_id uuid NOT NULL,
                plan_key text NOT NULL,
                amount_cents integer NOT NULL,
                currency text NOT NULL,
                PRIMARY KEY (billing_scope_id, plan_key)
            )
            "#,
    )
    .execute(&database.pool)
    .await?;
    Ok(())
}

async fn set_offer(
    database: &TestDatabase,
    scope_id: Uuid,
    plan_key: &str,
    amount_cents: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
            INSERT INTO host_subscription_offers (
                billing_scope_id, plan_key, amount_cents, currency
            ) VALUES ($1, $2, $3, 'USD')
            ON CONFLICT (billing_scope_id, plan_key)
            DO UPDATE SET amount_cents = EXCLUDED.amount_cents
            "#,
    )
    .bind(scope_id)
    .bind(plan_key)
    .bind(amount_cents)
    .execute(&database.pool)
    .await?;
    Ok(())
}

fn resolved_gateway(
    account: crate::test_support::GatewayAccountFixture,
) -> syrup_rail::ResolvedGateway {
    syrup_rail::ResolvedGateway::new(
        BillingScopeId::new(account.billing_scope_id),
        GatewayAccountId::new(account.gateway_account_id),
        GatewayConfigurationId::new(account.gateway_configuration_id),
        syrup_rail::GatewayProviderKey::new("nmi").unwrap(),
        syrup_rail::GatewayLifecycleQueryPolicy::new(
            syrup_rail::GatewayLifecycleCursorKey::new("test_cursor").unwrap(),
            Duration::minutes(1),
            10,
            2,
            2,
            20,
        )
        .unwrap(),
        Arc::new(TestReferenceFactory),
        Arc::new(NeverCalledGateway),
    )
}

fn enrollment_command(
    account: crate::test_support::GatewayAccountFixture,
    subscriber_id: Uuid,
    attempt_id: Uuid,
    idempotency_key: &str,
    expected_charge: syrup_rail::SubscriptionEnrollmentExpectedTerms,
) -> syrup_rail::EnrollSubscription {
    syrup_rail::EnrollSubscription::new(
        syrup_rail::SubscriptionPaymentContext::new(
            PaymentAttemptId::new(attempt_id),
            BillingScopeId::new(account.billing_scope_id),
            SubscriberId::new(subscriber_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            IdempotencyKey::new(idempotency_key).unwrap(),
            syrup_rail::PaymentToken::new("token-secret").unwrap(),
            syrup_rail::BillingContact::new(
                Some("Sensitive".to_owned()),
                Some("Name".to_owned()),
                Some("secret@example.test".to_owned()),
            )
            .unwrap(),
        ),
        expected_charge,
    )
}

fn full_price(
    plan_key: &str,
    amount_cents: i32,
) -> syrup_rail::SubscriptionEnrollmentExpectedTerms {
    syrup_rail::SubscriptionEnrollmentExpectedTerms::full_price(
        crate::test_support::immediate_offer(
            PlanKey::new(plan_key).unwrap(),
            ChargeAmount::new(amount_cents, CurrencyCode::new("USD").unwrap()).unwrap(),
        ),
    )
}

async fn create_discount_code(
    database: &TestDatabase,
    scope_id: Uuid,
    plan_key: &str,
) -> Result<Uuid, sqlx::Error> {
    let code_id = Uuid::now_v7();
    sqlx::query(
        r#"
            INSERT INTO billing_subscription_discount_codes (
                id, billing_scope_id, plan_key, code_normalized, display_code,
                label, status, discount_kind, percent_off_bps, currency,
                duration, duration_months
            ) VALUES (
                $1, $2, $3, 'SAVE20', 'SAVE20', 'Sensitive campaign',
                'active', 'percent_off', 2000, 'USD', 'limited_months', 3
            )
            "#,
    )
    .bind(code_id)
    .bind(scope_id)
    .bind(plan_key)
    .execute(&database.pool)
    .await?;
    Ok(code_id)
}

async fn create_saved_claim(
    database: &TestDatabase,
    scope_id: Uuid,
    subscriber_id: Uuid,
    plan_key: &str,
    code_id: Uuid,
) -> Result<Uuid, sqlx::Error> {
    let claim_id = Uuid::now_v7();
    sqlx::query(
        r#"
            INSERT INTO billing_subscription_discount_claims (
                id, billing_scope_id, subscriber_id, plan_key,
                discount_code_id, code_snapshot, label_snapshot,
                discount_kind, percent_off_bps, currency, duration,
                duration_months, base_amount_cents, discounted_amount_cents,
                status
            ) VALUES (
                $1, $2, $3, $4, $5, 'SAVE20', 'Sensitive campaign',
                'percent_off', 2000, 'USD', 'limited_months', 3,
                1000, 800, 'saved'
            )
            "#,
    )
    .bind(claim_id)
    .bind(scope_id)
    .bind(subscriber_id)
    .bind(plan_key)
    .bind(code_id)
    .execute(&database.pool)
    .await?;
    Ok(claim_id)
}

fn discounted_expected(plan_key: &str) -> syrup_rail::SubscriptionEnrollmentExpectedTerms {
    let currency = CurrencyCode::new("USD").unwrap();
    syrup_rail::SubscriptionEnrollmentExpectedTerms::discounted(
        crate::test_support::immediate_offer(
            PlanKey::new(plan_key).unwrap(),
            ChargeAmount::new(1_000, currency).unwrap(),
        ),
        syrup_rail::SubscriptionDiscountSnapshot::new(
            syrup_rail::SubscriptionDiscountCode::new("SAVE20").unwrap(),
            Some("Sensitive campaign".to_owned()),
            SubscriptionDiscountKind::PercentOffBasisPoints(
                PercentOffBasisPoints::new(2_000).unwrap(),
            ),
            SubscriptionDiscountDuration::LimitedMonths(LimitedDiscountMonths::new(3).unwrap()),
            ChargeAmount::new(1_000, currency).unwrap(),
            ChargeAmount::new(800, currency).unwrap(),
        )
        .unwrap(),
    )
    .unwrap()
}

mod boundaries;
mod enrollment;

#[tokio::test]
async fn unverified_initial_reversal_blocks_fresh_enrollment_and_guides_confirmation()
-> Result<(), Box<dyn Error>> {
    struct NoopReversalHost;

    #[async_trait]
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

    let database = TestDatabase::start("rail_init_fence").await?;
    let result = async {
        install_host_offers(&database).await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        set_offer(&database, account.billing_scope_id, "pro", 1_000).await?;
        let subscriber_id = Uuid::now_v7();
        let gateway = resolved_gateway(account);

        let first_attempt_id = Uuid::now_v7();
        let first_cmd = enrollment_command(
            account,
            subscriber_id,
            first_attempt_id,
            "idem-init-first",
            full_price("pro", 1_000),
        );
        let first_reservation = SubscriptionEnrollmentReservation::from_command(
            &first_cmd,
            &gateway,
            GatewayAccountMode::Live,
        )?;
        let mut tx = database.pool.begin().await?;
        let SubscriptionEnrollmentReservationOutcome::Reserved(_) =
            reserve_subscription_enrollment_in_transaction(
                &mut tx,
                &TestOfferStore,
                &first_reservation,
            )
            .await?
        else {
            return Err("expected initial reservation".into());
        };
        tx.commit().await?;

        let order_id = first_reservation.gateway_order_id().expose().to_owned();
        let other_charge_id = Uuid::now_v7();
        let own_charge_id = Uuid::now_v7();
        let actor = syrup_rail::ActorId::new(Uuid::now_v7());
        // Park the first attempt in an ordinary failed state briefly so we can
        // materialize a real prepared sibling attempt (simulating a pre-upgrade
        // node that reserved while the failed reversal was not yet fenced).
        sqlx::query(
            "UPDATE billing_payment_attempts
             SET status = 'failed', resolved_at = clock_timestamp()
             WHERE id = $1",
        )
        .bind(first_attempt_id)
        .execute(&database.pool)
        .await?;
        let prepared_attempt_id = Uuid::now_v7();
        let prepared_cmd = enrollment_command(
            account,
            subscriber_id,
            prepared_attempt_id,
            "idem-init-prepared",
            full_price("pro", 1_000),
        );
        let prepared_reservation = SubscriptionEnrollmentReservation::from_command(
            &prepared_cmd,
            &gateway,
            GatewayAccountMode::Live,
        )?;
        let mut tx = database.pool.begin().await?;
        let SubscriptionEnrollmentReservationOutcome::Reserved(_) =
            reserve_subscription_enrollment_in_transaction(
                &mut tx,
                &TestOfferStore,
                &prepared_reservation,
            )
            .await?
        else {
            return Err("expected prepared sibling reservation".into());
        };
        tx.commit().await?;

        sqlx::query(
            "UPDATE billing_payment_attempts
             SET status = 'failed', submitted_at = clock_timestamp(),
                 resolved_at = clock_timestamp(),
                 gateway_transaction_id = 'txn-init-own',
                 resolution_code = 'subscription_initial_externally_refunded'
             WHERE id = $1",
        )
        .bind(first_attempt_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state, state_code,
                externally_reversed_at, observed_at, attempt_kind, plan_key,
                amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-init-other', 'additional', 'externally_reversed',
                'processor_charge_external_reversal_required', clock_timestamp(),
                clock_timestamp(), 'subscription_initial', 'pro', 1000, 'USD'
            )",
        )
        .bind(other_charge_id)
        .bind(first_attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_external_reversal_attestations (
                processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
                prior_resolution_code, final_resolution_code, gateway_account_id,
                gateway_configuration_id, gateway_order_id, amount_cents, currency,
                gateway_transaction_id, attested_at
            ) VALUES (
                $1, $2, $3, 'refund', 'other sale refund',
                'processor_charge_external_reversal_required',
                'subscription_initial_externally_refunded', $4, $5, $6, 1000, 'USD',
                'txn-init-other', clock_timestamp()
            )",
        )
        .bind(other_charge_id)
        .bind(first_attempt_id)
        .bind(actor.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_id)
        .execute(&database.pool)
        .await?;

        let entitlement_before = crate::entitlement(
            &database.pool,
            &syrup_rail::EntitlementQuery::new(
                BillingScopeId::new(account.billing_scope_id),
                SubscriberId::new(subscriber_id),
                PlanKey::new("pro")?,
            ),
        )
        .await?;
        assert!(matches!(
            entitlement_before,
            syrup_rail::Entitlement::Missing {
                next_action: syrup_rail::MissingSubscriptionAction::ConfirmInitialPayment,
                ..
            }
        ));

        let fresh_cmd = enrollment_command(
            account,
            subscriber_id,
            Uuid::now_v7(),
            "idem-init-fresh",
            full_price("pro", 1_000),
        );
        let fresh_reservation = SubscriptionEnrollmentReservation::from_command(
            &fresh_cmd,
            &gateway,
            GatewayAccountMode::Live,
        )?;
        let mut tx = database.pool.begin().await?;
        let blocked = reserve_subscription_enrollment_in_transaction(
            &mut tx,
            &TestOfferStore,
            &fresh_reservation,
        )
        .await?;
        tx.rollback().await?;
        assert!(matches!(
            blocked,
            SubscriptionEnrollmentReservationOutcome::Rejected(
                SubscriptionEnrollmentReservationRejection::AttemptInProgress
            )
        ));

        let mut tx = database.pool.begin().await?;
        let prepared_replay = reserve_subscription_enrollment_in_transaction(
            &mut tx,
            &TestOfferStore,
            &prepared_reservation,
        )
        .await?;
        tx.rollback().await?;
        assert!(matches!(
            prepared_replay,
            SubscriptionEnrollmentReservationOutcome::Rejected(
                SubscriptionEnrollmentReservationRejection::AttemptInProgress
            )
        ));

        let mut tx = database.pool.begin().await?;
        let blocked_admission = admit_subscription_enrollment_submission_in_transaction(
            &mut tx,
            &TestOfferStore,
            &prepared_reservation,
        )
        .await?;
        tx.commit().await?;
        assert!(matches!(
            blocked_admission,
            SubscriptionEnrollmentSubmissionOutcome::Rejected {
                ref attempt,
                reason: SubscriptionEnrollmentSubmissionRejection::BillingStateChanged,
            } if attempt.identity().attempt_id().as_uuid() == &prepared_attempt_id
                && attempt.status() == PaymentAttemptStatus::Failed
        ));

        // Attesting the original sale clears both the entitlement guidance and admission blocker.
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state, state_code,
                external_reversal_required_at, observed_at, attempt_kind, plan_key,
                amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-init-own', 'primary', 'external_reversal_required',
                'processor_charge_external_reversal_required', clock_timestamp(),
                clock_timestamp(), 'subscription_initial', 'pro', 1000, 'USD'
            )",
        )
        .bind(own_charge_id)
        .bind(first_attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_id)
        .execute(&database.pool)
        .await?;
        let reason = syrup_rail::ExternalReversalReason::new("own initial sale refunded")?;
        crate::attest_external_reversal(
            &database.pool,
            &NoopReversalHost,
            syrup_rail::ProcessorChargeId::new(own_charge_id),
            actor,
            syrup_rail::ExternalReversalKind::Refund,
            &GatewayTransactionId::new("txn-init-own")?,
            &reason,
        )
        .await?;

        let entitlement_after = crate::entitlement(
            &database.pool,
            &syrup_rail::EntitlementQuery::new(
                BillingScopeId::new(account.billing_scope_id),
                SubscriberId::new(subscriber_id),
                PlanKey::new("pro")?,
            ),
        )
        .await?;
        assert!(matches!(
            entitlement_after,
            syrup_rail::Entitlement::Missing {
                next_action: syrup_rail::MissingSubscriptionAction::StartSubscription,
                ..
            }
        ));

        let mut tx = database.pool.begin().await?;
        let allowed = reserve_subscription_enrollment_in_transaction(
            &mut tx,
            &TestOfferStore,
            &fresh_reservation,
        )
        .await?;
        tx.rollback().await?;
        assert!(matches!(
            allowed,
            SubscriptionEnrollmentReservationOutcome::Reserved(..)
        ));
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}
