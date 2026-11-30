use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Row, Transaction};
use syrup_rail::{
    BillingScopeId, CumulativeRefundCents, GatewayLifecycleAccount, GatewayLifecycleCursorKey,
    GatewayLifecycleEvidence, GatewayLifecycleQuarantine, GatewayLifecycleQuarantineReason,
    GatewayLifecycleState, GatewayOrderId, GatewayTransactionId, GatewayTransactionReport,
    HostChargeTargetId, HostChargeTargetLock, HostChargeTargetTransition,
    HostChargeTargetTransitionKind, PaymentAttemptId, PaymentAttemptKind, SubscriberId,
};
use thiserror::Error;
use uuid::Uuid;

const ROW_LOCK_TIMEOUT: &str = "250ms";
const OPERATION_TIMEOUT: &str = "5s";
const PENDING_RETENTION_SECONDS: i64 = 7 * 24 * 60 * 60;
const PENDING_MAX_CHECKS: i32 = 24;
const PENDING_CLEANUP_BATCH_SIZE: i64 = 500;
const STAGED_APPLICATION_BATCH_SIZE: i64 = 100;
const CANDIDATE_LOCK_RACE_ATTEMPTS: usize = 4;
const INVALID_STORED_STATE: &str = "canonical gateway lifecycle state is invalid";

use crate::{HostChargeTargetError, HostChargeTargetStore};

mod transitions;
use transitions::{LifecycleTransition, lifecycle_refunded_amount, lifecycle_transition};

#[derive(Debug, Error)]
pub enum GatewayLifecycleReconciliationError {
    #[error("gateway lifecycle storage operation failed")]
    Sql(#[from] sqlx::Error),
    #[error("gateway lifecycle account was not found")]
    AccountNotFound,
    #[error("{0}")]
    InvalidState(&'static str),
    #[error(transparent)]
    HostChargeTarget(#[from] HostChargeTargetError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayLifecycleApplyOutcome {
    Applied,
    AlreadySuperseded,
    InvalidRefundEconomics,
    ConflictingLifecycleEvidence,
    HostTargetTransitionSkipped,
    StagedAmbiguous,
    StagedNoMatch,
}

impl GatewayLifecycleApplyOutcome {
    pub const fn applied_count(self) -> u64 {
        if matches!(self, Self::Applied) { 1 } else { 0 }
    }

    /// Counts outcomes whose classification indicates staged evidence.
    ///
    /// This does not distinguish a first insertion from a retry of evidence
    /// that was already staged. [`GatewayLifecycleReconciliationSummary::staged`]
    /// reports only newly staged evidence.
    pub const fn staged_count(self) -> u64 {
        if matches!(self, Self::StagedAmbiguous | Self::StagedNoMatch) {
            1
        } else {
            0
        }
    }

    pub const fn skipped_count(self) -> u64 {
        if matches!(self, Self::HostTargetTransitionSkipped) {
            1
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EvidenceApplication {
    outcome: GatewayLifecycleApplyOutcome,
    newly_staged: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GatewayLifecycleReconciliationSummary {
    applied: u64,
    staged: u64,
    quarantined: u64,
    cleaned: u64,
    skipped: u64,
}

impl GatewayLifecycleReconciliationSummary {
    pub const fn applied(self) -> u64 {
        self.applied
    }

    pub const fn staged(self) -> u64 {
        self.staged
    }

    pub const fn quarantined(self) -> u64 {
        self.quarantined
    }

    pub const fn cleaned(self) -> u64 {
        self.cleaned
    }

    pub const fn skipped(self) -> u64 {
        self.skipped
    }

    fn record_application(&mut self, application: EvidenceApplication) {
        self.applied += application.outcome.applied_count();
        self.staged += u64::from(application.newly_staged);
        self.skipped += application.outcome.skipped_count();
    }
}

#[derive(Clone, Debug)]
struct StoredEvidence {
    transaction_id: Option<String>,
    order_id: Option<String>,
    state: GatewayLifecycleState,
    condition: Option<String>,
    action: Option<String>,
    effective_at: Option<DateTime<Utc>>,
}

impl From<&GatewayLifecycleEvidence> for StoredEvidence {
    fn from(evidence: &GatewayLifecycleEvidence) -> Self {
        Self {
            transaction_id: evidence
                .transaction_id()
                .map(|identifier| identifier.expose().to_owned()),
            order_id: evidence
                .order_id()
                .map(|identifier| identifier.expose().to_owned()),
            state: evidence.state().clone(),
            condition: evidence
                .condition()
                .map(|diagnostic| diagnostic.expose().to_owned()),
            action: evidence
                .action()
                .map(|diagnostic| diagnostic.expose().to_owned()),
            effective_at: evidence
                .effective_at()
                .copied()
                .map(postgres_timestamp_precision),
        }
    }
}

fn postgres_timestamp_precision(value: DateTime<Utc>) -> DateTime<Utc> {
    value - chrono::Duration::nanoseconds(i64::from(value.timestamp_subsec_nanos() % 1_000))
}

#[derive(Debug)]
struct AttemptCandidate {
    id: Uuid,
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    kind: PaymentAttemptKind,
    host_charge_target_id: Option<HostChargeTargetId>,
    amount_cents: i32,
    current_state: GatewayLifecycleState,
    current_lifecycle_at: Option<DateTime<Utc>>,
    current_refunded_amount_cents: i32,
    matched_transaction_id: bool,
    matched_order_id: bool,
}

pub async fn gateway_lifecycle_reconciliation_start(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
    cursor_key: &GatewayLifecycleCursorKey,
) -> Result<Option<DateTime<Utc>>, GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "billing_reconciliation_cursor:{}:{}:{}",
            account.gateway_account_id(),
            account.provider_key(),
            cursor_key
        ))
        .execute(&mut *transaction)
        .await?;
    let row = sqlx::query(
        r#"
        WITH cursor_value AS (
            SELECT (
                SELECT cursors.last_successful_end_at
                FROM billing_reconciliation_cursors cursors
                WHERE cursors.billing_scope_id = $1
                    AND cursors.gateway_account_id = $2
                    AND cursors.provider_key = $3
                    AND cursors.cursor_key = $4
                FOR UPDATE
            ) AS cursor_at
        )
        SELECT cursor_at,
            CASE WHEN cursor_at IS NULL THEN (
                SELECT MIN(COALESCE(attempts.resolved_at, attempts.updated_at))
                FROM billing_payment_attempts attempts
                WHERE attempts.billing_scope_id = $1
                    AND attempts.gateway_account_id = $2
                    AND attempts.status = 'approved'
                    AND (
                        public.billing_canonical_gateway_transaction_id(
                            attempts.gateway_transaction_id
                        ) IS NOT NULL
                        OR attempts.gateway_order_id IS NOT NULL
                    )
            ) END AS first_approved_at
        FROM cursor_value
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(account.provider_key().as_str())
    .bind(cursor_key.as_str())
    .fetch_one(&mut *transaction)
    .await?;
    let cursor_at: Option<DateTime<Utc>> = row.try_get("cursor_at")?;
    let first_approved_at: Option<DateTime<Utc>> = row.try_get("first_approved_at")?;
    transaction.commit().await?;
    Ok(cursor_at.or(first_approved_at))
}

pub async fn save_gateway_lifecycle_reconciliation_cursor(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
    cursor_key: &GatewayLifecycleCursorKey,
    last_successful_end_at: DateTime<Utc>,
) -> Result<(), GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    sqlx::query(
        r#"
        INSERT INTO billing_reconciliation_cursors (
            billing_scope_id,
            gateway_account_id,
            provider_key,
            cursor_key,
            last_successful_end_at
        )
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (gateway_account_id, provider_key, cursor_key) DO UPDATE
        SET last_successful_end_at = GREATEST(
                billing_reconciliation_cursors.last_successful_end_at,
                EXCLUDED.last_successful_end_at
            ),
            updated_at = now()
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(account.provider_key().as_str())
    .bind(cursor_key.as_str())
    .bind(last_successful_end_at)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn reconcile_gateway_transaction_reports(
    pool: &PgPool,
    host_charge_targets: &dyn HostChargeTargetStore,
    account: &GatewayLifecycleAccount,
    reports: Vec<GatewayTransactionReport>,
) -> Result<GatewayLifecycleReconciliationSummary, GatewayLifecycleReconciliationError> {
    let mut summary = GatewayLifecycleReconciliationSummary::default();
    for report in reports {
        match report {
            GatewayTransactionReport::Ignore => {}
            GatewayTransactionReport::Quarantine(quarantine) => {
                record_quarantine(pool, account, &quarantine).await?;
                summary.quarantined += 1;
            }
            GatewayTransactionReport::Evidence(evidence) => {
                let application = apply_or_stage_evidence(
                    pool,
                    host_charge_targets,
                    account,
                    StoredEvidence::from(&evidence),
                    None,
                )
                .await?;
                summary.record_application(application);
            }
        }
    }
    Ok(summary)
}

/// Applies one lifecycle observation.
///
/// If the matched host target refuses a full reversal, the canonical attempt
/// update is rolled back and this first-seen evidence is durably staged before
/// `HostTargetTransitionSkipped` is returned.
pub async fn apply_gateway_lifecycle_evidence(
    pool: &PgPool,
    host_charge_targets: &dyn HostChargeTargetStore,
    account: &GatewayLifecycleAccount,
    evidence: &GatewayLifecycleEvidence,
) -> Result<GatewayLifecycleApplyOutcome, GatewayLifecycleReconciliationError> {
    Ok(apply_or_stage_evidence(
        pool,
        host_charge_targets,
        account,
        StoredEvidence::from(evidence),
        None,
    )
    .await?
    .outcome)
}

pub async fn stage_gateway_lifecycle_evidence(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
    evidence: &GatewayLifecycleEvidence,
) -> Result<(), GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    stage_evidence(&mut transaction, account, &StoredEvidence::from(evidence)).await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn record_gateway_lifecycle_quarantines(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
    quarantines: &[GatewayLifecycleQuarantine],
) -> Result<(), GatewayLifecycleReconciliationError> {
    for quarantine in quarantines {
        record_quarantine(pool, account, quarantine).await?;
    }
    Ok(())
}

pub async fn apply_staged_gateway_lifecycle_evidence(
    pool: &PgPool,
    host_charge_targets: &dyn HostChargeTargetStore,
    account: &GatewayLifecycleAccount,
) -> Result<GatewayLifecycleReconciliationSummary, GatewayLifecycleReconciliationError> {
    let mut summary = GatewayLifecycleReconciliationSummary::default();
    summary.cleaned += cleanup_pending(pool, account).await?;
    record_unactionable_checks(pool, account).await?;
    summary.cleaned += cleanup_pending(pool, account).await?;

    for (pending_id, evidence) in actionable_pending(pool, account).await? {
        let application = apply_or_stage_evidence(
            pool,
            host_charge_targets,
            account,
            evidence,
            Some(pending_id),
        )
        .await?;
        summary.record_application(application);
    }
    Ok(summary)
}

#[cfg(test)]
#[async_trait::async_trait]
pub(crate) trait CandidateReadRaceHook: Send + Sync {
    async fn after_unlocked_candidate_read(&self);
}

enum EvidenceApplicationAttempt {
    Completed(EvidenceApplication),
    RetryTargetLockOrder,
}

async fn apply_or_stage_evidence(
    pool: &PgPool,
    host_charge_targets: &dyn HostChargeTargetStore,
    account: &GatewayLifecycleAccount,
    evidence: StoredEvidence,
    pending_id: Option<Uuid>,
) -> Result<EvidenceApplication, GatewayLifecycleReconciliationError> {
    apply_or_stage_evidence_inner(
        pool,
        host_charge_targets,
        account,
        evidence,
        pending_id,
        #[cfg(test)]
        None,
    )
    .await
}

async fn apply_or_stage_evidence_inner(
    pool: &PgPool,
    host_charge_targets: &dyn HostChargeTargetStore,
    account: &GatewayLifecycleAccount,
    evidence: StoredEvidence,
    pending_id: Option<Uuid>,
    #[cfg(test)] race_hook: Option<&dyn CandidateReadRaceHook>,
) -> Result<EvidenceApplication, GatewayLifecycleReconciliationError> {
    for _ in 0..CANDIDATE_LOCK_RACE_ATTEMPTS {
        match try_apply_or_stage_evidence(
            pool,
            host_charge_targets,
            account,
            &evidence,
            pending_id,
            #[cfg(test)]
            race_hook,
        )
        .await?
        {
            EvidenceApplicationAttempt::Completed(application) => return Ok(application),
            EvidenceApplicationAttempt::RetryTargetLockOrder => continue,
        }
    }
    tracing::warn!(
        target: "syrup_rail::gateway_lifecycle_reconciliation",
        billing_scope_id = %account.billing_scope_id().as_uuid(),
        gateway_account_id = %account.gateway_account_id().as_uuid(),
        "host-charge reversal candidate kept changing across lock-order retries; leaving lifecycle evidence staged"
    );
    let newly_staged = stage_unapplied_evidence(pool, account, &evidence, pending_id).await?;
    Ok(EvidenceApplication {
        outcome: GatewayLifecycleApplyOutcome::HostTargetTransitionSkipped,
        newly_staged,
    })
}

async fn try_apply_or_stage_evidence(
    pool: &PgPool,
    host_charge_targets: &dyn HostChargeTargetStore,
    account: &GatewayLifecycleAccount,
    evidence: &StoredEvidence,
    pending_id: Option<Uuid>,
    #[cfg(test)] race_hook: Option<&dyn CandidateReadRaceHook>,
) -> Result<EvidenceApplicationAttempt, GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    let prelocked_target = if evidence.state.full_reversal_kind().is_some() {
        let unlocked =
            attempt_candidates(&mut transaction, account, evidence, CandidateLookup::Read).await?;
        if let Some(selected_index) = select_attempt_candidate_index(&unlocked) {
            let selected = &unlocked[selected_index];
            if selected.kind == PaymentAttemptKind::HostCharge {
                let target_id = selected.host_charge_target_id.ok_or(
                    GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE),
                )?;
                let lock = HostChargeTargetLock::new(
                    selected.billing_scope_id,
                    selected.subscriber_id,
                    target_id,
                );
                host_charge_targets
                    .lock_target(&mut transaction, lock)
                    .await?;
                Some((selected.id, lock))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(test)]
    if let Some(hook) = race_hook {
        hook.after_unlocked_candidate_read().await;
    }
    let mut candidates = attempt_candidates(
        &mut transaction,
        account,
        evidence,
        CandidateLookup::LockForUpdate,
    )
    .await?;
    let candidate_count = candidates.len();
    let Some(selected_index) = select_attempt_candidate_index(&candidates) else {
        let newly_staged = if pending_id.is_none() {
            stage_evidence(&mut transaction, account, evidence).await?
        } else {
            false
        };
        transaction.commit().await?;
        return Ok(EvidenceApplicationAttempt::Completed(EvidenceApplication {
            outcome: if candidate_count == 0 {
                GatewayLifecycleApplyOutcome::StagedNoMatch
            } else {
                GatewayLifecycleApplyOutcome::StagedAmbiguous
            },
            newly_staged,
        }));
    };
    let candidate = candidates.swap_remove(selected_index);
    if evidence.state.full_reversal_kind().is_some()
        && candidate.kind == PaymentAttemptKind::HostCharge
    {
        let target_id = candidate.host_charge_target_id.ok_or(
            GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE),
        )?;
        let expected_lock = HostChargeTargetLock::new(
            candidate.billing_scope_id,
            candidate.subscriber_id,
            target_id,
        );
        if prelocked_target != Some((candidate.id, expected_lock)) {
            transaction.rollback().await?;
            return Ok(EvidenceApplicationAttempt::RetryTargetLockOrder);
        }
    }
    let transition = lifecycle_transition(
        &candidate.current_state,
        candidate.current_refunded_amount_cents,
        candidate.current_lifecycle_at,
        &evidence.state,
        evidence.effective_at,
        candidate.amount_cents,
    )?;
    let reconciled_at: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *transaction)
        .await?;
    let outcome = match transition {
        LifecycleTransition::Apply {
            refunded_amount_cents,
        } => {
            let result = sqlx::query(
                r#"
                UPDATE billing_payment_attempts
                SET gateway_condition = COALESCE($2, gateway_condition),
                    gateway_lifecycle_status = $3,
                    gateway_lifecycle_action = $4,
                    gateway_lifecycle_at = GREATEST(gateway_lifecycle_at, $5),
                    refunded_amount_cents = $6,
                    gateway_lifecycle_reconciled_at = $7,
                    updated_at = $7
                WHERE id = $1
                    AND billing_scope_id = $8
                    AND gateway_account_id = $9
                "#,
            )
            .bind(candidate.id)
            .bind(evidence.condition.as_deref())
            .bind(lifecycle_status(&evidence.state))
            .bind(evidence.action.as_deref())
            .bind(evidence.effective_at)
            .bind(refunded_amount_cents)
            .bind(reconciled_at)
            .bind(account.billing_scope_id().as_uuid())
            .bind(account.gateway_account_id().as_uuid())
            .execute(&mut *transaction)
            .await?;
            if result.rows_affected() != 1 {
                return Err(GatewayLifecycleReconciliationError::InvalidState(
                    INVALID_STORED_STATE,
                ));
            }
            let target_transition_applied = if let Some(kind) = evidence.state.full_reversal_kind()
                && candidate.kind == PaymentAttemptKind::HostCharge
            {
                let target_id = candidate.host_charge_target_id.ok_or(
                    GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE),
                )?;
                let reversed_at =
                    latest_time(candidate.current_lifecycle_at, evidence.effective_at)
                        .unwrap_or(reconciled_at);
                let target_outcome = host_charge_targets
                    .apply_transition(
                        &mut transaction,
                        HostChargeTargetTransition::new(
                            candidate.billing_scope_id,
                            candidate.subscriber_id,
                            PaymentAttemptId::new(candidate.id),
                            target_id,
                            HostChargeTargetTransitionKind::Reversed { kind },
                            reversed_at,
                        ),
                    )
                    .await?;
                if !target_outcome.is_applied() {
                    tracing::warn!(
                        target: "syrup_rail::gateway_lifecycle_reconciliation",
                        billing_scope_id = %candidate.billing_scope_id.as_uuid(),
                        subscriber_id = %candidate.subscriber_id.as_uuid(),
                        attempt_id = %candidate.id,
                        target_id = %target_id.as_uuid(),
                        ?target_outcome,
                        "host target refused a full-reversal transition; leaving lifecycle evidence unapplied"
                    );
                }
                target_outcome.is_applied()
            } else {
                true
            };
            if target_transition_applied {
                GatewayLifecycleApplyOutcome::Applied
            } else {
                GatewayLifecycleApplyOutcome::HostTargetTransitionSkipped
            }
        }
        LifecycleTransition::AlreadySuperseded => GatewayLifecycleApplyOutcome::AlreadySuperseded,
        LifecycleTransition::InvalidRefundEconomics => {
            GatewayLifecycleApplyOutcome::InvalidRefundEconomics
        }
        LifecycleTransition::ConflictingLifecycleEvidence => {
            GatewayLifecycleApplyOutcome::ConflictingLifecycleEvidence
        }
    };

    match outcome {
        GatewayLifecycleApplyOutcome::Applied | GatewayLifecycleApplyOutcome::AlreadySuperseded => {
            resolve_matching_quarantines(&mut transaction, account, evidence).await?;
        }
        GatewayLifecycleApplyOutcome::InvalidRefundEconomics
        | GatewayLifecycleApplyOutcome::ConflictingLifecycleEvidence => {
            record_quarantine_parts(
                &mut transaction,
                account,
                evidence.transaction_id.as_deref(),
                evidence.order_id.as_deref(),
                GatewayLifecycleQuarantineReason::InvalidRefundEconomics,
            )
            .await?;
        }
        GatewayLifecycleApplyOutcome::HostTargetTransitionSkipped => {
            transaction.rollback().await?;
            // A provider page may advance its cursor after this batch succeeds.
            // Preserve first-seen evidence before allowing later reports to
            // continue; an already-pending row was restored by the rollback.
            let newly_staged =
                stage_unapplied_evidence(pool, account, evidence, pending_id).await?;
            return Ok(EvidenceApplicationAttempt::Completed(EvidenceApplication {
                outcome,
                newly_staged,
            }));
        }
        GatewayLifecycleApplyOutcome::StagedAmbiguous
        | GatewayLifecycleApplyOutcome::StagedNoMatch => unreachable!("handled before selection"),
    }
    if matches!(
        outcome,
        GatewayLifecycleApplyOutcome::Applied
            | GatewayLifecycleApplyOutcome::AlreadySuperseded
            | GatewayLifecycleApplyOutcome::InvalidRefundEconomics
            | GatewayLifecycleApplyOutcome::ConflictingLifecycleEvidence
    ) && let Some(pending_id) = pending_id
    {
        delete_pending(&mut transaction, account, pending_id).await?;
    }
    transaction.commit().await?;
    Ok(EvidenceApplicationAttempt::Completed(EvidenceApplication {
        outcome,
        newly_staged: false,
    }))
}

async fn stage_unapplied_evidence(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
    evidence: &StoredEvidence,
    pending_id: Option<Uuid>,
) -> Result<bool, GatewayLifecycleReconciliationError> {
    if pending_id.is_some() {
        return Ok(false);
    }
    let mut staging = pool.begin().await?;
    set_timeouts(&mut staging).await?;
    ensure_account(&mut staging, account).await?;
    let newly_staged = stage_evidence(&mut staging, account, evidence).await?;
    staging.commit().await?;
    Ok(newly_staged)
}

#[derive(Clone, Copy)]
enum CandidateLookup {
    Read,
    LockForUpdate,
}

fn select_attempt_candidate_index(candidates: &[AttemptCandidate]) -> Option<usize> {
    candidates
        .iter()
        .position(|candidate| candidate.matched_transaction_id)
        .or_else(|| (candidates.len() == 1 && candidates[0].matched_order_id).then_some(0))
}

async fn attempt_candidates(
    transaction: &mut Transaction<'_, Postgres>,
    account: &GatewayLifecycleAccount,
    evidence: &StoredEvidence,
    lookup: CandidateLookup,
) -> Result<Vec<AttemptCandidate>, GatewayLifecycleReconciliationError> {
    let lock_clause = match lookup {
        CandidateLookup::Read => "",
        CandidateLookup::LockForUpdate => "FOR UPDATE OF attempts",
    };
    let query = format!(
        r#"
        SELECT attempts.id,
            attempts.billing_scope_id,
            attempts.subscriber_id,
            attempts.attempt_kind,
            attempts.host_charge_target_id,
            attempts.amount_cents,
            attempts.gateway_lifecycle_status,
            attempts.gateway_lifecycle_at,
            attempts.refunded_amount_cents,
            COALESCE((
                $1::text IS NOT NULL
                AND public.billing_canonical_gateway_transaction_id(
                    attempts.gateway_transaction_id
                ) = $1
            ), false) AS matched_transaction_id,
            COALESCE((
                $2::text IS NOT NULL
                AND (
                    $1::text IS NULL
                    OR public.billing_canonical_gateway_transaction_id(
                        attempts.gateway_transaction_id
                    ) IS NULL
                )
                AND attempts.gateway_order_id = $2
            ), false) AS matched_order_id
        FROM billing_payment_attempts attempts
        WHERE attempts.billing_scope_id = $3
            AND attempts.gateway_account_id = $4
            AND attempts.status = 'approved'
            AND (
                (
                    $1::text IS NOT NULL
                    AND public.billing_canonical_gateway_transaction_id(
                        attempts.gateway_transaction_id
                    ) = $1
                )
                OR (
                    $2::text IS NOT NULL
                    AND (
                        $1::text IS NULL
                        OR public.billing_canonical_gateway_transaction_id(
                            attempts.gateway_transaction_id
                        ) IS NULL
                    )
                    AND attempts.gateway_order_id = $2
                )
            )
        ORDER BY attempts.created_at, attempts.id
        {lock_clause}
        "#
    );
    // Only crate-owned SQL fragments are interpolated; values remain bound below.
    let rows = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(evidence.transaction_id.as_deref())
        .bind(evidence.order_id.as_deref())
        .bind(account.billing_scope_id().as_uuid())
        .bind(account.gateway_account_id().as_uuid())
        .fetch_all(&mut **transaction)
        .await?;
    rows.into_iter()
        .map(|row| {
            let current_refunded_amount_cents = row.try_get("refunded_amount_cents")?;
            let current_state = lifecycle_state_from_parts(
                row.try_get::<String, _>("gateway_lifecycle_status")?
                    .as_str(),
                Some(current_refunded_amount_cents),
            )?;
            Ok(AttemptCandidate {
                id: row.try_get("id")?,
                billing_scope_id: BillingScopeId::new(row.try_get("billing_scope_id")?),
                subscriber_id: SubscriberId::new(row.try_get("subscriber_id")?),
                kind: row
                    .try_get::<String, _>("attempt_kind")?
                    .parse()
                    .map_err(|_| {
                        GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE)
                    })?,
                host_charge_target_id: row
                    .try_get::<Option<Uuid>, _>("host_charge_target_id")?
                    .map(HostChargeTargetId::new),
                amount_cents: row.try_get("amount_cents")?,
                current_state,
                current_lifecycle_at: row.try_get("gateway_lifecycle_at")?,
                current_refunded_amount_cents,
                matched_transaction_id: row.try_get("matched_transaction_id")?,
                matched_order_id: row.try_get("matched_order_id")?,
            })
        })
        .collect()
}

const fn lifecycle_status(state: &GatewayLifecycleState) -> &'static str {
    match state {
        GatewayLifecycleState::Unknown => "unknown",
        GatewayLifecycleState::PendingSettlement => "pending_settlement",
        GatewayLifecycleState::Settled { .. } => "settled",
        GatewayLifecycleState::Voided => "voided",
        GatewayLifecycleState::Refunded { .. } => "refunded",
        GatewayLifecycleState::Chargeback { .. } => "chargeback",
    }
}

fn lifecycle_state_from_parts(
    status: &str,
    refunded: Option<i32>,
) -> Result<GatewayLifecycleState, GatewayLifecycleReconciliationError> {
    let state = match (status, refunded) {
        ("unknown", None | Some(0)) => GatewayLifecycleState::Unknown,
        ("pending_settlement", None | Some(0)) => GatewayLifecycleState::PendingSettlement,
        ("voided", None | Some(0)) => GatewayLifecycleState::Voided,
        ("settled", None | Some(0)) => GatewayLifecycleState::Settled {
            cumulative_refunded_cents: None,
        },
        ("settled", Some(value)) if value > 0 => GatewayLifecycleState::Settled {
            cumulative_refunded_cents: Some(CumulativeRefundCents::new(value).map_err(|_| {
                GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE)
            })?),
        },
        ("refunded", Some(value)) if value > 0 => GatewayLifecycleState::Refunded {
            cumulative_refunded_cents: CumulativeRefundCents::new(value).map_err(|_| {
                GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE)
            })?,
        },
        ("chargeback", None | Some(0)) => GatewayLifecycleState::Chargeback {
            cumulative_refunded_cents: None,
        },
        ("chargeback", Some(value)) if value > 0 => GatewayLifecycleState::Chargeback {
            cumulative_refunded_cents: Some(CumulativeRefundCents::new(value).map_err(|_| {
                GatewayLifecycleReconciliationError::InvalidState(INVALID_STORED_STATE)
            })?),
        },
        _ => {
            return Err(GatewayLifecycleReconciliationError::InvalidState(
                INVALID_STORED_STATE,
            ));
        }
    };
    Ok(state)
}

async fn stage_evidence(
    transaction: &mut Transaction<'_, Postgres>,
    account: &GatewayLifecycleAccount,
    evidence: &StoredEvidence,
) -> Result<bool, GatewayLifecycleReconciliationError> {
    // A successful insert retains this candidate identity; the conflict update
    // retains the existing row's identity. This keeps classification exact in
    // one concurrency-safe statement without inspecting MVCC system columns.
    let candidate_id = Uuid::now_v7();
    let inserted = sqlx::query_scalar::<_, bool>(
        r#"
        INSERT INTO billing_gateway_lifecycle_pending_updates (
            billing_scope_id,
            gateway_account_id,
            gateway_transaction_id,
            gateway_order_id,
            gateway_condition,
            gateway_lifecycle_status,
            gateway_lifecycle_action,
            gateway_lifecycle_at,
            refunded_amount_cents,
            expires_at,
            id
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
            now() + ($10::bigint * interval '1 second'), $11)
        ON CONFLICT (
            gateway_account_id,
            COALESCE(gateway_transaction_id, ''),
            COALESCE(gateway_order_id, ''),
            COALESCE(gateway_condition, ''),
            gateway_lifecycle_status,
            COALESCE(gateway_lifecycle_action, ''),
            COALESCE(gateway_lifecycle_at, '-infinity'),
            COALESCE(refunded_amount_cents, -1)
        ) DO UPDATE SET updated_at = now()
        RETURNING id = $11
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(evidence.transaction_id.as_deref())
    .bind(evidence.order_id.as_deref())
    .bind(evidence.condition.as_deref())
    .bind(lifecycle_status(&evidence.state))
    .bind(evidence.action.as_deref())
    .bind(evidence.effective_at)
    .bind(lifecycle_refunded_amount(&evidence.state))
    .bind(PENDING_RETENTION_SECONDS)
    .bind(candidate_id)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(inserted)
}

async fn record_quarantine(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
    quarantine: &GatewayLifecycleQuarantine,
) -> Result<(), GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    record_quarantine_parts(
        &mut transaction,
        account,
        quarantine
            .transaction_id()
            .map(GatewayTransactionId::expose),
        quarantine.order_id().map(GatewayOrderId::expose),
        quarantine.reason(),
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}

async fn record_quarantine_parts(
    transaction: &mut Transaction<'_, Postgres>,
    account: &GatewayLifecycleAccount,
    transaction_id: Option<&str>,
    order_id: Option<&str>,
    reason: GatewayLifecycleQuarantineReason,
) -> Result<(), GatewayLifecycleReconciliationError> {
    sqlx::query(
        r#"
        INSERT INTO billing_gateway_lifecycle_quarantines (
            billing_scope_id,
            gateway_account_id,
            gateway_transaction_id,
            gateway_order_id,
            reason_code
        )
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (
            gateway_account_id,
            COALESCE(gateway_transaction_id, ''),
            COALESCE(gateway_order_id, ''),
            reason_code
        ) DO UPDATE
        SET last_seen_at = now(),
            occurrence_count = billing_gateway_lifecycle_quarantines.occurrence_count + 1,
            resolved_at = NULL,
            last_operator_alerted_at = CASE
                WHEN billing_gateway_lifecycle_quarantines.resolved_at IS NULL
                    THEN billing_gateway_lifecycle_quarantines.last_operator_alerted_at
                ELSE NULL
            END
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(transaction_id)
    .bind(order_id)
    .bind(reason.as_str())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn resolve_matching_quarantines(
    transaction: &mut Transaction<'_, Postgres>,
    account: &GatewayLifecycleAccount,
    evidence: &StoredEvidence,
) -> Result<(), GatewayLifecycleReconciliationError> {
    sqlx::query(
        r#"
        UPDATE billing_gateway_lifecycle_quarantines
        SET resolved_at = now()
        WHERE billing_scope_id = $1
            AND gateway_account_id = $2
            AND resolved_at IS NULL
            AND (
                (
                    $3::text IS NOT NULL
                    AND public.billing_canonical_gateway_transaction_id(
                        gateway_transaction_id
                    ) = $3
                )
                OR (
                    gateway_transaction_id IS NULL
                    AND gateway_order_id IS NOT NULL
                    AND $4::text IS NOT NULL
                    AND gateway_order_id = $4
                )
            )
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(evidence.transaction_id.as_deref())
    .bind(evidence.order_id.as_deref())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn delete_pending(
    transaction: &mut Transaction<'_, Postgres>,
    account: &GatewayLifecycleAccount,
    pending_id: Uuid,
) -> Result<(), GatewayLifecycleReconciliationError> {
    sqlx::query(
        r#"
        DELETE FROM billing_gateway_lifecycle_pending_updates
        WHERE id = $1
            AND billing_scope_id = $2
            AND gateway_account_id = $3
        "#,
    )
    .bind(pending_id)
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn cleanup_pending(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
) -> Result<u64, GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    let result = sqlx::query(
        r#"
        WITH stale AS MATERIALIZED (
            SELECT pending.id
            FROM billing_gateway_lifecycle_pending_updates pending
            WHERE pending.billing_scope_id = $1
                AND pending.gateway_account_id = $2
                AND pending.expires_at <= now()
            ORDER BY pending.expires_at, pending.first_seen_at, pending.id
            LIMIT $3
            FOR UPDATE SKIP LOCKED
        )
        DELETE FROM billing_gateway_lifecycle_pending_updates pending
        USING stale
        WHERE pending.id = stale.id
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(PENDING_CLEANUP_BATCH_SIZE)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(result.rows_affected())
}

async fn record_unactionable_checks(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
) -> Result<(), GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    sqlx::query(
        r#"
        WITH unactionable AS MATERIALIZED (
            SELECT pending.id
            FROM billing_gateway_lifecycle_pending_updates pending
            CROSS JOIN LATERAL (
                SELECT COUNT(*)::bigint AS candidate_count,
                    COALESCE(BOOL_OR(
                        pending.gateway_transaction_id IS NOT NULL
                        AND public.billing_canonical_gateway_transaction_id(
                            attempts.gateway_transaction_id
                        ) = pending.gateway_transaction_id
                    ), false) AS has_transaction_match
                FROM billing_payment_attempts attempts
                WHERE attempts.billing_scope_id = $1
                    AND attempts.gateway_account_id = $2
                    AND attempts.status = 'approved'
                    AND (
                        (
                            pending.gateway_transaction_id IS NOT NULL
                            AND public.billing_canonical_gateway_transaction_id(
                                attempts.gateway_transaction_id
                            ) = pending.gateway_transaction_id
                        )
                        OR (
                            pending.gateway_order_id IS NOT NULL
                            AND (
                                pending.gateway_transaction_id IS NULL
                                OR public.billing_canonical_gateway_transaction_id(
                                    attempts.gateway_transaction_id
                                ) IS NULL
                            )
                            AND attempts.gateway_order_id = pending.gateway_order_id
                        )
                    )
            ) matches
            WHERE pending.billing_scope_id = $1
                AND pending.gateway_account_id = $2
                AND pending.expires_at > now()
                AND pending.check_count < $3
                AND NOT (matches.has_transaction_match OR matches.candidate_count = 1)
            ORDER BY pending.last_checked_at NULLS FIRST,
                pending.first_seen_at,
                pending.id
            LIMIT $4
            FOR UPDATE OF pending SKIP LOCKED
        )
        UPDATE billing_gateway_lifecycle_pending_updates pending
        SET last_checked_at = now(),
            check_count = pending.check_count + 1
        FROM unactionable
        WHERE pending.id = unactionable.id
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(PENDING_MAX_CHECKS)
    .bind(PENDING_CLEANUP_BATCH_SIZE)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

async fn actionable_pending(
    pool: &PgPool,
    account: &GatewayLifecycleAccount,
) -> Result<Vec<(Uuid, StoredEvidence)>, GatewayLifecycleReconciliationError> {
    let mut transaction = pool.begin().await?;
    set_timeouts(&mut transaction).await?;
    ensure_account(&mut transaction, account).await?;
    let rows = sqlx::query(
        r#"
        SELECT pending.id,
            pending.gateway_transaction_id,
            pending.gateway_order_id,
            pending.gateway_condition,
            pending.gateway_lifecycle_status,
            pending.gateway_lifecycle_action,
            pending.gateway_lifecycle_at,
            pending.refunded_amount_cents
        FROM billing_gateway_lifecycle_pending_updates pending
        CROSS JOIN LATERAL (
            SELECT COUNT(*)::bigint AS candidate_count,
                COALESCE(BOOL_OR(
                    pending.gateway_transaction_id IS NOT NULL
                    AND public.billing_canonical_gateway_transaction_id(
                        attempts.gateway_transaction_id
                    ) = pending.gateway_transaction_id
                ), false) AS has_transaction_match
            FROM billing_payment_attempts attempts
            WHERE attempts.billing_scope_id = $1
                AND attempts.gateway_account_id = $2
                AND attempts.status = 'approved'
                AND (
                    (
                        pending.gateway_transaction_id IS NOT NULL
                        AND public.billing_canonical_gateway_transaction_id(
                            attempts.gateway_transaction_id
                        ) = pending.gateway_transaction_id
                    )
                    OR (
                        pending.gateway_order_id IS NOT NULL
                        AND (
                            pending.gateway_transaction_id IS NULL
                            OR public.billing_canonical_gateway_transaction_id(
                                attempts.gateway_transaction_id
                            ) IS NULL
                        )
                        AND attempts.gateway_order_id = pending.gateway_order_id
                    )
                )
        ) matches
        WHERE pending.billing_scope_id = $1
            AND pending.gateway_account_id = $2
            AND pending.expires_at > now()
            AND (matches.has_transaction_match OR matches.candidate_count = 1)
        ORDER BY pending.first_seen_at, pending.id
        LIMIT $3
        FOR UPDATE OF pending SKIP LOCKED
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(STAGED_APPLICATION_BATCH_SIZE)
    .fetch_all(&mut *transaction)
    .await?;
    let pending = rows
        .into_iter()
        .map(|row| {
            let status: String = row.try_get("gateway_lifecycle_status")?;
            let refunded = row.try_get("refunded_amount_cents")?;
            Ok((
                row.try_get("id")?,
                StoredEvidence {
                    transaction_id: row.try_get("gateway_transaction_id")?,
                    order_id: row.try_get("gateway_order_id")?,
                    state: lifecycle_state_from_parts(&status, refunded)?,
                    condition: row.try_get("gateway_condition")?,
                    action: row.try_get("gateway_lifecycle_action")?,
                    effective_at: row.try_get("gateway_lifecycle_at")?,
                },
            ))
        })
        .collect::<Result<Vec<_>, GatewayLifecycleReconciliationError>>()?;
    transaction.commit().await?;
    Ok(pending)
}

pub(crate) async fn ensure_account(
    transaction: &mut Transaction<'_, Postgres>,
    account: &GatewayLifecycleAccount,
) -> Result<(), GatewayLifecycleReconciliationError> {
    let exists: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM billing_gateway_accounts
            WHERE billing_scope_id = $1
                AND id = $2
                AND provider_key = $3
            FOR KEY SHARE
        )
        "#,
    )
    .bind(account.billing_scope_id().as_uuid())
    .bind(account.gateway_account_id().as_uuid())
    .bind(account.provider_key().as_str())
    .fetch_one(&mut **transaction)
    .await?;
    if exists {
        Ok(())
    } else {
        Err(GatewayLifecycleReconciliationError::AccountNotFound)
    }
}

pub(crate) async fn set_timeouts(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)",
    )
    .bind(ROW_LOCK_TIMEOUT)
    .bind(OPERATION_TIMEOUT)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

fn latest_time(left: Option<DateTime<Utc>>, right: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests;
