use super::*;
use crate::{
    HostChargeLedgerAdmission, HostChargeLedgerAdmissionMode, HostChargeLedgerAdmissionQuery,
    host_charge_ledger_admission,
};
use syrup_rail::PaymentReversalKind;

#[derive(Default)]
struct ExactHostRelease {
    locks: AtomicU64,
    calls: AtomicU64,
}

#[async_trait]
impl HostChargeTargetStore for ExactHostRelease {
    async fn lock_target(
        &self,
        connection: &mut PgConnection,
        target: HostChargeTargetLock,
    ) -> Result<(), HostChargeTargetError> {
        self.locks.fetch_add(1, Ordering::SeqCst);
        let locked_ledger_rows: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)::bigint
            FROM pg_locks
            WHERE pid = pg_backend_pid()
                AND mode <> 'AccessShareLock'
                AND relation IN (
                    'billing_payment_attempts'::regclass,
                    'billing_processor_charges'::regclass
                )
            "#,
        )
        .fetch_one(&mut *connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        assert_eq!(
            locked_ledger_rows, 0,
            "host target lock must precede attempt and processor-charge locks"
        );
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM host_targets WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 FOR UPDATE",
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
        unreachable!("external reversal never preflights reservation")
    }

    async fn reserve_target(
        &self,
        _connection: &mut PgConnection,
        _reservation: &HostChargeTargetReservation,
    ) -> Result<HostChargeReservationDecision, HostChargeTargetError> {
        unreachable!("external reversal never reserves target")
    }

    async fn ensure_submission_admitted(
        &self,
        _connection: &mut PgConnection,
        _admission: &HostChargeSubmissionAdmission,
    ) -> Result<HostChargeSubmissionDecision, HostChargeTargetError> {
        unreachable!("external reversal never admits submission")
    }

    async fn apply_transition(
        &self,
        connection: &mut PgConnection,
        transition: HostChargeTargetTransition,
    ) -> Result<HostChargeTargetTransitionOutcome, HostChargeTargetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let HostChargeTargetTransitionKind::ReleasedAfterExternalReversal { kind } =
            transition.kind()
        else {
            return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::InapplicableState,
            });
        };
        let reversal_label = match kind {
            PaymentReversalKind::Refunded => "refunded",
            PaymentReversalKind::Voided => "voided",
            PaymentReversalKind::Chargeback => "chargeback",
        };
        let current = sqlx::query_as::<_, (Uuid, String, bool)>(
            "SELECT attempt_id, status, released FROM host_targets WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3 FOR UPDATE",
        )
        .bind(transition.target_id().as_uuid())
        .bind(transition.billing_scope_id().as_uuid())
        .bind(transition.subscriber_id().as_uuid())
        .fetch_optional(&mut *connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        let Some((attempt_id, status, released)) = current else {
            return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::Missing,
            });
        };
        if attempt_id != transition.attempt_id().into_uuid() {
            return Ok(HostChargeTargetTransitionOutcome::StaleTarget);
        }
        if released {
            return Ok(HostChargeTargetTransitionOutcome::ExactReplay);
        }
        if status != "pending" {
            return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::InapplicableState,
            });
        }
        let ledger = host_charge_ledger_admission(
            connection,
            &HostChargeLedgerAdmissionQuery::new(
                transition.billing_scope_id(),
                transition.subscriber_id(),
                transition.target_id(),
                HostChargeLedgerAdmissionMode::Release,
            ),
        )
        .await
        .map_err(HostChargeTargetError::new)?;
        if ledger != HostChargeLedgerAdmission::Safe {
            return Ok(HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::ReleaseUnsafe,
            });
        }
        sqlx::query(
            r#"
            UPDATE host_targets
            SET released = true,
                status = 'released',
                reversal_kind = $2,
                released_at = $3
            WHERE id = $1
            "#,
        )
        .bind(transition.target_id().as_uuid())
        .bind(reversal_label)
        .bind(transition.effective_at())
        .execute(connection)
        .await
        .map_err(HostChargeTargetError::new)?;
        Ok(HostChargeTargetTransitionOutcome::Applied)
    }
}

#[tokio::test]
async fn external_reversal_is_exact_atomic_replayable_and_conflict_safe()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_operator").await?;
    let account = create_gateway_account(&database.pool, "nmi").await?;
    let attempt_id = Uuid::now_v7();
    let charge_id = Uuid::now_v7();
    let additional_charge_id = Uuid::now_v7();
    let subscriber_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    let order_id = format!("ck_{}", attempt_id.simple());
    sqlx::query(
        r#"
            CREATE TABLE host_targets (
                id uuid PRIMARY KEY,
                billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL,
                attempt_id uuid NOT NULL,
                status text NOT NULL DEFAULT 'pending',
                released boolean NOT NULL DEFAULT false,
                reversal_kind text,
                released_at timestamptz
            )
            "#,
    )
    .execute(&database.pool)
    .await?;
    sqlx::query(
        "INSERT INTO host_targets (id, billing_scope_id, subscriber_id, attempt_id) VALUES ($1, $2, $3, $4)",
    )
    .bind(target_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(attempt_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, review_required_at
            ) VALUES (
                'live',
                $1, $2, $3, $4, 'host_charge', 'review_required', $5, $6,
                500, 'USD', $7, $8, $9, clock_timestamp()
            )
            "#,
    )
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(target_id)
    .bind(format!("idem-{attempt_id}"))
    .bind(format!("fingerprint-{attempt_id}"))
    .bind(account.gateway_account_id)
    .bind(account.gateway_configuration_id)
    .bind(&order_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id,
                gateway_order_id, gateway_transaction_id, gateway_response,
                gateway_response_code, gateway_response_text, gateway_condition,
                charge_role, progression_state, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency,
                external_reversal_required_at
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-operator', '1', '100', 'Approved',
                'complete', 'primary', 'external_reversal_required',
                clock_timestamp(), 'host_charge', $6, 500, 'USD', clock_timestamp()
            )
            "#,
    )
    .bind(charge_id)
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(account.gateway_account_id)
    .bind(&order_id)
    .bind(target_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id,
                gateway_order_id, gateway_transaction_id, gateway_response,
                gateway_response_code, gateway_response_text, gateway_condition,
                charge_role, progression_state, observed_at, attempt_kind,
                host_charge_target_id, amount_cents, currency,
                external_reversal_required_at
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-operator-additional', '1', '100',
                'Approved additional charge', 'complete', 'additional',
                'external_reversal_required', clock_timestamp(), 'host_charge',
                $6, 500, 'USD', clock_timestamp()
            )
            "#,
    )
    .bind(additional_charge_id)
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(account.gateway_account_id)
    .bind(&order_id)
    .bind(target_id)
    .execute(&database.pool)
    .await?;

    let page_limit = OperatorReviewPageLimit::new(1)?;
    let attempt_page = attempt_review_page(&database.pool, page_limit, None).await?;
    assert!(attempt_page.into_items().is_empty());
    let first_charge_page = processor_charge_review_page(&database.pool, page_limit, None).await?;
    let next_cursor = first_charge_page.next_cursor().expect("second charge page");
    let first_charge_items = first_charge_page.into_items();
    assert_eq!(first_charge_items.len(), 1);
    let second_charge_page =
        processor_charge_review_page(&database.pool, page_limit, Some(next_cursor)).await?;
    assert!(second_charge_page.next_cursor().is_none());
    let second_charge_items = second_charge_page.into_items();
    assert_eq!(second_charge_items.len(), 1);
    let returned_charge_ids = [
        first_charge_items[0].charge().id(),
        second_charge_items[0].charge().id(),
    ];
    assert!(returned_charge_ids.contains(&ProcessorChargeId::new(charge_id)));
    assert!(returned_charge_ids.contains(&ProcessorChargeId::new(additional_charge_id)));
    assert!(
        first_charge_items
            .iter()
            .chain(&second_charge_items)
            .all(|item| item.attempt().identity().attempt_id() == PaymentAttemptId::new(attempt_id))
    );

    let mut preflight = database.pool.begin().await?;
    let locator = charge_locator(&mut preflight, ProcessorChargeId::new(charge_id))
        .await?
        .expect("charge locator");
    lock_payment_attempt_by_id_on_connection(
        &mut preflight,
        locator.billing_scope_id,
        locator.attempt_id,
    )
    .await
    .expect("attempt parser")
    .expect("attempt exists");
    lock_processor_charge(&mut preflight, ProcessorChargeId::new(charge_id))
        .await
        .expect("charge parser")
        .expect("charge parser");
    preflight.rollback().await?;

    let host = ExactHostRelease::default();
    let actor = ActorId::new(Uuid::now_v7());
    let reason = ExternalReversalReason::new("processor refund verified")?;
    let mismatch = GatewayTransactionId::new("txn-other")?;
    assert_eq!(
        attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(charge_id),
            actor,
            ExternalReversalKind::Refund,
            &mismatch,
            &reason,
        )
        .await?,
        ExternalReversalAttestationOutcome::Ineligible
    );
    assert_eq!(host.locks.load(Ordering::SeqCst), 1);
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);

    // Primary charge attestation succeeds while `ReleaseUnsafe` keeps the host
    // target claimed until the additional duplicate charge is also reversed.
    let transaction_id = GatewayTransactionId::new("txn-operator")?;
    let attested = attest_external_reversal(
        &database.pool,
        &host,
        ProcessorChargeId::new(charge_id),
        actor,
        ExternalReversalKind::Refund,
        &transaction_id,
        &reason,
    )
    .await?;
    let ExternalReversalAttestationOutcome::Attested {
        attempt,
        attestation,
    } = attested
    else {
        panic!("expected attestation");
    };
    assert_eq!(attempt.status(), PaymentAttemptStatus::Failed);
    assert_eq!(attestation.actor_id(), actor);
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT released FROM host_targets WHERE id = $1")
            .bind(target_id)
            .fetch_one(&database.pool)
            .await?
    );

    // Once the additional charge is also attested, `host_charge_ledger_admission`
    // reports `Safe` and `ReleasedAfterExternalReversal` releases the target.
    let additional_txn = GatewayTransactionId::new("txn-operator-additional")?;
    let second = attest_external_reversal(
        &database.pool,
        &host,
        ProcessorChargeId::new(additional_charge_id),
        actor,
        ExternalReversalKind::Void,
        &additional_txn,
        &reason,
    )
    .await?;
    assert!(matches!(
        second,
        ExternalReversalAttestationOutcome::Attested { .. }
    ));
    let (released, reversal_kind): (bool, Option<String>) =
        sqlx::query_as("SELECT released, reversal_kind FROM host_targets WHERE id = $1")
            .bind(target_id)
            .fetch_one(&database.pool)
            .await?;
    assert!(released);
    assert_eq!(reversal_kind.as_deref(), Some("voided"));

    assert!(matches!(
        attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(charge_id),
            actor,
            ExternalReversalKind::Refund,
            &transaction_id,
            &reason,
        )
        .await?,
        ExternalReversalAttestationOutcome::Replayed { .. }
    ));
    assert_eq!(host.calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(charge_id),
            ActorId::new(Uuid::now_v7()),
            ExternalReversalKind::Refund,
            &transaction_id,
            &reason,
        )
        .await?,
        ExternalReversalAttestationOutcome::ReplayConflict
    );
    let counts: (i64, String) = sqlx::query_as(
        "SELECT COUNT(*)::bigint, MIN(progression_state) FROM billing_processor_charges WHERE id = $1",
    )
    .bind(charge_id)
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(counts, (1, "externally_reversed".to_owned()));

    // Refused target state (`InapplicableState`) rolls back attestation atomically.
    let refused_attempt_id = Uuid::now_v7();
    let refused_charge_id = Uuid::now_v7();
    let refused_target_id = Uuid::now_v7();
    let refused_order = format!("ck_{}", refused_attempt_id.simple());
    sqlx::query(
        "INSERT INTO host_targets (id, billing_scope_id, subscriber_id, attempt_id, status) VALUES ($1, $2, $3, $4, 'corrupted')",
    )
    .bind(refused_target_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(refused_attempt_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO billing_payment_attempts (
            required_gateway_account_mode,
            id, billing_scope_id, subscriber_id, host_charge_target_id,
            attempt_kind, status, idempotency_key, request_fingerprint,
            amount_cents, currency, gateway_account_id,
            gateway_configuration_id, gateway_order_id, review_required_at
        ) VALUES (
            'live', $1, $2, $3, $4, 'host_charge', 'review_required', $5, $6,
            500, 'USD', $7, $8, $9, clock_timestamp()
        )
        "#,
    )
    .bind(refused_attempt_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(refused_target_id)
    .bind(format!("idem-{refused_attempt_id}"))
    .bind(format!("fingerprint-{refused_attempt_id}"))
    .bind(account.gateway_account_id)
    .bind(account.gateway_configuration_id)
    .bind(&refused_order)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO billing_processor_charges (
            id, attempt_id, billing_scope_id, gateway_account_id,
            gateway_order_id, gateway_transaction_id, gateway_response,
            gateway_response_code, gateway_response_text, gateway_condition,
            charge_role, progression_state, observed_at, attempt_kind,
            host_charge_target_id, amount_cents, currency,
            external_reversal_required_at
        ) VALUES (
            $1, $2, $3, $4, $5, 'txn-refused-target', '1', '100', 'Approved',
            'complete', 'primary', 'external_reversal_required',
            clock_timestamp(), 'host_charge', $6, 500, 'USD', clock_timestamp()
        )
        "#,
    )
    .bind(refused_charge_id)
    .bind(refused_attempt_id)
    .bind(account.billing_scope_id)
    .bind(account.gateway_account_id)
    .bind(&refused_order)
    .bind(refused_target_id)
    .execute(&database.pool)
    .await?;
    let skipped = attest_external_reversal(
        &database.pool,
        &host,
        ProcessorChargeId::new(refused_charge_id),
        actor,
        ExternalReversalKind::Refund,
        &GatewayTransactionId::new("txn-refused-target")?,
        &reason,
    )
    .await?;
    assert!(matches!(
        skipped,
        ExternalReversalAttestationOutcome::HostTargetTransitionSkipped {
            target_outcome: HostChargeTargetTransitionOutcome::Unchanged {
                reason: HostChargeTargetNoChange::InapplicableState,
            },
            ..
        }
    ));
    let refused_state: (String, String, i64) = sqlx::query_as(
        r#"
        SELECT attempts.status, charges.progression_state,
            (SELECT COUNT(*)::bigint FROM billing_external_reversal_attestations WHERE processor_charge_id = $2)
        FROM billing_payment_attempts attempts
        INNER JOIN billing_processor_charges charges ON charges.attempt_id = attempts.id
        WHERE attempts.id = $1 AND charges.id = $2
        "#,
    )
    .bind(refused_attempt_id)
    .bind(refused_charge_id)
    .fetch_one(&database.pool)
    .await?;
    assert_eq!(
        refused_state,
        (
            "review_required".to_owned(),
            "external_reversal_required".to_owned(),
            0
        )
    );

    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn grant_conflict_replay_uses_the_persisted_prior_charge_classification()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("rail_op_grant").await?;
    let account = create_gateway_account(&database.pool, "nmi").await?;
    let attempt_id = Uuid::now_v7();
    let charge_id = Uuid::now_v7();
    let subscriber_id = Uuid::now_v7();
    let order_id = format!("subscription_{}", attempt_id.simple());
    sqlx::query(
        r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, plan_key,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id,
                gateway_transaction_id, gateway_response, gateway_response_code,
                gateway_response_text, gateway_condition, resolution_code,
                submitted_at, review_required_at,
                subscription_initial_terms_version,
                subscription_initial_start_kind,
                subscription_initial_recurring_base_amount_cents,
                subscription_initial_recurring_period_kind,
                subscription_initial_recurring_period_count,
                subscription_initial_dunning_retry_delays_seconds,
                subscription_initial_dunning_exhaustion,
                subscription_initial_past_due_access
            ) VALUES (
                'live',
                $1, $2, $3, 'base', 'subscription_initial', 'review_required',
                $4, $5, 500, 'USD', $6, $7, $8, 'txn-grant-conflict',
                '1', '100', 'Approved', 'complete',
                'subscription_initial_current_grant_conflict',
                clock_timestamp(), clock_timestamp(), 2, 'recurring_immediately',
                500, 'calendar_months', 1, ARRAY[]::bigint[],
                'remain_past_due', 'suspend_immediately'
            )
            "#,
    )
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .bind(format!("idem-{attempt_id}"))
    .bind(format!("fingerprint-{attempt_id}"))
    .bind(account.gateway_account_id)
    .bind(account.gateway_configuration_id)
    .bind(&order_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            INSERT INTO billing_processor_charges (
                id, attempt_id, billing_scope_id, gateway_account_id,
                gateway_order_id, gateway_transaction_id, gateway_response,
                gateway_response_code, gateway_response_text, gateway_condition,
                charge_role, progression_state, state_code, observed_at,
                attempt_kind, plan_key, amount_cents, currency,
                external_reversal_required_at
            ) VALUES (
                $1, $2, $3, $4, $5, 'txn-grant-conflict', '1', '100',
                'Approved', 'complete', 'primary', 'external_reversal_required',
                'processor_charge_external_reversal_required', clock_timestamp(),
                'subscription_initial', 'base', 500, 'USD', clock_timestamp()
            )
            "#,
    )
    .bind(charge_id)
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(account.gateway_account_id)
    .bind(&order_id)
    .execute(&database.pool)
    .await?;

    let actor = ActorId::new(Uuid::now_v7());
    let reason = ExternalReversalReason::new("processor refund verified")?;
    let transaction_id = GatewayTransactionId::new("txn-grant-conflict")?;
    sqlx::query("UPDATE billing_payment_attempts SET gateway_avs_response = 'Y' WHERE id = $1")
        .bind(attempt_id)
        .execute(&database.pool)
        .await?;
    let attested = attest_external_reversal(
        &database.pool,
        &UnconfiguredHostChargeTargetStore,
        ProcessorChargeId::new(charge_id),
        actor,
        ExternalReversalKind::Refund,
        &transaction_id,
        &reason,
    )
    .await?;
    let ExternalReversalAttestationOutcome::Attested { attempt, .. } = attested else {
        panic!("expected attested outcome, got {attested:?}");
    };
    assert_eq!(
        attempt.state().processor_evidence().avs_response(),
        syrup_rail::GatewayAvsResponse::parse("Y")
    );
    let state_code: String =
        sqlx::query_scalar("SELECT state_code FROM billing_processor_charges WHERE id = $1")
            .bind(charge_id)
            .fetch_one(&database.pool)
            .await?;
    assert_eq!(
        state_code,
        PaymentResolutionCode::SubscriptionInitialCurrentGrantConflict.as_str()
    );
    assert!(matches!(
        attest_external_reversal(
            &database.pool,
            &UnconfiguredHostChargeTargetStore,
            ProcessorChargeId::new(charge_id),
            actor,
            ExternalReversalKind::Refund,
            &transaction_id,
            &reason,
        )
        .await?,
        ExternalReversalAttestationOutcome::Replayed { .. }
    ));

    database.cleanup().await?;
    Ok(())
}
