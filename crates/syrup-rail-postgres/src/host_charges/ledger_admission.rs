use sqlx::PgConnection;
use syrup_rail::{
    BillingScopeId, HostChargeTargetId, IdempotencyKey, PaymentAttemptId, SubscriberId,
};
use thiserror::Error;

use crate::processor_charge_persistence::verified_attestation_sql;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostChargeLedgerAdmissionMode {
    Reserve { idempotency_key: IdempotencyKey },
    Submit { attempt_id: PaymentAttemptId },
    Release,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostChargeLedgerAdmissionQuery {
    billing_scope_id: BillingScopeId,
    subscriber_id: SubscriberId,
    target_id: HostChargeTargetId,
    mode: HostChargeLedgerAdmissionMode,
}

impl HostChargeLedgerAdmissionQuery {
    pub const fn new(
        billing_scope_id: BillingScopeId,
        subscriber_id: SubscriberId,
        target_id: HostChargeTargetId,
        mode: HostChargeLedgerAdmissionMode,
    ) -> Self {
        Self {
            billing_scope_id,
            subscriber_id,
            target_id,
            mode,
        }
    }

    pub const fn billing_scope_id(&self) -> BillingScopeId {
        self.billing_scope_id
    }

    pub const fn subscriber_id(&self) -> SubscriberId {
        self.subscriber_id
    }

    pub const fn target_id(&self) -> HostChargeTargetId {
        self.target_id
    }

    pub const fn mode(&self) -> &HostChargeLedgerAdmissionMode {
        &self.mode
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostChargeLedgerAdmission {
    Safe,
    IdempotentContender,
    Unsafe,
}

#[derive(Debug, Error)]
pub enum HostChargeLedgerAdmissionError {
    #[error("host charge ledger admission query failed")]
    Sql(#[from] sqlx::Error),
    #[error("host charge ledger admission returned an invalid result")]
    InvalidResult,
}

const UNVERIFIED_HOST_REVERSAL_EXISTS_SQL: &str = concat!(
    "EXISTS (
        SELECT 1
        FROM billing_payment_attempts AS a
        WHERE a.billing_scope_id = $1
            AND a.subscriber_id = $2
            AND a.host_charge_target_id = $3
            AND a.attempt_kind = 'host_charge'
            AND NOT (
                ($4 = 'reserve' AND a.idempotency_key = $5)
                OR ($4 = 'submit' AND a.id = $6)
            )
            AND a.status = 'failed'
            AND a.resolution_code IN (
                'processor_charge_externally_refunded',
                'processor_charge_externally_voided'
            )
            AND NOT EXISTS (
                SELECT 1
                FROM billing_external_reversal_attestations AS r
                INNER JOIN billing_processor_charges AS c
                    ON c.id = r.processor_charge_id AND c.attempt_id = a.id
                WHERE r.final_resolution_code = a.resolution_code
                    AND r.prior_resolution_code = 'processor_charge_external_reversal_required'
                    AND c.progression_state = 'externally_reversed'
                    AND c.externally_reversed_at IS NOT NULL
                    AND c.state_code = r.prior_resolution_code
                    AND COALESCE(
                        public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
                            = r.gateway_transaction_id,
                        c.charge_role = 'primary'
                    )
                    AND ",
    verified_attestation_sql!("a", "c", "r"),
    "
            )
    )"
);

/// Independent charge writers can attach evidence to any earlier attempt for
/// this target. Fence their foreign-key checks before the host evaluates release.
pub(crate) async fn lock_host_attempts_for_release(
    connection: &mut PgConnection,
    scope: BillingScopeId,
    subscriber: SubscriberId,
    target: HostChargeTargetId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT id FROM billing_payment_attempts
        WHERE billing_scope_id = $1 AND subscriber_id = $2 AND host_charge_target_id = $3
            AND attempt_kind = 'host_charge' ORDER BY id FOR UPDATE",
    )
    .bind(scope.as_uuid())
    .bind(subscriber.as_uuid())
    .bind(target.as_uuid())
    .execute(connection)
    .await?;
    Ok(())
}

/// Checks whether a non-contender failed host-charge attempt on this target
/// still carries an external-reversal closure for a different sale.
pub(crate) async fn target_has_unverified_host_charge_reversal(
    connection: &mut PgConnection,
    query: &HostChargeLedgerAdmissionQuery,
) -> Result<bool, sqlx::Error> {
    let (mode, idempotency_key, attempt_id) = mode_parameters(query.mode());
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {UNVERIFIED_HOST_REVERSAL_EXISTS_SQL}"
    )))
    .bind(query.billing_scope_id().into_uuid())
    .bind(query.subscriber_id().into_uuid())
    .bind(query.target_id().into_uuid())
    .bind(mode)
    .bind(idempotency_key)
    .bind(attempt_id)
    .fetch_one(connection)
    .await
}

pub async fn host_charge_ledger_admission(
    connection: &mut PgConnection,
    query: &HostChargeLedgerAdmissionQuery,
) -> Result<HostChargeLedgerAdmission, HostChargeLedgerAdmissionError> {
    let (mode, idempotency_key, attempt_id) = mode_parameters(query.mode());
    let sql = format!(
        "WITH base AS (
             SELECT billing_host_charge_ledger_admission($1, $2, $3, $4, $5, $6) AS decision
         )
         SELECT CASE
             WHEN base.decision IN ('safe', 'idempotent_contender')
                 AND {UNVERIFIED_HOST_REVERSAL_EXISTS_SQL} THEN 'unsafe'
             ELSE base.decision
         END
         FROM base"
    );
    let result: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(query.billing_scope_id().into_uuid())
        .bind(query.subscriber_id().into_uuid())
        .bind(query.target_id().into_uuid())
        .bind(mode)
        .bind(idempotency_key)
        .bind(attempt_id)
        .fetch_one(connection)
        .await?;

    match result.as_str() {
        "safe" => Ok(HostChargeLedgerAdmission::Safe),
        "idempotent_contender" => Ok(HostChargeLedgerAdmission::IdempotentContender),
        "unsafe" => Ok(HostChargeLedgerAdmission::Unsafe),
        _ => Err(HostChargeLedgerAdmissionError::InvalidResult),
    }
}

fn mode_parameters(
    mode: &HostChargeLedgerAdmissionMode,
) -> (&'static str, Option<&str>, Option<uuid::Uuid>) {
    match mode {
        HostChargeLedgerAdmissionMode::Reserve { idempotency_key } => {
            ("reserve", Some(idempotency_key.expose()), None)
        }
        HostChargeLedgerAdmissionMode::Submit { attempt_id } => {
            ("submit", None, Some(attempt_id.into_uuid()))
        }
        HostChargeLedgerAdmissionMode::Release => ("release", None, None),
    }
}
