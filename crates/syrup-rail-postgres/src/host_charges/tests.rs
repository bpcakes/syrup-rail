use std::error::Error;

use uuid::Uuid;

use super::*;
use crate::test_support::{TestDatabase, create_gateway_account};

#[tokio::test]
async fn admission_distinguishes_safe_contender_and_unsafe_modes() -> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_host_admit").await?;
    let result = async {
        let gateway = create_gateway_account(&database.pool, "test_gateway").await?;
        let subscriber_id = SubscriberId::new(Uuid::now_v7());
        let target_id = HostChargeTargetId::new(Uuid::now_v7());
        let idempotency_key = IdempotencyKey::new("host-charge-test")?;

        let mut connection = database.pool.acquire().await?;
        let reserve = HostChargeLedgerAdmissionQuery::new(
            BillingScopeId::new(gateway.billing_scope_id),
            subscriber_id,
            target_id,
            HostChargeLedgerAdmissionMode::Reserve {
                idempotency_key: idempotency_key.clone(),
            },
        );
        assert_eq!(
            host_charge_ledger_admission(&mut connection, &reserve).await?,
            HostChargeLedgerAdmission::Safe
        );

        let attempt_id = PaymentAttemptId::new(Uuid::now_v7());
        sqlx::query(
            r#"
            INSERT INTO billing_payment_attempts (
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id,
                required_gateway_account_mode
            ) VALUES (
                $1, $2, $3, $4, 'host_charge', 'pending', $5, $6,
                100, 'USD', $7, $8, 'host-charge-test-order', 'live'
            )
            "#,
        )
        .bind(attempt_id.as_uuid())
        .bind(gateway.billing_scope_id)
        .bind(subscriber_id.as_uuid())
        .bind(target_id.as_uuid())
        .bind(idempotency_key.expose())
        .bind(format!("host_charge:{}:100:USD", target_id.as_uuid()))
        .bind(gateway.gateway_account_id)
        .bind(gateway.gateway_configuration_id)
        .execute(&mut *connection)
        .await?;

        assert_eq!(
            host_charge_ledger_admission(&mut connection, &reserve).await?,
            HostChargeLedgerAdmission::IdempotentContender
        );
        let submit = HostChargeLedgerAdmissionQuery::new(
            BillingScopeId::new(gateway.billing_scope_id),
            subscriber_id,
            target_id,
            HostChargeLedgerAdmissionMode::Submit { attempt_id },
        );
        assert_eq!(
            host_charge_ledger_admission(&mut connection, &submit).await?,
            HostChargeLedgerAdmission::Safe
        );
        let release = HostChargeLedgerAdmissionQuery::new(
            BillingScopeId::new(gateway.billing_scope_id),
            subscriber_id,
            target_id,
            HostChargeLedgerAdmissionMode::Release,
        );
        assert_eq!(
            host_charge_ledger_admission(&mut connection, &release).await?,
            HostChargeLedgerAdmission::Unsafe
        );
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn rejected_reservation_rolls_back_provisional_host_target_claim()
-> Result<(), Box<dyn Error>> {
    struct ClaimingTargets {
        charge: ChargeAmount,
    }

    #[async_trait]
    impl HostChargeTargetStore for ClaimingTargets {
        async fn preflight_target(
            &self,
            _connection: &mut PgConnection,
            reservation: &HostChargeTargetReservation,
        ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
            Ok(HostChargeReservationDecision::Reserved(
                HostChargeTargetSnapshot::new(reservation.target_id(), self.charge),
            ))
        }

        async fn reserve_target(
            &self,
            connection: &mut PgConnection,
            reservation: &HostChargeTargetReservation,
        ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
            sqlx::query("UPDATE host_claim_targets SET status = 'reserved' WHERE id = $1")
                .bind(reservation.target_id().as_uuid())
                .execute(connection)
                .await
                .map_err(HostChargeTargetError::new)?;
            Ok(HostChargeReservationDecision::Reserved(
                HostChargeTargetSnapshot::new(reservation.target_id(), self.charge),
            ))
        }

        async fn ensure_submission_admitted(
            &self,
            _connection: &mut PgConnection,
            _admission: &HostChargeSubmissionAdmission,
        ) -> Result<HostChargeSubmissionDecision, HostChargeTargetError> {
            unreachable!("submission admission is not reached")
        }

        async fn apply_transition(
            &self,
            _connection: &mut PgConnection,
            _transition: HostChargeTargetTransition,
        ) -> Result<HostChargeTargetTransitionOutcome, HostChargeTargetError> {
            unreachable!("target transition is not reached")
        }
    }

    struct OrderFactory;

    impl syrup_rail::GatewayMutationReferenceFactory for OrderFactory {
        fn for_attempt(
            &self,
            _kind: PaymentAttemptKind,
            attempt_id: PaymentAttemptId,
        ) -> syrup_rail::GatewayOrderId {
            syrup_rail::GatewayOrderId::from_generated_attempt(
                format!("sr_host_{}", attempt_id.as_uuid().simple()),
                attempt_id,
            )
            .expect("canonical order")
        }
    }

    struct DummyGateway;

    #[async_trait]
    impl syrup_rail::PaymentGateway for DummyGateway {
        async fn account_mode(&self) -> Result<GatewayAccountMode, syrup_rail::GatewayError> {
            unreachable!()
        }

        async fn sale(
            &self,
            _request: syrup_rail::GatewaySaleRequest,
        ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
            unreachable!()
        }

        async fn store_payment_method(
            &self,
            _request: syrup_rail::GatewayStorePaymentMethodRequest,
        ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
            unreachable!()
        }

        async fn query_transaction(
            &self,
            _request: syrup_rail::GatewayQueryRequest,
        ) -> Result<Option<syrup_rail::GatewayPaymentOutcome>, syrup_rail::GatewayError> {
            unreachable!()
        }

        async fn query_transaction_reports(
            &self,
            _request: syrup_rail::GatewayTransactionReportRequest,
        ) -> Result<Vec<syrup_rail::GatewayTransactionReport>, syrup_rail::GatewayError> {
            unreachable!()
        }
    }

    let database = TestDatabase::start("rail_host_rb").await?;
    let result = async {
        sqlx::query("CREATE TABLE host_claim_targets (id uuid PRIMARY KEY, status text NOT NULL)")
            .execute(&database.pool)
            .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let scope = BillingScopeId::new(account.billing_scope_id);
        let subscriber = SubscriberId::new(Uuid::now_v7());
        let target_id = HostChargeTargetId::new(Uuid::now_v7());
        sqlx::query("INSERT INTO host_claim_targets (id, status) VALUES ($1, 'retryable')")
            .bind(target_id.as_uuid())
            .execute(&database.pool)
            .await?;

        // Seed an unverified historical failed reversal on the same target.
        let prior_attempt = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, resolved_at, resolution_code
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'failed', 'idem-prior-unverified',
                'fp-prior', 500, 'USD', $5, $6, 'order-prior-unverified', 'txn-prior-own',
                clock_timestamp(), clock_timestamp(), 'processor_charge_externally_refunded'
            )",
        )
        .bind(prior_attempt)
        .bind(account.billing_scope_id)
        .bind(subscriber.as_uuid())
        .bind(target_id.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .execute(&database.pool)
        .await?;

        let gateway = syrup_rail::ResolvedGateway::new(
            scope,
            syrup_rail::GatewayAccountId::new(account.gateway_account_id),
            syrup_rail::GatewayConfigurationId::new(account.gateway_configuration_id),
            syrup_rail::GatewayProviderKey::new("nmi")?,
            syrup_rail::GatewayLifecycleQueryPolicy::new(
                syrup_rail::GatewayLifecycleCursorKey::new("cursor")?,
                chrono::Duration::minutes(1),
                10,
                2,
                2,
                20,
            )?,
            std::sync::Arc::new(OrderFactory),
            std::sync::Arc::new(DummyGateway),
        );
        let usd = syrup_rail::CurrencyCode::new("USD")?;
        let charge_500 = ChargeAmount::new(500, usd)?;
        let command = ChargeHostTarget::new(
            scope,
            subscriber,
            target_id,
            syrup_rail::GatewayConfigurationId::new(account.gateway_configuration_id),
            syrup_rail::PaymentToken::new("tok-rb")?,
            IdempotencyKey::new("idem-new-rb")?,
            None,
        );
        let reservation = HostChargeReservation::from_command(
            &command,
            HostChargeTargetSnapshot::new(target_id, charge_500),
            &gateway,
            PaymentAttemptId::new(Uuid::now_v7()),
            GatewayAccountMode::Live,
        )?;

        let mut tx = database.pool.begin().await?;
        let outcome = reserve_host_charge_in_transaction(
            &mut tx,
            &ClaimingTargets { charge: charge_500 },
            &reservation,
        )
        .await?;
        tx.commit().await?;
        assert!(matches!(
            outcome,
            HostChargeReservationOutcome::Rejected {
                reason: HostChargeTargetRejection::LedgerUnsafe
            }
        ));
        let status: String =
            sqlx::query_scalar("SELECT status FROM host_claim_targets WHERE id = $1")
                .bind(target_id.as_uuid())
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(status, "retryable");

        // Also verify ChargeChanged rolls back the target claim.
        let mut tx = database.pool.begin().await?;
        let changed = reserve_host_charge_in_transaction(
            &mut tx,
            &ClaimingTargets {
                charge: ChargeAmount::new(700, usd)?,
            },
            &reservation,
        )
        .await?;
        tx.commit().await?;
        assert!(matches!(
            changed,
            HostChargeReservationOutcome::Rejected {
                reason: HostChargeTargetRejection::ChargeChanged
            }
        ));
        let status_after: String =
            sqlx::query_scalar("SELECT status FROM host_claim_targets WHERE id = $1")
                .bind(target_id.as_uuid())
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(status_after, "retryable");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}

#[tokio::test]
async fn unverified_sibling_reversal_overrides_contender_and_skips_prepared_release()
-> Result<(), Box<dyn Error>> {
    struct ContenderTargets {
        charge: ChargeAmount,
    }

    #[async_trait]
    impl HostChargeTargetStore for ContenderTargets {
        async fn preflight_target(
            &self,
            _connection: &mut PgConnection,
            reservation: &HostChargeTargetReservation,
        ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
            Ok(HostChargeReservationDecision::IdempotentContender(
                HostChargeTargetSnapshot::new(reservation.target_id(), self.charge),
            ))
        }

        async fn reserve_target(
            &self,
            _connection: &mut PgConnection,
            reservation: &HostChargeTargetReservation,
        ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
            Ok(HostChargeReservationDecision::IdempotentContender(
                HostChargeTargetSnapshot::new(reservation.target_id(), self.charge),
            ))
        }

        async fn ensure_submission_admitted(
            &self,
            _connection: &mut PgConnection,
            _admission: &HostChargeSubmissionAdmission,
        ) -> Result<HostChargeSubmissionDecision, HostChargeTargetError> {
            unreachable!("submission admission is not reached")
        }

        async fn apply_transition(
            &self,
            connection: &mut PgConnection,
            transition: HostChargeTargetTransition,
        ) -> Result<HostChargeTargetTransitionOutcome, HostChargeTargetError> {
            sqlx::query("UPDATE host_contender_targets SET status = 'released' WHERE id = $1")
                .bind(transition.target_id().as_uuid())
                .execute(connection)
                .await
                .map_err(HostChargeTargetError::new)?;
            Ok(HostChargeTargetTransitionOutcome::Applied)
        }
    }

    struct OrderFactory;

    impl syrup_rail::GatewayMutationReferenceFactory for OrderFactory {
        fn for_attempt(
            &self,
            _kind: PaymentAttemptKind,
            attempt_id: PaymentAttemptId,
        ) -> syrup_rail::GatewayOrderId {
            syrup_rail::GatewayOrderId::from_generated_attempt(
                format!("sr_host_{}", attempt_id.as_uuid().simple()),
                attempt_id,
            )
            .expect("canonical order")
        }
    }

    struct DummyGateway;

    #[async_trait]
    impl syrup_rail::PaymentGateway for DummyGateway {
        async fn account_mode(&self) -> Result<GatewayAccountMode, syrup_rail::GatewayError> {
            unreachable!()
        }

        async fn sale(
            &self,
            _request: syrup_rail::GatewaySaleRequest,
        ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
            unreachable!()
        }

        async fn store_payment_method(
            &self,
            _request: syrup_rail::GatewayStorePaymentMethodRequest,
        ) -> Result<syrup_rail::GatewayPaymentOutcome, syrup_rail::GatewayMutationError> {
            unreachable!()
        }

        async fn query_transaction(
            &self,
            _request: syrup_rail::GatewayQueryRequest,
        ) -> Result<Option<syrup_rail::GatewayPaymentOutcome>, syrup_rail::GatewayError> {
            unreachable!()
        }

        async fn query_transaction_reports(
            &self,
            _request: syrup_rail::GatewayTransactionReportRequest,
        ) -> Result<Vec<syrup_rail::GatewayTransactionReport>, syrup_rail::GatewayError> {
            unreachable!()
        }
    }

    let database = TestDatabase::start("rail_host_cont").await?;
    let result = async {
        sqlx::query(
            "CREATE TABLE host_contender_targets (id uuid PRIMARY KEY, status text NOT NULL)",
        )
        .execute(&database.pool)
        .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let scope = BillingScopeId::new(account.billing_scope_id);
        let subscriber = SubscriberId::new(Uuid::now_v7());
        let target_id = HostChargeTargetId::new(Uuid::now_v7());
        sqlx::query("INSERT INTO host_contender_targets (id, status) VALUES ($1, 'reserved')")
            .bind(target_id.as_uuid())
            .execute(&database.pool)
            .await?;

        let gateway = syrup_rail::ResolvedGateway::new(
            scope,
            syrup_rail::GatewayAccountId::new(account.gateway_account_id),
            syrup_rail::GatewayConfigurationId::new(account.gateway_configuration_id),
            syrup_rail::GatewayProviderKey::new("nmi")?,
            syrup_rail::GatewayLifecycleQueryPolicy::new(
                syrup_rail::GatewayLifecycleCursorKey::new("cursor")?,
                chrono::Duration::minutes(1),
                10,
                2,
                2,
                20,
            )?,
            std::sync::Arc::new(OrderFactory),
            std::sync::Arc::new(DummyGateway),
        );
        let usd = syrup_rail::CurrencyCode::new("USD")?;
        let charge_500 = ChargeAmount::new(500, usd)?;
        let prepared_key = IdempotencyKey::new("idem-prepared-contender")?;
        let command = ChargeHostTarget::new(
            scope,
            subscriber,
            target_id,
            syrup_rail::GatewayConfigurationId::new(account.gateway_configuration_id),
            syrup_rail::PaymentToken::new("tok-contender")?,
            prepared_key.clone(),
            None,
        );
        let prepared_id = PaymentAttemptId::new(Uuid::now_v7());
        let reservation = HostChargeReservation::from_command(
            &command,
            HostChargeTargetSnapshot::new(target_id, charge_500),
            &gateway,
            prepared_id,
            GatewayAccountMode::Live,
        )?;

        // Seed both an unverified failed sibling and a pre-existing prepared contender on the target.
        let sibling_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, resolved_at, resolution_code
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'failed', 'idem-older-unverified',
                $5, 500, 'USD', $6, $7, 'order-older-unverified', 'txn-older-own',
                clock_timestamp(), clock_timestamp(), 'processor_charge_externally_refunded'
            )",
        )
        .bind(sibling_id)
        .bind(account.billing_scope_id)
        .bind(subscriber.as_uuid())
        .bind(target_id.as_uuid())
        .bind(reservation.request().fingerprint().expose())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'pending', $5,
                $6, 500, 'USD', $7, $8, $9
            )",
        )
        .bind(prepared_id.as_uuid())
        .bind(account.billing_scope_id)
        .bind(subscriber.as_uuid())
        .bind(target_id.as_uuid())
        .bind(prepared_key.expose())
        .bind(reservation.request().fingerprint().expose())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(reservation.request().gateway_order_id().expose())
        .execute(&database.pool)
        .await?;

        let mut conn = database.pool.acquire().await?;
        assert_eq!(
            host_charge_ledger_admission(
                &mut conn,
                &HostChargeLedgerAdmissionQuery::new(
                    scope,
                    subscriber,
                    target_id,
                    HostChargeLedgerAdmissionMode::Reserve {
                        idempotency_key: prepared_key,
                    },
                ),
            )
            .await?,
            HostChargeLedgerAdmission::Unsafe
        );
        drop(conn);

        let targets = ContenderTargets { charge: charge_500 };
        let mut tx = database.pool.begin().await?;
        let contender_outcome =
            reserve_host_charge_in_transaction(&mut tx, &targets, &reservation).await?;
        tx.rollback().await?;
        assert!(matches!(
            contender_outcome,
            HostChargeReservationOutcome::Rejected {
                reason: HostChargeTargetRejection::LedgerUnsafe
            }
        ));

        // Foreground pre-submission stop retires the prepared attempt without releasing the target.
        let resolved = crate::host_charge_application::resolve_host_charge_before_submission(
            &database.pool,
            &targets,
            &reservation,
            &syrup_rail::GatewayProviderKey::new("nmi")?,
            syrup_rail::GatewayDiagnostic::new("NMI account mutation cooldown is active."),
            syrup_rail::PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission,
            crate::host_charge_application::HostChargeBeforeSubmissionResolution::prepared(),
        )
        .await?;
        assert_eq!(
            resolved.attempt().state().resolution_code(),
            Some(syrup_rail::PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission)
        );
        let target_state: String =
            sqlx::query_scalar("SELECT status FROM host_contender_targets WHERE id = $1")
                .bind(target_id.as_uuid())
                .fetch_one(&database.pool)
                .await?;
        assert_eq!(target_state, "reserved");
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup
}
