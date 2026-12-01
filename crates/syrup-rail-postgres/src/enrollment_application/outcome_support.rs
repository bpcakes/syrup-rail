use super::*;

/// A decline or return to prepared must serialize with both insertion and
/// identification of the primary sale before deciding whether expiry is final.
pub(super) async fn lock_reservation_for_resolution(
    connection: &mut PgConnection,
    reservation: OutcomeReservation<'_>,
) -> Result<PaymentAttempt, SubscriptionEnrollmentApplicationError> {
    crate::attempts::require_statement_snapshots(connection).await?;
    let identity = reservation.identity();
    let status = sqlx::query_scalar::<_, String>(
        "SELECT status FROM billing_payment_attempts
         WHERE billing_scope_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.attempt_id().as_uuid())
    .fetch_optional(&mut *connection)
    .await?
    .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
        INVALID_APPLICATION_STATE,
    ))?;
    let status = status.parse::<PaymentAttemptStatus>().map_err(|_| {
        SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE)
    })?;
    if status.is_resolvable() {
        sqlx::query(
            "SELECT id FROM billing_processor_charges
             WHERE attempt_id = $1 AND charge_role = 'primary' FOR UPDATE",
        )
        .bind(identity.attempt_id().as_uuid())
        .execute(&mut *connection)
        .await?;
    }
    find_payment_attempt_by_id_on_connection(
        connection,
        identity.billing_scope_id(),
        identity.attempt_id(),
    )
    .await?
    .filter(|attempt| reservation.matches_attempt(attempt))
    .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
        INVALID_APPLICATION_STATE,
    ))
}

/// A late approval can create charge review work while the original renewal or
/// recovery remains terminal dunning history.
pub(super) async fn observe_terminal_subscription_charge(
    connection: &mut PgConnection,
    attempt: PaymentAttempt,
    approved: &syrup_rail::ApprovedProcessorEvidence,
    expired_period_end: Option<DateTime<Utc>>,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let id = record_subscription_approval(
        connection,
        &attempt,
        approved.evidence(),
        expired_period_end,
    )
    .await?;
    subscription_result_after_observation(connection, attempt.identity(), id, approved).await
}

/// A failed or declined recurring attempt stays terminal. Even when only the
/// attempt lock is available, route an identified late sale to reversal review.
async fn record_subscription_approval(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    expired_period_end: Option<DateTime<Utc>>,
) -> Result<Uuid, SubscriptionEnrollmentApplicationError> {
    let observation =
        crate::processor_charges::observe_compensating_charge(connection, attempt, evidence)
            .await?;
    let id = observation.owned_id()?;
    if let ObservedCharge::Owned(charge) = observation
        && charge.parked_for_expired_period()
    {
        if attempt.status().is_resolvable()
            && !attempt_row_records_expiry(attempt)
            && crate::processor_charges::is_attempt_sale(attempt, charge.role, evidence)
        {
            // The charge already proves the permanent park. Keep that evidence available
            // if the attempt writer is still unavailable during this compensation replay.
            sqlx::query("SAVEPOINT syrup_expiry_review")
                .execute(&mut *connection)
                .await?;
            match park_locked_attempt(
                connection,
                attempt,
                charge,
                evidence,
                Some(PaymentResolutionCode::SubscriptionApprovedPeriodExpired),
                PERIOD_EXPIRED_APPROVAL_TEXT,
            )
            .await
            {
                Ok(()) => {}
                Err(
                    SubscriptionEnrollmentApplicationError::Sql(sqlx::Error::Database(_))
                    | SubscriptionEnrollmentApplicationError::Attempt(PaymentAttemptStoreError::Sql(
                        sqlx::Error::Database(_),
                    )),
                ) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT syrup_expiry_review")
                        .execute(&mut *connection)
                        .await?;
                    tracing::warn!(attempt_id = %attempt.identity().attempt_id().as_uuid(), "expiry retained on charge while attempt update is unavailable");
                }
                Err(error) => return Err(error),
            }
            sqlx::query("RELEASE SAVEPOINT syrup_expiry_review")
                .execute(&mut *connection)
                .await?;
        }
        return Ok(id);
    }
    park_observed_approval_if_period_expired(
        connection,
        attempt,
        &observation,
        evidence,
        expired_period_end,
    )
    .await?;
    Ok(id)
}

pub(super) async fn record_subscription_approval_with_retry(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
    evidence: &ProcessorEvidence,
    expiry_policy: syrup_rail::SubscriptionPeriodExpiryPolicy,
) -> Result<Uuid, SubscriptionEnrollmentApplicationError> {
    for attempt_index in 0..APPROVED_EVIDENCE_WRITE_ATTEMPTS {
        let result = async {
            let mut transaction = pool.begin().await?;
            set_application_timeouts(&mut transaction).await?;
            let attempt = lock_expected_reservation_attempt(&mut transaction, reservation).await?;
            let expired_period_end = period_end_for_approval(reservation, &attempt, expiry_policy)?;
            let id = record_subscription_approval(
                &mut transaction,
                &attempt,
                evidence,
                expired_period_end,
            )
            .await?;
            transaction.commit().await?;
            Ok(id)
        }
        .await;
        match result {
            Ok(id) => return Ok(id),
            Err(error)
                if is_retryable_evidence_error(&error)
                    && attempt_index + 1 < APPROVED_EVIDENCE_WRITE_ATTEMPTS =>
            {
                tokio::time::sleep(APPROVED_EVIDENCE_RETRY_DELAY).await;
            }
            Err(error) if is_retryable_evidence_error(&error) => break,
            Err(error) => return Err(error),
        }
    }
    persist_approved_evidence_without_attempt_lock(pool, reservation, evidence, expiry_policy).await
}

fn period_end_for_approval(
    reservation: OutcomeReservation<'_>,
    attempt: &PaymentAttempt,
    expiry_policy: syrup_rail::SubscriptionPeriodExpiryPolicy,
) -> Result<Option<DateTime<Utc>>, SubscriptionEnrollmentApplicationError> {
    if !expiry_policy.rejects_expired_periods() {
        return Ok(None);
    }
    Ok(match reservation {
        OutcomeReservation::Initial(initial) => {
            Some(initial::initial_period_end(attempt, initial)?)
        }
        OutcomeReservation::Recovery(recovery) => Some(*recovery.period().end_at()),
        OutcomeReservation::Renewal(renewal) => Some(*renewal.period().end_at()),
        OutcomeReservation::PaymentMethodReplacement(_) => None,
    })
}

pub(super) async fn persist_approved_evidence_without_attempt_lock(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
    evidence: &ProcessorEvidence,
    expiry_policy: syrup_rail::SubscriptionPeriodExpiryPolicy,
) -> Result<Uuid, SubscriptionEnrollmentApplicationError> {
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    let identity = reservation.identity();
    let attempt = find_payment_attempt_by_id_on_connection(
        &mut transaction,
        identity.billing_scope_id(),
        identity.attempt_id(),
    )
    .await?
    .filter(|attempt| reservation.matches_attempt(attempt))
    .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
        INVALID_APPLICATION_STATE,
    ))?;
    let policy = if let Some(end) = period_end_for_approval(reservation, &attempt, expiry_policy)?
        && crate::period_expiry::period_has_expired_at_database_time(&mut transaction, end).await?
    {
        crate::processor_charges::LockFreeApprovalPolicy::ReverseExpiredPeriod
    } else {
        crate::processor_charges::LockFreeApprovalPolicy::Reconcile
    };
    match crate::processor_charges::retain_approved_charge(
        &mut transaction,
        &attempt,
        evidence,
        policy,
    )
    .await?
    {
        LockFreeApprovedEvidenceOutcome::Persisted(id)
        | LockFreeApprovedEvidenceOutcome::ExactReplay(id) => {
            transaction.commit().await?;
            Ok(id)
        }
        LockFreeApprovedEvidenceOutcome::OwnedByOtherAttempt => {
            Err(SubscriptionEnrollmentApplicationError::InvalidState(
                crate::processor_charges::FOREIGN_APPROVAL,
            ))
        }
        LockFreeApprovedEvidenceOutcome::NotDurable => {
            Err(SubscriptionEnrollmentApplicationError::ApprovedEvidenceNotDurable)
        }
    }
}

/// The host transaction failed. Apply the same terminal charge policy under
/// the subscription aggregate lock as a foreground renewal or recovery.
pub(super) async fn try_park_recurring_approval(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
    approved: &syrup_rail::ApprovedProcessorEvidence,
    message: &'static str,
    expired_period_end: Option<DateTime<Utc>>,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    lock_subscription_aggregate(
        &mut transaction,
        reservation.identity().subscriber_id(),
        reservation.plan_key(),
    )
    .await?;
    let attempt = lock_expected_reservation_attempt(&mut transaction, reservation).await?;
    let result = if attempt.status() == PaymentAttemptStatus::Approved {
        let attempt = crate::processor_charges::observe_applied_charge(
            &mut transaction,
            &attempt,
            approved.evidence(),
        )
        .await?;
        payment_result_for_attempt(&mut transaction, attempt).await?
    } else if attempt.status().is_terminal() {
        observe_terminal_subscription_charge(
            &mut transaction,
            attempt,
            approved,
            expired_period_end,
        )
        .await?
    } else {
        park_compensated_approved_attempt(
            &mut transaction,
            &attempt,
            approved,
            message,
            expired_period_end,
        )
        .await?
    };
    transaction.commit().await?;
    Ok(result)
}

/// Only the matching charge can settle this observation. Both foreground
/// application and compensation read the same persisted disposition.
pub(super) async fn subscription_result_after_observation(
    connection: &mut PgConnection,
    identity: PaymentAttemptIdentity,
    charge_id: Uuid,
    approved: &syrup_rail::ApprovedProcessorEvidence,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let snapshot =
        crate::processor_charges::attempt_with_observed_charge(connection, identity, charge_id)
            .await?;
    match snapshot.observation(approved) {
        Some(observation) => Ok(
            SubscriptionEnrollmentPaymentResult::not_applied_with_observation(
                snapshot.attempt,
                Some(observation),
            )?,
        ),
        None => payment_result_for_attempt(connection, snapshot.attempt).await,
    }
}

/// Persist both dispositions together, then project the same owned charge used
/// by lock-free compensation when forming the foreground result.
pub(super) async fn park_subscription_charge(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    approved: &syrup_rail::ApprovedProcessorEvidence,
    charge: ChargeRecord,
    progression: ProcessorChargeProgression,
    reason: Option<PaymentResolutionCode>,
    message: &'static str,
) -> Result<
    (SubscriptionEnrollmentPaymentResult, Option<BillingEvent>),
    SubscriptionEnrollmentApplicationError,
> {
    if !charge.is_externally_reversed() {
        crate::processor_charges::transition_charge(connection, charge.id, progression, reason)
            .await?;
        park_locked_attempt(
            connection,
            attempt,
            charge,
            approved.evidence(),
            reason,
            message,
        )
        .await?;
    }
    Ok((
        subscription_result_after_observation(connection, attempt.identity(), charge.id, approved)
            .await?,
        None,
    ))
}

/// Record the ownership conflict without copying another attempt's gateway identifiers.
pub(crate) async fn park_foreign_approval(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<PaymentAttempt, SubscriptionEnrollmentApplicationError> {
    if attempt.status().is_terminal() {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            crate::processor_charges::FOREIGN_APPROVAL,
        ));
    }
    persist_attempt_transition(
        connection,
        attempt,
        attempt.state().processor_evidence(),
        AttemptTransition::LateApprovalReview {
            resolution_code: attempt.state().resolution_code(),
            message: Some(FOREIGN_APPROVAL_TEXT),
        },
    )
    .await
    .map_err(map_attempt_transition_error)?;
    Ok(crate::attempts::reload_payment_attempt(connection, attempt).await?)
}

pub(crate) async fn park_locked_attempt(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    charge: ChargeRecord,
    evidence: &ProcessorEvidence,
    resolution_code: Option<PaymentResolutionCode>,
    message: &'static str,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    if charge.is_externally_reversed()
        || ((attempt.status().is_terminal() || resolution_code.is_some())
            && !crate::processor_charges::is_attempt_sale(attempt, charge.role, evidence))
    {
        return Ok(());
    }
    // A generic application failure supplies no new disposition for a charge
    // already parked with a specific reason. Its observation is durable.
    if attempt.status() == PaymentAttemptStatus::ReviewRequired
        && attempt.state().resolution_code().is_some()
        && resolution_code.is_none()
    {
        return Ok(());
    }
    // A late approval is a separate processor observation. Its raw evidence is
    // stored in the charge ledger before callers park the attempt, so replacing
    // an existing attempt snapshot here would either erase a sparse durable
    // identity or manufacture a cross-observation bundle. Only a still-pending
    // attempt without an established gateway reference adopts this observation
    // as its first attempt-level evidence.
    let durable_evidence = attempt.state().processor_evidence();
    let attempt_evidence = if charge.is_unreversed_primary()
        && attempt.status() == PaymentAttemptStatus::Pending
        && !durable_evidence.has_gateway_reference()
    {
        evidence
    } else {
        durable_evidence
    };
    persist_attempt_transition(
        connection,
        attempt,
        attempt_evidence,
        AttemptTransition::LateApprovalReview {
            resolution_code,
            // When the attempt keeps a different observation, keep the operator
            // warning with that historical evidence. An attached approval already
            // has its unmodified response on the attempt and its charge in the ledger.
            message: (attempt_evidence != evidence).then_some(message),
        },
    )
    .await
    .map(|_| ())
    .map_err(map_attempt_transition_error)
}

pub(crate) async fn commit_rate_limit_cooldown(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
    cooldown: RateLimitCooldown,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    // Provider/account backoff protects work beyond this one attempt. Commit it
    // independently before outcome resolution so a concurrent canonical winner,
    // later projection failure, or crash cannot erase an observed throttle. The
    // fail-safe side is conservative pacing; same-key replay can still finish
    // any unresolved application.
    match commit_rate_limit_cooldown_for_operation(
        pool,
        reservation.identity(),
        reservation.provider_key(),
        cooldown,
        RateLimitCooldownOperation::Subscription,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(RateLimitCooldownCommitError::Sql(error)) => Err(error.into()),
        Err(RateLimitCooldownCommitError::MissingProviderCooldown) => Err(
            SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE),
        ),
    }
}

pub(crate) async fn commit_rate_limit_cooldown_for_identity(
    pool: &PgPool,
    identity: PaymentAttemptIdentity,
    provider_key: &GatewayProviderKey,
    cooldown: RateLimitCooldown,
) -> Result<RateLimitCooldownCommitDisposition, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    if !rate_limit_cooldown_identity_is_durable(&mut transaction, identity).await? {
        transaction.rollback().await?;
        return Ok(RateLimitCooldownCommitDisposition::IdentityNotDurable);
    }
    match persist_rate_limit_cooldown(&mut transaction, identity, provider_key, cooldown).await? {
        RateLimitCooldownPersistence::Applied => {
            transaction.commit().await?;
            Ok(RateLimitCooldownCommitDisposition::Applied)
        }
        RateLimitCooldownPersistence::IdentityChanged => {
            transaction.rollback().await?;
            Ok(RateLimitCooldownCommitDisposition::IdentityChanged)
        }
        RateLimitCooldownPersistence::MissingProviderCooldown => {
            transaction.rollback().await?;
            Ok(RateLimitCooldownCommitDisposition::MissingProviderCooldown)
        }
    }
}

pub(crate) async fn commit_rate_limit_cooldown_for_operation(
    pool: &PgPool,
    identity: PaymentAttemptIdentity,
    provider_key: &GatewayProviderKey,
    cooldown: RateLimitCooldown,
    operation: RateLimitCooldownOperation,
) -> Result<(), RateLimitCooldownCommitError> {
    match commit_rate_limit_cooldown_for_identity(pool, identity, provider_key, cooldown).await? {
        RateLimitCooldownCommitDisposition::Applied => Ok(()),
        RateLimitCooldownCommitDisposition::IdentityNotDurable => {
            tracing::warn!(
                target: "syrup_rail::gateway_cooldown",
                billing_scope_id = %identity.billing_scope_id().as_uuid(),
                gateway_account_id = %identity.gateway_account_id().as_uuid(),
                provider_key = provider_key.as_str(),
                ?cooldown,
                "{}",
                operation.identity_not_durable_message()
            );
            Ok(())
        }
        RateLimitCooldownCommitDisposition::IdentityChanged => {
            tracing::warn!(
                target: "syrup_rail::gateway_cooldown",
                billing_scope_id = %identity.billing_scope_id().as_uuid(),
                gateway_account_id = %identity.gateway_account_id().as_uuid(),
                provider_key = provider_key.as_str(),
                ?cooldown,
                "{}",
                operation.identity_changed_message()
            );
            Ok(())
        }
        RateLimitCooldownCommitDisposition::MissingProviderCooldown => {
            tracing::error!(
                target: "syrup_rail::gateway_cooldown",
                billing_scope_id = %identity.billing_scope_id().as_uuid(),
                gateway_account_id = %identity.gateway_account_id().as_uuid(),
                provider_key = provider_key.as_str(),
                ?cooldown,
                "{}",
                operation.missing_provider_message()
            );
            Err(RateLimitCooldownCommitError::MissingProviderCooldown)
        }
    }
}

pub(crate) async fn rate_limit_cooldown_identity_is_durable(
    connection: &mut PgConnection,
    identity: PaymentAttemptIdentity,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM billing_payment_attempts
            WHERE id = $1
                AND billing_scope_id = $2
                AND subscriber_id = $3
                AND gateway_account_id = $4
                AND gateway_configuration_id = $5
                AND required_gateway_account_mode = $6
        )
        "#,
    )
    .bind(identity.attempt_id().as_uuid())
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.subscriber_id().as_uuid())
    .bind(identity.gateway_account_id().as_uuid())
    .bind(identity.gateway_configuration_id().as_uuid())
    .bind(identity.required_gateway_account_mode().as_str())
    .fetch_one(&mut *connection)
    .await
}

pub(crate) async fn persist_rate_limit_cooldown(
    connection: &mut PgConnection,
    identity: PaymentAttemptIdentity,
    provider_key: &GatewayProviderKey,
    cooldown: RateLimitCooldown,
) -> Result<RateLimitCooldownPersistence, sqlx::Error> {
    if cooldown == RateLimitCooldown::Provider {
        return persist_bound_provider_rate_limit_cooldown(
            connection,
            identity.billing_scope_id(),
            identity.gateway_account_id(),
            provider_key,
        )
        .await;
    }
    let result = sqlx::query(
        r#"
        UPDATE billing_gateway_accounts
        SET mutation_rate_limited_until = GREATEST(
                COALESCE(mutation_rate_limited_until, '-infinity'::timestamptz),
                clock_timestamp() + make_interval(secs => $4)
            )
        WHERE id = $1 AND billing_scope_id = $2
            AND gateway_configuration_id = $3
        "#,
    )
    .bind(identity.gateway_account_id().as_uuid())
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.gateway_configuration_id().as_uuid())
    .bind(syrup_rail::GATEWAY_MUTATION_RATE_LIMIT_RETRY_AFTER_SECONDS)
    .execute(&mut *connection)
    .await?;
    Ok(if result.rows_affected() == 1 {
        RateLimitCooldownPersistence::Applied
    } else {
        RateLimitCooldownPersistence::IdentityChanged
    })
}

pub(crate) async fn persist_bound_provider_rate_limit_cooldown(
    connection: &mut PgConnection,
    billing_scope_id: syrup_rail::BillingScopeId,
    gateway_account_id: syrup_rail::GatewayAccountId,
    provider_key: &GatewayProviderKey,
) -> Result<RateLimitCooldownPersistence, sqlx::Error> {
    let current_provider = sqlx::query_scalar::<_, String>(
        r#"
        SELECT provider_key
        FROM billing_gateway_accounts
        WHERE id = $1 AND billing_scope_id = $2
        FOR UPDATE
        "#,
    )
    .bind(gateway_account_id.as_uuid())
    .bind(billing_scope_id.as_uuid())
    .fetch_optional(&mut *connection)
    .await?;
    if current_provider.as_deref() != Some(provider_key.as_str()) {
        return Ok(RateLimitCooldownPersistence::IdentityChanged);
    }
    let result = sqlx::query(
        r#"
        UPDATE billing_gateway_provider_rate_limits AS provider_limits
        SET rate_limited_until = GREATEST(
            provider_limits.rate_limited_until,
            clock_timestamp() + make_interval(secs => $4)
        )
        FROM billing_gateway_accounts AS accounts
        WHERE provider_limits.provider_key = $1
            AND accounts.provider_key = provider_limits.provider_key
            AND accounts.id = $2
            AND accounts.billing_scope_id = $3
        "#,
    )
    .bind(provider_key.as_str())
    .bind(gateway_account_id.as_uuid())
    .bind(billing_scope_id.as_uuid())
    .bind(syrup_rail::GATEWAY_MUTATION_RATE_LIMIT_RETRY_AFTER_SECONDS)
    .execute(&mut *connection)
    .await?;
    Ok(if result.rows_affected() == 1 {
        RateLimitCooldownPersistence::Applied
    } else {
        RateLimitCooldownPersistence::MissingProviderCooldown
    })
}

pub(crate) fn mutation_error_evidence(detail: &GatewayDiagnostic) -> ProcessorEvidence {
    ProcessorEvidence::new(
        None,
        None,
        None,
        None,
        Some(detail.clone()),
        None,
        syrup_rail::GatewayPaymentDescriptor::default(),
    )
}

/// Complete durable policy for a mutation that provably stopped before the
/// provider accepted it.
///
/// Keeping resolution, retry safety, cooldown, and claimed-target release in
/// one exhaustive transform prevents a new error variant from acquiring only
/// part of its required persistence behavior.
///
/// Every provably not-submitted transient outage restores a resumable prepared
/// attempt. Automatic renewal cannot consume that retry classification because
/// it has no prepared-attempt replay path.
#[derive(Clone, Copy)]
pub(crate) struct GatewayNotSubmittedPolicy {
    resolution_code: PaymentResolutionCode,
    retry_safety: GatewayNotSubmittedRetrySafety,
    cooldown: Option<RateLimitCooldown>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GatewayNotSubmittedRetrySafety {
    Terminal,
    RestorePreparedWhenSupported,
}

impl GatewayNotSubmittedPolicy {
    pub(crate) const fn for_error(error: &GatewayNotSubmittedError) -> Self {
        match error {
            GatewayNotSubmittedError::RequestRejected(_) => {
                Self::terminal(PaymentResolutionCode::GatewayRequestRejectedBeforeSubmission)
            }
            GatewayNotSubmittedError::Malformed(_) => {
                Self::terminal(PaymentResolutionCode::GatewayMalformedBeforeSubmission)
            }
            GatewayNotSubmittedError::Configuration(_) => {
                Self::terminal(PaymentResolutionCode::GatewayConfigurationBeforeSubmission)
            }
            GatewayNotSubmittedError::NotTransmitted(_) => {
                Self::retryable(PaymentResolutionCode::GatewayUnavailableBeforeSubmission)
            }
            // An in-band mutation response proves this resolved merchant
            // account was throttled before submission; another account may
            // still submit. NMI's distinct HTTP 429 transport signal is
            // documented as system-wide and indeterminate, so its provider
            // cooldown is handled separately by RateLimitedIndeterminate.
            GatewayNotSubmittedError::RateLimited(_) => Self::throttled(
                PaymentResolutionCode::GatewayAccountRateLimitedBeforeSubmission,
                RateLimitCooldown::Account,
            ),
            GatewayNotSubmittedError::AccountModeMismatch { required, .. } => {
                Self::for_account_mode_mismatch(*required)
            }
            GatewayNotSubmittedError::AccountModeVerification(error) => {
                Self::for_readiness_error(error)
            }
        }
    }

    pub(crate) const fn for_readiness_error(error: &GatewayError) -> Self {
        match error {
            GatewayError::RequestRejected(_) => {
                Self::terminal(PaymentResolutionCode::GatewayRequestRejectedBeforeSubmission)
            }
            GatewayError::Malformed(_) => {
                Self::terminal(PaymentResolutionCode::GatewayMalformedBeforeSubmission)
            }
            GatewayError::Configuration(_) => {
                Self::terminal(PaymentResolutionCode::GatewayConfigurationBeforeSubmission)
            }
            GatewayError::Unavailable(_) => {
                Self::retryable(PaymentResolutionCode::GatewayUnavailableBeforeSubmission)
            }
            // Readiness adapters expose one coarse RateLimited category. NMI's
            // query path collapses its system-wide HTTP 429 and any in-band
            // throttle into that category, so provider scope is the
            // conservative safe policy when the original signal is unavailable.
            GatewayError::RateLimited(_) => Self::throttled(
                PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission,
                RateLimitCooldown::Provider,
            ),
        }
    }

    pub(crate) const fn for_account_mode_mismatch(required: GatewayAccountMode) -> Self {
        Self::terminal(match required {
            GatewayAccountMode::Live => {
                PaymentResolutionCode::GatewayLiveReadinessFailedBeforeSubmission
            }
            GatewayAccountMode::Test => {
                PaymentResolutionCode::GatewayTestReadinessFailedBeforeSubmission
            }
        })
    }

    const fn terminal(resolution_code: PaymentResolutionCode) -> Self {
        Self {
            resolution_code,
            retry_safety: GatewayNotSubmittedRetrySafety::Terminal,
            cooldown: None,
        }
    }

    const fn throttled(
        resolution_code: PaymentResolutionCode,
        cooldown: RateLimitCooldown,
    ) -> Self {
        Self {
            resolution_code,
            retry_safety: GatewayNotSubmittedRetrySafety::Terminal,
            cooldown: Some(cooldown),
        }
    }

    const fn retryable(resolution_code: PaymentResolutionCode) -> Self {
        Self {
            resolution_code,
            retry_safety: GatewayNotSubmittedRetrySafety::RestorePreparedWhenSupported,
            cooldown: None,
        }
    }

    pub(crate) const fn resolution_code(self) -> PaymentResolutionCode {
        self.resolution_code
    }

    pub(crate) const fn cooldown(self) -> Option<RateLimitCooldown> {
        self.cooldown
    }

    /// Whether a flow with a durable prepared replay path should undo its
    /// admission after proving that the provider mutation was not contacted.
    /// Automatic renewal has no such replay path and retains terminal handling.
    pub(crate) const fn restores_prepared_attempt_when_supported(self) -> bool {
        matches!(
            self.retry_safety,
            GatewayNotSubmittedRetrySafety::RestorePreparedWhenSupported
        )
    }
}
