use super::*;
use syrup_rail::{
    BillingEvent, RenewalDeclineRetryAdvice, RenewalFailureDisposition,
    SubscriptionPaymentFailureDisposition,
};

pub async fn fail_review_required_attempt(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    host_charge_targets: &dyn HostChargeTargetStore,
    attempt_id: PaymentAttemptId,
) -> Result<ManualAttemptFailureOutcome, OperatorReviewError> {
    fail_review_required(
        pool,
        coordinator,
        ManualFailureMode::Ordinary(host_charge_targets),
        attempt_id,
    )
    .await
}

/// Closes an operator-reviewed, submitted renewal and makes its next permitted
/// automatic retry due immediately, in the same transaction as its failure event.
///
/// The host must authorize this exact attempt and freshly reconcile its exact
/// provider identity to confirm that no processor transaction exists before
/// calling this function. This operation performs no provider query or charge.
/// It preserves ordinary dunning history, access policy, and exhaustion; only a
/// newly scheduled retry is accelerated, and only when the coordinator's
/// `renewal_decline_retry_advice` follows the schedule. Stop advice ends
/// dunning, and any `RetryNoEarlierThan` advice keeps its advised retry time
/// (the floor or a later scheduled step) instead. Canceled, unpaid, and
/// already exhausted subscriptions are not reopened. Hosts must retain their cancellation fences
/// when dispatching the resulting renewal through the ordinary renewal service.
///
/// Replays and concurrent calls cannot accelerate another attempt's retry. An
/// uncertain commit is recovered by rereading the attempt and normal due-renewal
/// discovery, never by submitting a provider charge directly.
pub async fn fail_review_required_renewal_for_retry(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    attempt_id: PaymentAttemptId,
) -> Result<ManualAttemptFailureOutcome, OperatorReviewError> {
    fail_review_required(
        pool,
        coordinator,
        ManualFailureMode::RetryRenewal,
        attempt_id,
    )
    .await
}

#[derive(Clone, Copy)]
enum ManualFailureMode<'a> {
    Ordinary(&'a dyn HostChargeTargetStore),
    RetryRenewal,
}

impl ManualFailureMode<'_> {
    fn accepts(self, attempt: &PaymentAttempt) -> bool {
        review_required_attempt_can_be_manually_failed(attempt)
            && (matches!(self, Self::Ordinary(_))
                || (attempt.kind() == PaymentAttemptKind::SubscriptionRenewal
                    && attempt.state().timestamps().submitted_at().is_some()
                    && attempt.state().resolution_code().is_none()))
    }
}

enum ManualFailureAction {
    Failed {
        attempt: Box<PaymentAttempt>,
        events: Vec<BillingEvent>,
    },
    KeepOpen(Box<PaymentAttempt>),
    NotFound,
}

async fn fail_review_required(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    mode: ManualFailureMode<'_>,
    attempt_id: PaymentAttemptId,
) -> Result<ManualAttemptFailureOutcome, OperatorReviewError> {
    let Some(preloaded) = payment_attempt_by_id(pool, attempt_id).await? else {
        return Ok(ManualAttemptFailureOutcome::NotFound);
    };
    if !mode.accepts(&preloaded) {
        return Ok(ManualAttemptFailureOutcome::KeptOpen(preloaded));
    }

    let identity = preloaded.identity();
    let subject = BillingEventSubject::new(identity.billing_scope_id(), identity.subscriber_id());
    let mut transaction = coordinator
        .begin(subject, std::time::Duration::from_millis(250))
        .await?;
    let result = async {
        let connection = transaction.connection();
        set_enrollment_timeouts(connection).await?;
        let target = preloaded.request().target();
        if let Some(plan_key) = target.plan_key() {
            lock_subscription_aggregate(connection, identity.subscriber_id(), plan_key).await?;
        } else if let (Some(target_id), ManualFailureMode::Ordinary(targets)) =
            (target.host_charge_target_id(), mode)
        {
            targets
                .lock_target(
                    connection,
                    HostChargeTargetLock::new(
                        identity.billing_scope_id(),
                        identity.subscriber_id(),
                        target_id,
                    ),
                )
                .await?;
        }

        let Some(current) = lock_payment_attempt_by_id_on_connection(
            connection,
            identity.billing_scope_id(),
            attempt_id,
        )
        .await?
        else {
            return Ok(ManualFailureAction::NotFound);
        };
        if current.identity() != preloaded.identity() || current.request() != preloaded.request() {
            return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE));
        }
        if !mode.accepts(&current)
            || (current.kind() != PaymentAttemptKind::SubscriptionPaymentMethodUpdate
                && processor_charge_blocks_failure(connection, attempt_id, mode).await?)
        {
            return Ok(ManualFailureAction::KeepOpen(Box::new(current)));
        }

        if matches!(mode, ManualFailureMode::RetryRenewal)
            && !lock_retryable_subscription(connection, &current).await?
        {
            return Ok(ManualFailureAction::KeepOpen(Box::new(current)));
        }

        let evidence = review_required_manual_failure_evidence(&current);
        let updated = update_attempt_for_manual_failure(connection, &current, &evidence).await?;
        if updated != 1 {
            return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE));
        }

        let attempt = lock_payment_attempt_by_id_on_connection(
            connection,
            identity.billing_scope_id(),
            attempt_id,
        )
        .await?
        .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;

        if let (Some(target_id), ManualFailureMode::Ordinary(targets)) =
            (attempt.request().target().host_charge_target_id(), mode)
        {
            let resolved_at = attempt
                .state()
                .timestamps()
                .resolved_at()
                .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
            let transition_kind = if attempt.state().timestamps().submitted_at().is_some() {
                HostChargeTargetTransitionKind::PaymentFailed
            } else {
                HostChargeTargetTransitionKind::ReleasedBeforeSubmission
            };
            let target_outcome = targets
                .apply_transition(
                    connection,
                    HostChargeTargetTransition::new(
                        identity.billing_scope_id(),
                        identity.subscriber_id(),
                        attempt_id,
                        target_id,
                        transition_kind,
                        resolved_at,
                    ),
                )
                .await?;
            if !target_outcome.is_applied() {
                tracing::warn!(
                    target: "syrup_rail::host_charge_target",
                    billing_scope_id = %identity.billing_scope_id().as_uuid(),
                    subscriber_id = %identity.subscriber_id().as_uuid(),
                    attempt_id = %attempt_id.as_uuid(),
                    target_id = %target_id.as_uuid(),
                    boundary = "manual_attempt_failure",
                    ?target_outcome,
                    "host target refused manual failure transition; keeping attempt open"
                );
                return Ok(ManualFailureAction::KeepOpen(Box::new(current)));
            }
        }

        let events = if attempt.kind() == PaymentAttemptKind::SubscriptionRenewal
            && attempt.state().timestamps().submitted_at().is_some()
            && attempt.state().resolution_code().is_none()
        {
            match apply_resolved_automatic_renewal_failure(
                connection,
                &attempt,
                &|provider_key, evidence| {
                    coordinator.renewal_decline_retry_advice(provider_key, evidence)
                },
            )
            .await?
            {
                // Only schedule-following advice is expedited. Under any
                // `RetryNoEarlierThan` advice the retry keeps its advised time,
                // the floor or a later scheduled step, because retrying now
                // would precede the provider's floor.
                RenewalFailureApplication::Applied {
                    disposition: RenewalFailureDisposition::RetryScheduled { retry_at },
                    advice: RenewalDeclineRetryAdvice::FollowSchedule,
                    mut events,
                } if matches!(mode, ManualFailureMode::RetryRenewal) => {
                    expedite_retry(connection, &attempt, retry_at, &mut events).await?;
                    events
                }
                RenewalFailureApplication::Applied { events, .. } => events,
                RenewalFailureApplication::Noop => Vec::new(),
            }
        } else {
            Vec::new()
        };
        Ok(ManualFailureAction::Failed {
            attempt: Box::new(attempt),
            events,
        })
    }
    .await;

    let action = match result {
        Ok(value) => value,
        Err(error) => {
            let _ = transaction.rollback().await;
            return Err(error);
        }
    };
    match action {
        ManualFailureAction::Failed { attempt, events } => {
            for event in &events {
                if let Err(error) = transaction.append_event(event).await {
                    let _ = transaction.rollback().await;
                    return Err(error.into());
                }
            }
            transaction.commit().await?;
            Ok(ManualAttemptFailureOutcome::Failed(*attempt))
        }
        ManualFailureAction::KeepOpen(current) => {
            transaction.rollback().await?;
            Ok(ManualAttemptFailureOutcome::KeptOpen(*current))
        }
        ManualFailureAction::NotFound => {
            transaction.rollback().await?;
            Ok(ManualAttemptFailureOutcome::NotFound)
        }
    }
}

async fn lock_retryable_subscription(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<bool, OperatorReviewError> {
    let target = attempt.request().target();
    let subscription_id = target
        .subscription_id()
        .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let period = target
        .period()
        .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    Ok(sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT id FROM billing_subscriptions
        WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
            AND status IN ('active', 'past_due') AND unpaid_at IS NULL
            AND next_renewal_at = $4 AND next_renewal_at <= clock_timestamp()
            AND next_payment_attempt_at IS NOT NULL
        FOR NO KEY UPDATE
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(attempt.identity().billing_scope_id().as_uuid())
    .bind(attempt.identity().subscriber_id().as_uuid())
    .bind(period.start_at())
    .fetch_optional(connection)
    .await?
    .is_some())
}

async fn expedite_retry(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    scheduled_at: DateTime<Utc>,
    events: &mut [BillingEvent],
) -> Result<(), OperatorReviewError> {
    let target = attempt.request().target();
    let subscription_id = target
        .subscription_id()
        .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let period = target
        .period()
        .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let retry_at = sqlx::query_scalar::<_, DateTime<Utc>>(
        r#"
        UPDATE billing_subscriptions
        SET next_payment_attempt_at = LEAST(next_payment_attempt_at, clock_timestamp()),
            updated_at = clock_timestamp()
        WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
            AND status = 'past_due' AND unpaid_at IS NULL
            AND next_renewal_at = $4 AND next_payment_attempt_at = $5
        RETURNING next_payment_attempt_at
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(attempt.identity().billing_scope_id().as_uuid())
    .bind(attempt.identity().subscriber_id().as_uuid())
    .bind(period.start_at())
    .bind(scheduled_at)
    .fetch_optional(connection)
    .await?
    .ok_or(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE))?;
    let [
        BillingEvent::SubscriptionPaymentFailed {
            attempt_id,
            disposition,
            ..
        },
    ] = events
    else {
        return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE));
    };
    if *attempt_id != attempt.identity().attempt_id()
        || *disposition
            != (SubscriptionPaymentFailureDisposition::RetryScheduled {
                retry_at: scheduled_at,
            })
    {
        return Err(OperatorReviewError::InvalidState(INVALID_OPERATOR_STATE));
    }
    *disposition = SubscriptionPaymentFailureDisposition::RetryScheduled { retry_at };
    Ok(())
}

async fn payment_attempt_by_id(
    pool: &PgPool,
    attempt_id: PaymentAttemptId,
) -> Result<Option<PaymentAttempt>, OperatorReviewError> {
    let query = format!("{} WHERE id = $1", crate::attempts::PAYMENT_ATTEMPT_SELECT);
    // Only crate-owned SQL fragments are interpolated; values remain bound below.
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(attempt_id.as_uuid())
        .fetch_optional(pool)
        .await?;
    row.as_ref()
        .map(payment_attempt_from_row)
        .transpose()
        .map_err(Into::into)
}

async fn processor_charge_blocks_failure(
    connection: &mut PgConnection,
    attempt_id: PaymentAttemptId,
    mode: ManualFailureMode<'_>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM billing_processor_charges
            WHERE attempt_id = $1
                AND ($2 OR progression_state IN (
                    'pending', 'reconciliation_required', 'external_reversal_required'
                ))
        )
        "#,
    )
    .bind(attempt_id.as_uuid())
    .bind(matches!(mode, ManualFailureMode::RetryRenewal))
    .fetch_one(&mut *connection)
    .await
}

async fn update_attempt_for_manual_failure(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
) -> Result<u64, sqlx::Error> {
    let descriptor = evidence.descriptor();
    let avs_response = evidence.avs_response();
    let avs_response = avs_response.as_ref().map(GatewayAvsResponse::as_str);
    let result = sqlx::query(
        r#"
        UPDATE billing_payment_attempts
        SET status = 'failed',
            gateway_transaction_id = $2,
            gateway_payment_method_reference = $3,
            gateway_response = $4,
            gateway_response_code = $5,
            gateway_response_text = $6,
            gateway_condition = $7,
            payment_type = $8,
            card_brand = $9,
            card_last4 = $10,
            card_exp_month = $11,
            card_exp_year = $12,
            gateway_avs_response = $13,
            resolved_at = clock_timestamp(),
            updated_at = clock_timestamp()
        WHERE id = $1 AND status = 'review_required'
        "#,
    )
    .bind(attempt.identity().attempt_id().as_uuid())
    .bind(evidence.transaction_id().map(GatewayTransactionId::expose))
    .bind(
        evidence
            .payment_method_reference()
            .map(GatewayPaymentMethodReference::expose),
    )
    .bind(evidence.response().map(GatewayDiagnostic::expose))
    .bind(evidence.response_code().map(GatewayDiagnostic::expose))
    .bind(evidence.response_text().map(GatewayDiagnostic::expose))
    .bind(evidence.condition().map(GatewayDiagnostic::expose))
    .bind(descriptor.payment_type().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_brand().map(GatewayDiagnostic::expose))
    .bind(
        descriptor
            .card_last_four()
            .map(syrup_rail::CardLastFour::expose),
    )
    .bind(descriptor.card_exp_month())
    .bind(descriptor.card_exp_year())
    .bind(avs_response)
    .execute(&mut *connection)
    .await?;
    Ok(result.rows_affected())
}
