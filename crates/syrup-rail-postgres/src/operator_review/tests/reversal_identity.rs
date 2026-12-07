use super::*;

#[derive(Default)]
struct ReversalTargetHost;

#[async_trait]
impl ExternalReversalHostStore for ReversalTargetHost {
    async fn lock_target(
        &self,
        connection: &mut PgConnection,
        target: ExternalReversalHostChargeRelease,
    ) -> Result<(), ExternalReversalHostStoreError> {
        sqlx::query(
            "SELECT id FROM host_targets
             WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 FOR UPDATE",
        )
        .bind(target.target_id().as_uuid())
        .bind(target.billing_scope_id().as_uuid())
        .bind(target.subscriber_id().as_uuid())
        .execute(connection)
        .await
        .map_err(ExternalReversalHostStoreError::new)?;
        Ok(())
    }

    async fn release(
        &self,
        connection: &mut PgConnection,
        release: ExternalReversalHostChargeRelease,
    ) -> Result<ExternalReversalHostTransitionOutcome, ExternalReversalHostStoreError> {
        let changed = sqlx::query(
            "UPDATE host_targets SET released = true
             WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 AND NOT released",
        )
        .bind(release.target_id().as_uuid())
        .bind(release.billing_scope_id().as_uuid())
        .bind(release.subscriber_id().as_uuid())
        .execute(connection)
        .await
        .map_err(ExternalReversalHostStoreError::new)?
        .rows_affected()
            == 1;
        Ok(if changed {
            ExternalReversalHostTransitionOutcome::Changed
        } else {
            ExternalReversalHostTransitionOutcome::Unchanged
        })
    }
}

struct LenientHostTargets {
    snapshot: syrup_rail::HostChargeTargetSnapshot,
}

#[async_trait]
impl crate::HostChargeTargetStore for LenientHostTargets {
    async fn preflight_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &crate::HostChargeTargetReservation,
    ) -> Result<crate::HostChargeReservationDecision, crate::HostChargeTargetError> {
        Ok(crate::HostChargeReservationDecision::Reserved(
            self.snapshot,
        ))
    }

    async fn reserve_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &crate::HostChargeTargetReservation,
    ) -> Result<crate::HostChargeReservationDecision, crate::HostChargeTargetError> {
        Ok(crate::HostChargeReservationDecision::Reserved(
            self.snapshot,
        ))
    }

    async fn ensure_submission_admitted(
        &self,
        _connection: &mut PgConnection,
        _admission: &crate::HostChargeSubmissionAdmission,
    ) -> Result<crate::HostChargeSubmissionDecision, crate::HostChargeTargetError> {
        Ok(crate::HostChargeSubmissionDecision::Admitted(self.snapshot))
    }

    async fn apply_transition(
        &self,
        _connection: &mut PgConnection,
        _transition: syrup_rail::HostChargeTargetTransition,
    ) -> Result<syrup_rail::HostChargeTargetTransitionOutcome, crate::HostChargeTargetError> {
        Ok(syrup_rail::HostChargeTargetTransitionOutcome::Applied)
    }
}

#[tokio::test]
async fn mismatched_reversal_blocks_host_target_and_settles_with_recorded_sales_own_kind_and_time()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_op_mismatch").await?;
    let result = async {
        sqlx::query(
            "CREATE TABLE host_targets (
                id uuid PRIMARY KEY, billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL, released boolean NOT NULL DEFAULT false
            )",
        )
        .execute(&database.pool)
        .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let scope = BillingScopeId::new(account.billing_scope_id);
        let subscriber = SubscriberId::new(Uuid::now_v7());
        let target = HostChargeTargetId::new(Uuid::now_v7());
        let attempt_id = Uuid::now_v7();
        let other_charge_id = Uuid::now_v7();
        let own_charge_id = Uuid::now_v7();
        let order_id = format!("host-order-{}", attempt_id.simple());
        sqlx::query(
            "INSERT INTO host_targets (id, billing_scope_id, subscriber_id) VALUES ($1, $2, $3)",
        )
        .bind(target.as_uuid())
        .bind(account.billing_scope_id)
        .bind(subscriber.as_uuid())
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, review_required_at
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'review_required', 'idem-mismatch',
                $8, 500, 'USD', $5, $6, $7, 'txn-original',
                clock_timestamp(), clock_timestamp()
            )",
        )
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(subscriber.as_uuid())
        .bind(target.as_uuid())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_id)
        .bind(format!("host_charge:{}:500:USD", target.as_uuid()))
        .execute(&database.pool)
        .await?;

        // Retain only the other sale B so raw v7 charge checks see every retained charge reversed.
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state,
                external_reversal_required_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-other', 'primary', 'external_reversal_required',
                clock_timestamp(), clock_timestamp(), 'host_charge', $6, 500, 'USD'
            )",
        )
        .bind(other_charge_id)
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_id)
        .bind(target.as_uuid())
        .execute(&database.pool)
        .await?;

        let host = ReversalTargetHost;
        let actor = ActorId::new(Uuid::now_v7());
        let refund_reason = ExternalReversalReason::new("refunded other sale")?;
        let ExternalReversalAttestationOutcome::Attested {
            attestation: other_attestation,
            ..
        } = attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(other_charge_id),
            actor,
            ExternalReversalKind::Refund,
            &GatewayTransactionId::new("txn-other")?,
            &refund_reason,
        )
        .await?
        else {
            return Err("expected attestation for other sale".into());
        };
        let earlier_at = other_attestation.attested_at() - chrono::Duration::minutes(5);
        sqlx::query(
            "UPDATE billing_payment_attempts
             SET status = 'failed', resolution_code = 'processor_charge_externally_refunded',
                 resolved_at = $2
             WHERE id = $1",
        )
        .bind(attempt_id)
        .bind(earlier_at)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "UPDATE billing_processor_charges
             SET state_code = 'processor_charge_externally_refunded'
             WHERE id = $1",
        )
        .bind(other_charge_id)
        .execute(&database.pool)
        .await?;

        sqlx::raw_sql(include_str!(
            "../../../schema/v7/repair_terminal_charge_queue.sql"
        ))
        .execute(&database.pool)
        .await?;

        // Repairing B's state_code must NOT make the target releasable or chargeable while A is unresolved.
        let mut conn = database.pool.acquire().await?;
        for (mode, expected) in [
            (
                crate::HostChargeLedgerAdmissionMode::Release,
                crate::HostChargeLedgerAdmission::Unsafe,
            ),
            (
                crate::HostChargeLedgerAdmissionMode::Reserve {
                    idempotency_key: syrup_rail::IdempotencyKey::new("idem-new-charge")?,
                },
                crate::HostChargeLedgerAdmission::Unsafe,
            ),
            (
                crate::HostChargeLedgerAdmissionMode::Reserve {
                    idempotency_key: syrup_rail::IdempotencyKey::new("idem-mismatch")?,
                },
                crate::HostChargeLedgerAdmission::IdempotentContender,
            ),
        ] {
            let decision = crate::host_charge_ledger_admission(
                &mut conn,
                &crate::HostChargeLedgerAdmissionQuery::new(scope, subscriber, target, mode),
            )
            .await?;
            assert_eq!(decision, expected);
        }
        drop(conn);

        assert!(matches!(
            attest_external_reversal(
                &database.pool,
                &host,
                ProcessorChargeId::new(other_charge_id),
                actor,
                ExternalReversalKind::Refund,
                &GatewayTransactionId::new("txn-other")?,
                &refund_reason,
            )
            .await?,
            ExternalReversalAttestationOutcome::Replayed { .. }
        ));
        let released: bool = sqlx::query_scalar("SELECT released FROM host_targets WHERE id = $1")
            .bind(target.as_uuid())
            .fetch_one(&database.pool)
            .await?;
        assert!(!released);

        let snapshot = syrup_rail::HostChargeTargetSnapshot::new(
            target,
            syrup_rail::ChargeAmount::new(500, CurrencyCode::new("USD")?)?,
        );
        let lenient = LenientHostTargets { snapshot };
        let new_command = syrup_rail::ChargeHostTarget::new(
            scope,
            subscriber,
            target,
            syrup_rail::GatewayConfigurationId::new(account.gateway_configuration_id),
            syrup_rail::PaymentToken::new("tok_second_charge")?,
            syrup_rail::IdempotencyKey::new("idem-new-charge")?,
            None,
        );
        let mut tx = database.pool.begin().await?;
        assert_eq!(
            crate::preflight_host_charge_in_transaction(
                &mut tx,
                &lenient,
                &new_command,
                syrup_rail::GatewayAccountMode::Live,
            )
            .await?,
            crate::HostChargePreflightOutcome::Rejected {
                reason: syrup_rail::HostChargeTargetRejection::LedgerUnsafe,
            }
        );
        let ambiguous = crate::find_payment_attempt_by_id_in_transaction(
            &mut tx,
            scope,
            PaymentAttemptId::new(attempt_id),
        )
        .await?
        .ok_or("missing attempt")?;
        tx.rollback().await?;
        assert_eq!(
            syrup_rail::HostChargePaymentResult::new(ambiguous)?
                .decision()
                .outcome,
            syrup_rail::HostChargePaymentOutcome::ConfirmationPending
        );

        // Now observe the recorded transaction A and attest it as VOIDED (different kind and later time than B).
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state,
                external_reversal_required_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-original', 'additional', 'external_reversal_required',
                clock_timestamp(), clock_timestamp(), 'host_charge', $6, 500, 'USD'
            )",
        )
        .bind(own_charge_id)
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_id)
        .bind(target.as_uuid())
        .execute(&database.pool)
        .await?;
        let void_reason = ExternalReversalReason::new("voided recorded sale")?;
        let ExternalReversalAttestationOutcome::Attested {
            attempt: settled,
            attestation: own_attestation,
        } = attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(own_charge_id),
            actor,
            ExternalReversalKind::Void,
            &GatewayTransactionId::new("txn-original")?,
            &void_reason,
        )
        .await?
        else {
            return Err("expected void attestation for original sale".into());
        };
        assert_eq!(
            settled.sale_attestation(),
            syrup_rail::AttemptSaleAttestation::Verified
        );
        assert_eq!(
            settled.state().resolution_code(),
            Some(PaymentResolutionCode::ProcessorChargeExternallyVoided)
        );
        assert_eq!(
            settled.state().timestamps().resolved_at(),
            Some(own_attestation.attested_at())
        );
        assert_ne!(settled.state().timestamps().resolved_at(), Some(earlier_at));
        assert_eq!(
            syrup_rail::HostChargePaymentResult::new(settled)?
                .decision()
                .outcome,
            syrup_rail::HostChargePaymentOutcome::ExternallyReversed {
                code: PaymentResolutionCode::ProcessorChargeExternallyVoided,
            }
        );
        let released_after: bool =
            sqlx::query_scalar("SELECT released FROM host_targets WHERE id = $1")
                .bind(target.as_uuid())
                .fetch_one(&database.pool)
                .await?;
        assert!(released_after);

        let mut conn = database.pool.acquire().await?;
        assert_eq!(
            crate::host_charge_ledger_admission(
                &mut conn,
                &crate::HostChargeLedgerAdmissionQuery::new(
                    scope,
                    subscriber,
                    target,
                    crate::HostChargeLedgerAdmissionMode::Reserve {
                        idempotency_key: syrup_rail::IdempotencyKey::new("idem-new-charge")?,
                    },
                ),
            )
            .await?,
            crate::HostChargeLedgerAdmission::Safe
        );
        drop(conn);

        // Replaying B's refund attestation must not overwrite A's void code or A's timestamp.
        let ExternalReversalAttestationOutcome::Replayed {
            attempt: after_other_replay,
            ..
        } = attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(other_charge_id),
            actor,
            ExternalReversalKind::Refund,
            &GatewayTransactionId::new("txn-other")?,
            &refund_reason,
        )
        .await?
        else {
            return Err("expected replay of other sale".into());
        };
        assert_eq!(
            after_other_replay.state().resolution_code(),
            Some(PaymentResolutionCode::ProcessorChargeExternallyVoided)
        );
        assert_eq!(
            after_other_replay.state().timestamps().resolved_at(),
            Some(own_attestation.attested_at())
        );

        let audit_after: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(include_str!(
            "../../../schema/v7/audit_reversal_identities.sql"
        ))
        .fetch_all(&database.pool)
        .await?;
        assert!(audit_after.is_empty());
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    database.cleanup().await?;
    result
}

#[tokio::test]
async fn mismatched_attestation_source_evidence_cannot_hide_review_or_report_verified_reversal()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_op_ev_chk").await?;
    let result = async {
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_id = Uuid::now_v7();
        let attempt_id = Uuid::now_v7();
        let charge_id = Uuid::now_v7();
        let order_id = format!("host-order-{}", attempt_id.simple());
        sqlx::query(
            "INSERT INTO billing_payment_attempts (
                required_gateway_account_mode, id, billing_scope_id, subscriber_id,
                host_charge_target_id, attempt_kind, status, idempotency_key,
                request_fingerprint, amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, gateway_transaction_id,
                submitted_at, resolved_at, resolution_code
            ) VALUES (
                'live', $1, $2, $3, $4, 'host_charge', 'failed', 'idem-corrupt-att',
                'fp-corrupt-att', 500, 'USD', $5, $6, $7, 'txn-corrupt-att',
                clock_timestamp(), clock_timestamp(), 'processor_charge_externally_refunded'
            )",
        )
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(target_id)
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_id)
        .execute(&database.pool)
        .await?;
        sqlx::query(
            "INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id, gateway_order_id,
                gateway_transaction_id, charge_role, progression_state,
                external_reversal_required_at, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-corrupt-att', 'primary', 'external_reversal_required',
                clock_timestamp(), clock_timestamp(), 'host_charge', $6, 500, 'USD'
            )",
        )
        .bind(charge_id)
        .bind(attempt_id)
        .bind(account.billing_scope_id)
        .bind(account.gateway_account_id)
        .bind(&order_id)
        .bind(target_id)
        .execute(&database.pool)
        .await?;
        // Direct SQL attestation with matching IDs and final code, but a mismatched amount (400 vs 500).
        sqlx::query(
            "INSERT INTO billing_external_reversal_attestations (
                processor_charge_id, attempt_id, actor_id, reversal_kind, reason,
                prior_resolution_code, final_resolution_code, gateway_account_id,
                gateway_configuration_id, gateway_order_id, amount_cents, currency,
                gateway_transaction_id, attested_at
            ) VALUES (
                $1, $2, $3, 'refund', 'mismatched amount',
                'processor_charge_external_reversal_required',
                'processor_charge_externally_refunded', $4, $5, $6, 400, 'USD',
                'txn-corrupt-att', clock_timestamp()
            )",
        )
        .bind(charge_id)
        .bind(attempt_id)
        .bind(Uuid::now_v7())
        .bind(account.gateway_account_id)
        .bind(account.gateway_configuration_id)
        .bind(&order_id)
        .execute(&database.pool)
        .await?;

        let review_items =
            processor_charge_review_page(&database.pool, OperatorReviewPageLimit::new(10)?, None)
                .await?
                .into_items();
        assert_eq!(review_items.len(), 1);
        assert_eq!(
            review_items[0].charge().id(),
            ProcessorChargeId::new(charge_id)
        );

        let mut tx = database.pool.begin().await?;
        let loaded = crate::find_payment_attempt_by_id_in_transaction(
            &mut tx,
            BillingScopeId::new(account.billing_scope_id),
            PaymentAttemptId::new(attempt_id),
        )
        .await?
        .ok_or("missing attempt")?;
        tx.commit().await?;
        assert_eq!(
            loaded.sale_attestation(),
            syrup_rail::AttemptSaleAttestation::Unverified
        );
        let decision = syrup_rail::HostChargePaymentResult::new(loaded)?.decision();
        assert_eq!(
            decision.outcome,
            syrup_rail::HostChargePaymentOutcome::ConfirmationPending
        );
        assert!(decision.has_charge_awaiting_reversal);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    database.cleanup().await?;
    result
}
