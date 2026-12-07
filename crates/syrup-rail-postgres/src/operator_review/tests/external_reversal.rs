use super::*;
use syrup_rail::ProcessorChargeRole;

#[derive(Default)]
struct ExactHostRelease {
    calls: AtomicU64,
    probe: Option<sqlx::PgPool>,
}

#[async_trait]
impl ExternalReversalHostStore for ExactHostRelease {
    async fn lock_target(
        &self,
        connection: &mut PgConnection,
        target: ExternalReversalHostChargeRelease,
    ) -> Result<(), ExternalReversalHostStoreError> {
        sqlx::query(
            "SELECT id FROM host_targets WHERE id = $1 AND billing_scope_id = $2
            AND subscriber_id = $3 FOR UPDATE",
        )
        .bind(target.target_id().as_uuid())
        .bind(target.billing_scope_id().as_uuid())
        .bind(target.subscriber_id().as_uuid())
        .execute(connection)
        .await
        .map_err(ExternalReversalHostStoreError::new)?;
        if let Some(pool) = &self.probe {
            // A second transaction can still lock the attempt at the instant
            // the operator acquires the host row. NO KEY UPDATE permits the
            // in-flight charge insert in this fixture.
            sqlx::query(
                "SELECT id FROM billing_payment_attempts WHERE host_charge_target_id = $1
                FOR NO KEY UPDATE NOWAIT",
            )
            .bind(target.target_id().as_uuid())
            .fetch_one(pool)
            .await
            .map_err(ExternalReversalHostStoreError::new)?;
        }
        Ok(())
    }

    async fn release(
        &self,
        connection: &mut PgConnection,
        release: ExternalReversalHostChargeRelease,
    ) -> Result<ExternalReversalHostTransitionOutcome, ExternalReversalHostStoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let changed = sqlx::query(
            r#"
                UPDATE host_targets SET released = true
                WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
                    AND released = false
                "#,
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

#[tokio::test]
async fn external_reversal_is_exact_atomic_replayable_and_conflict_safe()
-> Result<(), Box<dyn Error>> {
    check_host_attestation(None, ProcessorChargeRole::Primary).await?;
    check_host_attestation(
        Some("txn-operator-additional"),
        ProcessorChargeRole::Primary,
    )
    .await?;
    check_host_attestation(
        Some("txn-operator-additional"),
        ProcessorChargeRole::Additional,
    )
    .await
}

async fn check_host_attestation(
    attempt_transaction: Option<&str>,
    first_role: ProcessorChargeRole,
) -> Result<(), Box<dyn Error>> {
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
                id uuid PRIMARY KEY, billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL, released boolean NOT NULL DEFAULT false
            )
            "#,
    )
    .execute(&database.pool)
    .await?;
    sqlx::query(
        "INSERT INTO host_targets (id, billing_scope_id, subscriber_id) VALUES ($1, $2, $3)",
    )
    .bind(target_id)
    .bind(account.billing_scope_id)
    .bind(subscriber_id)
    .execute(&database.pool)
    .await?;
    sqlx::query(
        r#"
            INSERT INTO billing_payment_attempts (
                required_gateway_account_mode,
                id, billing_scope_id, subscriber_id, host_charge_target_id,
                attempt_kind, status, idempotency_key, request_fingerprint,
                amount_cents, currency, gateway_account_id,
                gateway_configuration_id, gateway_order_id, review_required_at, gateway_transaction_id
            ) VALUES (
                'live',
                $1, $2, $3, $4, 'host_charge', 'review_required', $5, $6,
                500, 'USD', $7, $8, $9, clock_timestamp(), $10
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
    .bind(attempt_transaction)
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
    let mut writer = database.pool.begin().await?;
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
    .execute(&mut *writer)
    .await?;

    let host = ExactHostRelease {
        probe: Some(database.pool.clone()),
        ..Default::default()
    };
    let actor = ActorId::new(Uuid::now_v7());
    let reason = ExternalReversalReason::new("processor refund verified")?;
    let transaction_id = GatewayTransactionId::new("txn-operator")?;
    assert!(
        attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(charge_id),
            actor,
            ExternalReversalKind::Refund,
            &transaction_id,
            &reason,
        )
        .await
        .is_err(),
        "an uncommitted additional charge fences release"
    );
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    writer.commit().await?;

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
                .all(|item| item.attempt().identity().attempt_id()
                    == PaymentAttemptId::new(attempt_id))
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

    let additional_transaction = GatewayTransactionId::new("txn-operator-additional")?;
    let (charge_id, transaction_id, second_id, second_transaction) =
        if first_role == ProcessorChargeRole::Additional {
            (
                additional_charge_id,
                additional_transaction,
                charge_id,
                transaction_id,
            )
        } else {
            (
                charge_id,
                transaction_id,
                additional_charge_id,
                additional_transaction,
            )
        };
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
    let settles_attempt = attempt_transaction.is_none_or(|id| id == transaction_id.expose());
    assert_eq!(
        attempt.status(),
        if settles_attempt {
            PaymentAttemptStatus::Failed
        } else {
            PaymentAttemptStatus::ReviewRequired
        }
    );
    assert_eq!(attestation.actor_id(), actor);
    assert_eq!(
        host.calls.load(Ordering::SeqCst),
        u64::from(settles_attempt)
    );
    assert_eq!(
        sqlx::query_scalar::<_, bool>("SELECT released FROM host_targets WHERE id = $1")
            .bind(target_id)
            .fetch_one(&database.pool)
            .await?,
        settles_attempt
    );

    if first_role == ProcessorChargeRole::Additional {
        // Old writers attested the charge but left this matching attempt in review.
        sqlx::query(
            "UPDATE billing_payment_attempts SET status = 'review_required',
            resolution_code = NULL, resolved_at = NULL WHERE id = $1",
        )
        .bind(attempt_id)
        .execute(&database.pool)
        .await?;
        sqlx::query("UPDATE host_targets SET released = false WHERE id = $1")
            .bind(target_id)
            .execute(&database.pool)
            .await?;
    }
    let replay = attest_external_reversal(
        &database.pool,
        &host,
        ProcessorChargeId::new(charge_id),
        actor,
        ExternalReversalKind::Refund,
        &transaction_id,
        &reason,
    )
    .await?;
    let ExternalReversalAttestationOutcome::Replayed {
        attempt: replayed,
        attestation: recorded,
    } = replay
    else {
        return Err("expected matching reversal replay".into());
    };
    assert_eq!(recorded, attestation);
    assert_eq!(replayed.status(), attempt.status());
    assert_eq!(
        replayed.state().resolution_code(),
        attempt.state().resolution_code()
    );
    assert_eq!(
        replayed.state().timestamps().resolved_at(),
        attempt.state().timestamps().resolved_at()
    );
    assert_eq!(
        host.calls.load(Ordering::SeqCst),
        2 * u64::from(settles_attempt)
    );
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
        ).bind(charge_id).fetch_one(&database.pool).await?;
    assert_eq!(counts, (1, "externally_reversed".to_owned()));

    let second = attest_external_reversal(
        &database.pool,
        &host,
        ProcessorChargeId::new(second_id),
        actor,
        ExternalReversalKind::Refund,
        &second_transaction,
        &reason,
    )
    .await?;
    let ExternalReversalAttestationOutcome::Attested { attempt, .. } = second else {
        panic!("expected attestation for the other sale");
    };
    assert_eq!(attempt.status(), PaymentAttemptStatus::Failed);
    assert!(attempt.reversal_review().is_none());
    let ledger = || {
        sqlx::query_scalar::<_, String>(
            "SELECT billing_host_charge_ledger_admission($1, $2, $3, 'release')",
        )
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .bind(target_id)
        .fetch_one(&database.pool)
    };
    let legacy_code = || {
        sqlx::query(
            "UPDATE billing_processor_charges SET state_code = 'processor_charge_externally_refunded'
             WHERE id = $1",
        )
        .bind(second_id)
        .execute(&database.pool)
    };
    legacy_code().await?;
    assert_eq!(ledger().await?, "unsafe");
    assert!(matches!(
        attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(second_id),
            actor,
            ExternalReversalKind::Refund,
            &second_transaction,
            &reason,
        )
        .await?,
        ExternalReversalAttestationOutcome::Replayed { .. }
    ));
    assert_eq!(ledger().await?, "safe");
    legacy_code().await?;
    sqlx::raw_sql(include_str!(
        "../../../schema/v7/repair_terminal_charge_queue.sql"
    ))
    .execute(&database.pool)
    .await?;
    assert_eq!(ledger().await?, "safe");
    let ambiguous = sqlx::query(include_str!(
        "../../../schema/v7/audit_reversal_identities.sql"
    ))
    .fetch_all(&database.pool)
    .await?;
    assert!(ambiguous.is_empty());

    assert!(
        sqlx::query_scalar::<_, bool>("SELECT released FROM host_targets WHERE id = $1")
            .bind(target_id)
            .fetch_one(&database.pool)
            .await?
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn grant_conflict_replay_uses_the_persisted_prior_charge_classification()
-> Result<(), Box<dyn Error>> {
    for (state_code, prior_code) in [
        (
            "processor_charge_external_reversal_required",
            PaymentResolutionCode::SubscriptionInitialCurrentGrantConflict,
        ),
        (
            "subscription_approved_period_expired",
            PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
        ),
    ] {
        check_grant_conflict_attestation(state_code, prior_code).await?;
    }
    Ok(())
}

async fn check_grant_conflict_attestation(
    state_code: &str,
    prior_code: PaymentResolutionCode,
) -> Result<(), Box<dyn Error>> {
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
                $6, clock_timestamp(),
                'subscription_initial', 'base', 500, 'USD', clock_timestamp()
            )
            "#,
    )
    .bind(charge_id)
    .bind(attempt_id)
    .bind(account.billing_scope_id)
    .bind(account.gateway_account_id)
    .bind(&order_id)
    .bind(state_code)
    .execute(&database.pool)
    .await?;

    let host = ExactHostRelease::default();
    let actor = ActorId::new(Uuid::now_v7());
    let reason = ExternalReversalReason::new("processor refund verified")?;
    let transaction_id = GatewayTransactionId::new("txn-grant-conflict")?;
    sqlx::query("UPDATE billing_payment_attempts SET gateway_avs_response = 'Y' WHERE id = $1")
        .bind(attempt_id)
        .execute(&database.pool)
        .await?;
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
        panic!("expected attested outcome, got {attested:?}");
    };
    assert_eq!(
        attempt.state().processor_evidence().avs_response(),
        syrup_rail::GatewayAvsResponse::parse("Y")
    );
    let reset_queue = || {
        sqlx::query(
            "UPDATE billing_processor_charges SET progression_state = 'pending', state_code = NULL,
             external_reversal_required_at = NULL, externally_reversed_at = NULL WHERE id = $1",
        )
        .bind(charge_id)
        .execute(&database.pool)
    };
    let read_charge = || {
        sqlx::query_as::<_, (String, String, DateTime<Utc>)>(
            "SELECT progression_state, state_code, externally_reversed_at
             FROM billing_processor_charges WHERE id = $1",
        )
        .bind(charge_id)
        .fetch_one(&database.pool)
    };
    let expected = (
        "externally_reversed".to_owned(),
        prior_code.as_str().to_owned(),
        attestation.attested_at(),
    );
    reset_queue().await?;
    crate::store_compensating_processor_charge(
        &database.pool,
        attempt.identity().attempt_id(),
        attempt.request().gateway_order_id(),
        attestation.processor_evidence(),
    )
    .await?;
    assert_eq!(read_charge().await?, expected);
    reset_queue().await?;
    let mut promotion = database.pool.begin().await?;
    crate::processor_charges::promote_reversal_charges(&mut promotion, &[attempt_id]).await?;
    promotion.commit().await?;
    assert_eq!(read_charge().await?, expected);
    assert!(
        processor_charge_review_page(&database.pool, OperatorReviewPageLimit::new(1)?, None)
            .await?
            .into_items()
            .is_empty()
    );
    let mut transition = database.pool.begin().await?;
    assert!(
        crate::transition_processor_charge_in_transaction(
            &mut transition,
            ProcessorChargeId::new(charge_id),
            &[ProcessorChargeProgression::ExternallyReversed],
            ProcessorChargeProgression::Pending,
            None,
        )
        .await
        .is_err()
    );
    transition.rollback().await?;
    sqlx::query("UPDATE billing_processor_charges SET progression_state = 'external_reversal_required',
        external_reversal_required_at = clock_timestamp(), externally_reversed_at = NULL WHERE id = $1")
        .bind(charge_id).execute(&database.pool).await?;
    assert!(
        processor_charge_review_page(&database.pool, OperatorReviewPageLimit::new(1)?, None)
            .await?
            .into_items()
            .is_empty()
    );
    sqlx::raw_sql(include_str!(
        "../../../schema/v7/repair_terminal_charge_queue.sql"
    ))
    .execute(&database.pool)
    .await?;
    assert_eq!(read_charge().await?, expected);
    reset_queue().await?;
    assert_eq!(
        crate::classify_pending_processor_charges(
            &database.pool,
            GatewayAccountId::new(account.gateway_account_id),
            1
        )
        .await?
        .transitioned(),
        1
    );
    let state_code: String =
        sqlx::query_scalar("SELECT state_code FROM billing_processor_charges WHERE id = $1")
            .bind(charge_id)
            .fetch_one(&database.pool)
            .await?;
    assert_eq!(state_code, prior_code.as_str());
    let replay = || {
        attest_external_reversal(
            &database.pool,
            &host,
            ProcessorChargeId::new(charge_id),
            actor,
            ExternalReversalKind::Refund,
            &transaction_id,
            &reason,
        )
    };
    assert!(matches!(
        replay().await?,
        ExternalReversalAttestationOutcome::Replayed { .. }
    ));
    // A previous classifier wrote clock_timestamp() and the final code to the charge.
    let stale_classifier_at = attestation.attested_at() + chrono::Duration::hours(2);
    sqlx::query(
        "UPDATE billing_processor_charges
         SET state_code = 'subscription_initial_externally_refunded',
             externally_reversed_at = $2
         WHERE id = $1",
    )
    .bind(charge_id)
    .bind(stale_classifier_at)
    .execute(&database.pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../schema/v7/repair_terminal_charge_queue.sql"
    ))
    .execute(&database.pool)
    .await?;
    assert_eq!(read_charge().await?, expected);

    for code in [
        "subscription_initial_externally_refunded",
        prior_code.as_str(),
    ] {
        sqlx::query(
            "UPDATE billing_processor_charges
             SET state_code = $2, externally_reversed_at = $3
             WHERE id = $1",
        )
        .bind(charge_id)
        .bind(code)
        .bind(stale_classifier_at)
        .execute(&database.pool)
        .await?;
        assert!(matches!(
            replay().await?,
            ExternalReversalAttestationOutcome::Replayed { .. }
        ));
        assert_eq!(read_charge().await?, expected);
    }

    database.cleanup().await?;
    Ok(())
}
