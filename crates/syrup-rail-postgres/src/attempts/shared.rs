use super::*;
use std::sync::LazyLock;

pub(super) const BILLING_ROW_LOCK_TIMEOUT: &str = "250ms";
pub(super) const BILLING_OPERATION_TIMEOUT: &str = "5s";
const STANDARD_LOCAL_ATTEMPT_STALE_AFTER_SECONDS: i64 = 30 * 60;
const PAYMENT_METHOD_UPDATE_LOCAL_ATTEMPT_STALE_AFTER_SECONDS: i64 = 3 * 60;
pub(super) const INITIAL_PREPARED_EXPIRED_TEXT: &str =
    "Prepared checkout expired before processor submission.";
pub(super) const INITIAL_BILLING_STATE_CHANGED_TEXT: &str =
    "Checkout was canceled before submission because billing state changed.";
pub(super) const INITIAL_TERMS_CHANGED_TEXT: &str =
    "Checkout was canceled before submission because enrollment terms changed.";
pub(super) const INITIAL_CONFIGURATION_CHANGED_TEXT: &str =
    "Checkout was canceled before submission because payment configuration changed.";
pub(super) const RECOVERY_STATE_CHANGED_TEXT: &str =
    "Subscription recovery was canceled before submission because billing state changed.";
pub(super) const RECOVERY_CONFIGURATION_CHANGED_TEXT: &str =
    "Subscription recovery was canceled before submission because payment configuration changed.";
pub(super) const RECOVERY_PERIOD_EXPIRED_TEXT: &str =
    "Subscription recovery was canceled before submission because its billing period ended.";
pub(super) const RENEWAL_PERIOD_EXPIRED_TEXT: &str =
    "Subscription renewal was canceled before submission because its billing period ended.";
pub(super) const RENEWAL_STATE_CHANGED_TEXT: &str =
    "Subscription renewal was canceled before submission because billing state changed.";
pub(super) const RENEWAL_CONFIGURATION_CHANGED_TEXT: &str =
    "Subscription renewal was canceled before submission because payment configuration changed.";
pub(super) const PAYMENT_METHOD_REPLACEMENT_STATE_CHANGED_TEXT: &str =
    "Payment method replacement was canceled before submission because billing state changed.";
pub(super) const PAYMENT_METHOD_REPLACEMENT_CONFIGURATION_CHANGED_TEXT: &str = "Payment method replacement was canceled before submission because payment configuration changed.";
pub(crate) const STALE_UNSUBMITTED_RENEWAL_TEXT: &str =
    "Subscription renewal was abandoned before gateway submission.";
pub(crate) const STALE_UNSUBMITTED_RECOVERY_TEXT: &str =
    "Subscription recovery was abandoned before gateway submission.";

// Keep account deletion, entitlement and dispatch on the cleanup writer's
// eligibility rule. Inlining preserves each reader's subscriber/period index probes.
macro_rules! with_local_expiry {
    ($statuses:literal, $($query:expr),+ $(,)?) => {
        concat!(
            "WITH attempts_with_local_expiry AS NOT MATERIALIZED (
                 SELECT a.*, (a.status = ANY(", $statuses, "::text[]) AND a.submitted_at IS NULL AND ",
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/attempts/stale_attempt_eligible.sql")),
            ") AS locally_expirable, ",
            $crate::processor_charge_persistence::unverified_failed_reversal_sql!("a"),
            " AS unverified_reversal FROM billing_payment_attempts a) ",
            $($query),+
        )
    };
}
pub(crate) use with_local_expiry;

/// The database policy for attempts that are still wholly local.
///
/// The status classification is global because provider submission and replay
/// disposition do not vary by attempt kind. Only the stale window is
/// kind-specific. Keeping those dimensions separate prevents callers from
/// selecting an arbitrary kind merely to obtain the shared status vocabulary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LocalAttemptPolicy {
    kind: PaymentAttemptKind,
}

static LOCAL_ATTEMPT_EXPIRABLE_STATUS_VALUES: LazyLock<Vec<String>> = LazyLock::new(|| {
    PaymentAttemptStatus::ALL
        .into_iter()
        .filter(|status| LocalAttemptPolicy::is_locally_expirable(*status, None))
        .map(|status| status.as_str().to_owned())
        .collect()
});

impl LocalAttemptPolicy {
    pub(crate) const fn for_kind(kind: PaymentAttemptKind) -> Self {
        Self { kind }
    }

    pub(crate) const fn stale_after_seconds(self) -> i64 {
        match self.kind {
            PaymentAttemptKind::SubscriptionPaymentMethodUpdate => {
                PAYMENT_METHOD_UPDATE_LOCAL_ATTEMPT_STALE_AFTER_SECONDS
            }
            PaymentAttemptKind::HostCharge
            | PaymentAttemptKind::SubscriptionInitial
            | PaymentAttemptKind::SubscriptionRenewal
            | PaymentAttemptKind::SubscriptionRecovery => {
                STANDARD_LOCAL_ATTEMPT_STALE_AFTER_SECONDS
            }
        }
    }

    pub(crate) fn expirable_status_values() -> &'static [String] {
        LOCAL_ATTEMPT_EXPIRABLE_STATUS_VALUES.as_slice()
    }

    /// Whether state permits local expiry once the kind-specific stale window elapses.
    pub(crate) const fn is_locally_expirable(
        status: PaymentAttemptStatus,
        submitted_at: Option<DateTime<Utc>>,
    ) -> bool {
        submitted_at.is_none()
            && matches!(
                status,
                PaymentAttemptStatus::Pending | PaymentAttemptStatus::ReviewRequired
            )
    }
}

/// The immutable first-stage decision for subscriber-initiated preflight.
///
/// Only attempts that may resume or need local repair reach the aggregate-lock
/// stage. A matching canonical replay is complete without mutable subscription
/// context and must not inherit its lock availability.
pub(super) enum ExistingAttemptPreflight {
    Continue,
    IdempotencyConflict,
    ReplayCanonical(Box<PaymentAttempt>),
    RequiresLockedContext,
}

/// Whether a replay can still reach the provider but its requested deployment
/// mode differs from the mode captured by the durable attempt.
///
/// Terminal and locally repairable attempts remain canonical across a service
/// mode change. Only a prepared attempt can be submitted for the first time,
/// so only that state rejects a changed required mode.
pub(crate) fn prepared_replay_required_mode_changed(
    attempt: &PaymentAttempt,
    requested_mode: GatewayAccountMode,
) -> bool {
    attempt.replay_disposition().may_reach_provider()
        && attempt.identity().required_gateway_account_mode() != requested_mode
}

pub(super) async fn preflight_existing_attempt(
    transaction: &mut Transaction<'_, Postgres>,
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    idempotency_key: &IdempotencyKey,
    matches_command: impl FnOnce(&PaymentAttempt) -> bool,
) -> Result<ExistingAttemptPreflight, PaymentAttemptStoreError> {
    let Some(existing) = payment_attempt_by_idempotency(
        transaction,
        billing_scope_id,
        subscriber_id,
        idempotency_key,
        AttemptLookup::Read,
    )
    .await?
    else {
        return Ok(ExistingAttemptPreflight::Continue);
    };
    if !matches_command(&existing) {
        return Ok(ExistingAttemptPreflight::IdempotencyConflict);
    }
    Ok(match existing.replay_disposition() {
        PaymentAttemptReplayDisposition::ReturnCanonical
        | PaymentAttemptReplayDisposition::AwaitPreparedRenewal => {
            ExistingAttemptPreflight::ReplayCanonical(Box::new(existing))
        }
        PaymentAttemptReplayDisposition::ResumePrepared
        | PaymentAttemptReplayDisposition::CheckLocalExpiry => {
            ExistingAttemptPreflight::RequiresLockedContext
        }
    })
}

/// The exact gateway identity a locked database row must still expose before
/// an operation can reserve or submit a provider mutation.
///
/// Database provider keys remain raw values at this boundary: an unexpected
/// persisted value fails closed as a mismatch rather than becoming a new parse
/// error contract.
#[derive(Clone, Copy)]
pub(super) struct ExpectedGatewayIdentity<'a> {
    pub(super) billing_scope_id: BillingScopeId,
    pub(super) gateway_account_id: GatewayAccountId,
    pub(super) gateway_configuration_id: GatewayConfigurationId,
    pub(super) provider_key: &'a GatewayProviderKey,
}

impl<'a> ExpectedGatewayIdentity<'a> {
    pub(super) fn for_gateway(
        billing_scope_id: BillingScopeId,
        expected_gateway_configuration_id: GatewayConfigurationId,
        gateway: &'a syrup_rail::ResolvedGateway,
    ) -> Self {
        Self {
            billing_scope_id,
            gateway_account_id: gateway.gateway_account_id(),
            gateway_configuration_id: expected_gateway_configuration_id,
            provider_key: gateway.provider_key(),
        }
    }

    pub(super) fn from_reservation(
        identity: PaymentAttemptIdentity,
        provider_key: &'a GatewayProviderKey,
    ) -> Self {
        Self {
            billing_scope_id: identity.billing_scope_id(),
            gateway_account_id: identity.gateway_account_id(),
            gateway_configuration_id: identity.gateway_configuration_id(),
            provider_key,
        }
    }

    pub(super) const fn billing_scope_id(&self) -> BillingScopeId {
        self.billing_scope_id
    }

    pub(super) const fn gateway_account_id(&self) -> GatewayAccountId {
        self.gateway_account_id
    }

    pub(super) fn matches_row(
        &self,
        account_id: Uuid,
        configuration_id: Uuid,
        provider_key: &str,
    ) -> bool {
        account_id == self.gateway_account_id.into_uuid()
            && configuration_id == self.gateway_configuration_id.into_uuid()
            && provider_key == self.provider_key.as_str()
    }
}

/// A mutation that depends on both ledgers must see charges committed during lock acquisition.
pub(crate) async fn require_statement_snapshots(
    connection: &mut PgConnection,
) -> Result<(), sqlx::Error> {
    let supported: bool = sqlx::query_scalar(
        "SELECT current_setting('transaction_isolation') IN ('read committed', 'read uncommitted')",
    )
    .fetch_one(connection)
    .await?;
    if supported {
        Ok(())
    } else {
        Err(sqlx::Error::InvalidArgument(
            "payment ledger revalidation requires READ COMMITTED isolation".into(),
        ))
    }
}

pub(crate) async fn set_enrollment_timeouts(
    connection: &mut PgConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)",
    )
    .bind(BILLING_ROW_LOCK_TIMEOUT)
    .bind(BILLING_OPERATION_TIMEOUT)
    .execute(&mut *connection)
    .await?;
    Ok(())
}

pub(crate) async fn lock_subscription_aggregate(
    connection: &mut PgConnection,
    subscriber_id: SubscriberId,
    plan_key: &PlanKey,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text || ':' || $2, 0))")
        .bind(subscriber_id.as_uuid())
        .bind(plan_key.as_str())
        .execute(&mut *connection)
        .await?;
    Ok(())
}

pub(crate) async fn try_lock_subscription_aggregate(
    transaction: &mut Transaction<'_, Postgres>,
    subscriber_id: SubscriberId,
    plan_key: &PlanKey,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended($1::uuid::text || ':' || $2, 0))",
    )
    .bind(subscriber_id.as_uuid())
    .bind(plan_key.as_str())
    .fetch_one(&mut **transaction)
    .await
}

#[derive(Clone, Copy)]
pub(super) enum AttemptLookup {
    Read,
    LockForUpdate,
}

pub(super) async fn payment_attempt_by_idempotency(
    transaction: &mut Transaction<'_, Postgres>,
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    idempotency_key: &IdempotencyKey,
    lookup: AttemptLookup,
) -> Result<Option<PaymentAttempt>, PaymentAttemptStoreError> {
    match lookup {
        AttemptLookup::Read => {
            find_payment_attempt_by_idempotency_in_transaction(
                transaction,
                billing_scope_id,
                subscriber_id,
                idempotency_key,
            )
            .await
        }
        AttemptLookup::LockForUpdate => {
            lock_payment_attempt_by_idempotency_in_transaction(
                transaction,
                billing_scope_id,
                subscriber_id,
                idempotency_key,
            )
            .await
        }
    }
}

pub(crate) async fn lock_initial_attempt_rows(
    transaction: &mut Transaction<'_, Postgres>,
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    plan_key: &PlanKey,
) -> Result<(), sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT id FROM billing_payment_attempts
        WHERE billing_scope_id = $1 AND subscriber_id = $2 AND plan_key = $3
            AND attempt_kind = 'subscription_initial'
        ORDER BY created_at, id FOR UPDATE
        "#,
    )
    .bind(billing_scope_id.as_uuid())
    .bind(subscriber_id.as_uuid())
    .bind(plan_key.as_str())
    .fetch_all(&mut **transaction)
    .await?;
    Ok(())
}

pub(crate) async fn lock_initial_charge_rows(
    transaction: &mut Transaction<'_, Postgres>,
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    plan_key: &PlanKey,
) -> Result<(), sqlx::Error> {
    sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT charges.id
        FROM billing_processor_charges charges
        INNER JOIN billing_payment_attempts attempts ON attempts.id = charges.attempt_id
            AND attempts.gateway_account_id = charges.gateway_account_id AND attempts.gateway_order_id = charges.gateway_order_id
        WHERE attempts.billing_scope_id = $1
            AND attempts.subscriber_id = $2
            AND attempts.plan_key = $3
            AND attempts.attempt_kind = 'subscription_initial'
        ORDER BY charges.observed_at, charges.id
        FOR UPDATE OF charges
        "#,
    )
    .bind(billing_scope_id.as_uuid())
    .bind(subscriber_id.as_uuid())
    .bind(plan_key.as_str())
    .fetch_all(&mut **transaction)
    .await?;
    Ok(())
}

pub(crate) async fn expire_stale_initial_attempts(
    transaction: &mut Transaction<'_, Postgres>,
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    plan_key: &PlanKey,
) -> Result<u64, sqlx::Error> {
    require_statement_snapshots(transaction).await?;
    let policy = LocalAttemptPolicy::for_kind(PaymentAttemptKind::SubscriptionInitial);
    let failed = sqlx::query_scalar::<_, Uuid>(concat!(
        r#"
        WITH expired AS (
        UPDATE billing_payment_attempts AS a
        SET status = 'failed',
            gateway_response_text = COALESCE(gateway_response_text, $4),
            gateway_condition = COALESCE(gateway_condition, 'failed'),
            resolution_code = 'subscription_initial_prepared_attempt_expired',
            resolved_at = clock_timestamp(), updated_at = clock_timestamp()
        WHERE billing_scope_id = $1 AND subscriber_id = $2 AND plan_key = $3
            AND attempt_kind = 'subscription_initial'
            AND status = ANY($5::text[])
            AND "#,
        include_str!("stale_attempt_eligible.sql"),
        r#"
            AND submitted_at IS NULL
            AND created_at <= clock_timestamp()
                - ($6::bigint * interval '1 second')
        RETURNING a.id, OLD.resolution_code AS prior_reason
        ), preserved_charge_reasons AS (
            UPDATE billing_processor_charges c
            SET state_code = expired.prior_reason, progression_state = 'external_reversal_required',
                reconciliation_required_at = NULL,
                external_reversal_required_at = COALESCE(c.external_reversal_required_at, clock_timestamp()),
                updated_at = clock_timestamp()
            FROM expired
            WHERE c.attempt_id = expired.id AND c.charge_role = 'primary'
                AND expired.prior_reason IN ('subscription_initial_current_grant_conflict',
                                             'subscription_initial_current_subscription_conflict')
                AND c.amount_cents > 0
                AND public.billing_canonical_gateway_transaction_id(c.gateway_transaction_id) IS NOT NULL
                AND c.progression_state IN ('pending', 'reconciliation_required', 'external_reversal_required')
                AND (c.state_code IS NULL OR c.state_code IN ('processor_charge_external_reversal_required',
                     'approved_charge_waiting_for_application', 'processor_charge_transaction_identity_required'))
        )
        SELECT id FROM expired
        "#
    ))
    .bind(billing_scope_id.as_uuid())
    .bind(subscriber_id.as_uuid())
    .bind(plan_key.as_str())
    .bind(INITIAL_PREPARED_EXPIRED_TEXT)
    .bind(LocalAttemptPolicy::expirable_status_values())
    .bind(policy.stale_after_seconds())
    .fetch_all(&mut **transaction)
    .await?;
    crate::processor_charges::promote_reversal_charges(transaction, &failed).await?;
    Ok(failed.len() as u64)
}

pub(super) async fn gateway_identity_matches_account(
    transaction: &mut Transaction<'_, Postgres>,
    expected: &ExpectedGatewayIdentity<'_>,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query_as::<_, (Uuid, Uuid, String)>(
        r#"
        SELECT id, gateway_configuration_id, provider_key
        FROM billing_gateway_accounts
        WHERE billing_scope_id = $1 AND id = $2
        FOR SHARE
        "#,
    )
    .bind(expected.billing_scope_id().as_uuid())
    .bind(expected.gateway_account_id().as_uuid())
    .fetch_optional(&mut **transaction)
    .await?;
    Ok(
        row.is_some_and(|(account_id, configuration_id, provider_key)| {
            expected.matches_row(account_id, configuration_id, &provider_key)
        }),
    )
}

pub(super) fn locked_subscription_payment_state(
    subscription_id: SubscriptionId,
    payment_method_id: PaymentMethodId,
    initial_transaction_id: GatewayTransactionId,
    status: SubscriptionStatus,
) -> Result<SubscriptionPaymentStateSnapshot, PaymentAttemptStoreError> {
    SubscriptionPaymentStateSnapshot::new(
        subscription_id,
        payment_method_id,
        initial_transaction_id,
        status,
    )
    .map_err(|_| invalid_state())
}

pub(crate) async fn fail_stale_unsubmitted_payment_method_updates(
    connection: &mut PgConnection,
    subscription_id: SubscriptionId,
) -> Result<(), sqlx::Error> {
    let policy = LocalAttemptPolicy::for_kind(PaymentAttemptKind::SubscriptionPaymentMethodUpdate);
    sqlx::query(
        r#"
        UPDATE billing_payment_attempts
        SET status = 'failed',
            gateway_response_text = COALESCE(
                gateway_response_text,
                'Payment method update was abandoned before gateway submission.'
            ),
            gateway_condition = COALESCE(gateway_condition, 'failed'),
            resolved_at = COALESCE(resolved_at, clock_timestamp()),
            updated_at = clock_timestamp()
        WHERE attempt_kind = 'subscription_payment_method_update'
            AND subscription_id = $1
            AND status = ANY($2::text[])
            AND submitted_at IS NULL
            AND created_at <= clock_timestamp()
                - ($3::bigint * interval '1 second')
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(LocalAttemptPolicy::expirable_status_values())
    .bind(policy.stale_after_seconds())
    .execute(connection)
    .await?;
    Ok(())
}

/// The exact reservation is locked before checking its age. A competing claim
/// can skip other attempts but cannot hide this one from final admission.
pub(super) async fn expire_stale_recurring_context_and_reload(
    transaction: &mut Transaction<'_, Postgres>,
    attempt: &PaymentAttempt,
) -> Result<PaymentAttempt, PaymentAttemptStoreError> {
    let subscription_id = attempt
        .request()
        .target()
        .subscription_id()
        .ok_or_else(invalid_state)?;
    fail_stale_unsubmitted_subscription_charges(transaction, subscription_id).await?;
    reload_payment_attempt(transaction, attempt).await
}

pub(crate) async fn fail_stale_unsubmitted_subscription_charges(
    connection: &mut PgConnection,
    subscription_id: SubscriptionId,
) -> Result<u64, sqlx::Error> {
    let policy = LocalAttemptPolicy::for_kind(PaymentAttemptKind::SubscriptionRenewal);
    let candidates = sqlx::query_scalar::<_, Uuid>(concat!(
        "SELECT id FROM billing_payment_attempts AS a
         WHERE attempt_kind IN ('subscription_renewal', 'subscription_recovery')
             AND subscription_id = $1 AND status = ANY($2) AND submitted_at IS NULL
             AND created_at <= clock_timestamp() - ($3::bigint * interval '1 second')
             AND ",
        include_str!("stale_attempt_eligible.sql"),
        " ORDER BY id FOR UPDATE SKIP LOCKED"
    ))
    .bind(subscription_id.as_uuid())
    .bind(LocalAttemptPolicy::expirable_status_values())
    .bind(policy.stale_after_seconds())
    .fetch_all(&mut *connection)
    .await?;
    fail_locked_stale_subscription_charges(connection, &candidates).await
}

// The charge trigger verifies these immutable account and order dimensions on insert.
// Their composite index covers all charges for a specific order, including sparse evidence.
pub(crate) const LOCK_STALE_CHARGES_SQL: &str =
    "WITH charges AS MATERIALIZED (
         SELECT c.id, c.attempt_id FROM billing_payment_attempts a JOIN billing_processor_charges c
             ON c.gateway_account_id = a.gateway_account_id AND c.gateway_order_id = a.gateway_order_id
                 AND c.attempt_id = a.id
         WHERE a.id = ANY($1)
     ), locked AS MATERIALIZED (
         SELECT c.id FROM charges JOIN billing_processor_charges c ON c.id = charges.id
         ORDER BY c.id FOR UPDATE OF c SKIP LOCKED
     )
     SELECT id FROM unnest($1::uuid[]) AS candidates(id)
     WHERE NOT EXISTS (
         SELECT 1 FROM charges LEFT JOIN locked USING (id)
         WHERE charges.attempt_id = candidates.id AND locked.id IS NULL
     )";

/// The caller holds each stale attempt FOR UPDATE. Freeze existing charges as well
/// before revalidating expiry and promoting retained approvals in the same transaction.
pub(crate) async fn fail_locked_stale_subscription_charges(
    connection: &mut PgConnection,
    ids: &[Uuid],
) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    require_statement_snapshots(connection).await?;
    let eligible = sqlx::query_scalar::<_, Uuid>(LOCK_STALE_CHARGES_SQL)
        .bind(ids)
        .fetch_all(&mut *connection)
        .await?;
    let failed = sqlx::query_scalar::<_, Uuid>(
        concat!("UPDATE billing_payment_attempts AS a
         SET status = 'failed',
             gateway_response_text = CASE attempt_kind WHEN 'subscription_renewal' THEN $2 ELSE $3 END,
             gateway_condition = COALESCE(gateway_condition, 'failed'),
             resolved_at = COALESCE(resolved_at, clock_timestamp()), updated_at = clock_timestamp()
         WHERE id = ANY($1)
             AND ", include_str!("stale_attempt_eligible.sql"), " RETURNING id"),
    )
    .bind(&eligible)
    .bind(STALE_UNSUBMITTED_RENEWAL_TEXT)
    .bind(STALE_UNSUBMITTED_RECOVERY_TEXT)
    .fetch_all(&mut *connection)
    .await?;
    crate::processor_charges::promote_reversal_charges(connection, &failed).await?;
    Ok(failed.len() as u64)
}

pub(super) async fn blocking_subscription_charge_attempt_exists(
    transaction: &mut Transaction<'_, Postgres>,
    subscription_id: SubscriptionId,
) -> Result<bool, sqlx::Error> {
    blocking_subscription_charge_attempt_exists_except(
        transaction,
        subscription_id,
        PaymentAttemptId::new(Uuid::nil()),
    )
    .await
}

pub(super) async fn blocking_subscription_charge_attempt_exists_except(
    transaction: &mut Transaction<'_, Postgres>,
    subscription_id: SubscriptionId,
    excluded_attempt_id: PaymentAttemptId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM billing_payment_attempts AS attempts
            INNER JOIN billing_subscriptions AS subscriptions
                ON subscriptions.id = attempts.subscription_id
            WHERE attempts.subscription_id = $1
                AND attempts.id <> $2
                AND attempts.attempt_kind IN ('subscription_renewal', 'subscription_recovery')
                AND (
                    attempts.status IN ('pending', 'unknown', 'review_required')
                    OR (
                        attempts.status = 'approved'
                        AND attempts.billing_period_start_at = subscriptions.next_renewal_at
                    )
                    OR "#,
        crate::processor_charge_persistence::unverified_failed_reversal_sql!("attempts"),
        r#"
                )
        )
        "#,
    ))
    .bind(subscription_id.as_uuid())
    .bind(excluded_attempt_id.as_uuid())
    .fetch_one(&mut **transaction)
    .await
}

pub(crate) async fn blocking_payment_method_update_exists(
    connection: &mut PgConnection,
    subscription_id: SubscriptionId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM billing_payment_attempts
            WHERE subscription_id = $1
                AND attempt_kind = 'subscription_payment_method_update'
                AND status IN ('pending', 'unknown', 'review_required')
        )
        "#,
    )
    .bind(subscription_id.as_uuid())
    .fetch_one(connection)
    .await
}

#[cfg(test)]
mod replay_disposition_tests {
    use super::*;

    #[test]
    fn local_attempt_state_policy_covers_the_complete_state_matrix() {
        for status in PaymentAttemptStatus::ALL {
            for submitted_at in [None, Some(DateTime::UNIX_EPOCH)] {
                let expected = submitted_at.is_none()
                    && matches!(
                        status,
                        PaymentAttemptStatus::Pending | PaymentAttemptStatus::ReviewRequired
                    );
                assert_eq!(
                    LocalAttemptPolicy::is_locally_expirable(status, submitted_at),
                    expected,
                    "status={status:?} submitted_at={submitted_at:?}",
                );
            }
        }

        assert_eq!(
            LocalAttemptPolicy::expirable_status_values(),
            &["pending", "review_required"],
        );
    }

    #[test]
    fn local_attempt_policy_defines_each_kind_stale_window() {
        for kind in PaymentAttemptKind::ALL {
            let expected = if kind == PaymentAttemptKind::SubscriptionPaymentMethodUpdate {
                3 * 60
            } else {
                30 * 60
            };
            assert_eq!(
                LocalAttemptPolicy::for_kind(kind).stale_after_seconds(),
                expected,
                "kind={kind:?}",
            );
        }
    }
}
