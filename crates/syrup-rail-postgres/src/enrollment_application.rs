use std::{fmt, time::Duration};

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use syrup_rail::{
    BillingEvent, BillingScopeId, GatewayAccountMode, GatewayDiagnostic, GatewayError,
    GatewayNotSubmittedError, GatewayOrderId, GatewayPaymentDiagnostic, GatewayProviderKey,
    PaymentAttempt, PaymentAttemptIdentity, PaymentAttemptKind, PaymentAttemptRequest,
    PaymentAttemptStatus, PaymentMethodId, PaymentResolutionCode, PlanKey,
    ProcessorChargeProgression, ProcessorEvidence, SubscriberId, Subscription,
    SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentPaymentResultBuildError,
    SubscriptionEnrollmentReservation, SubscriptionId, SubscriptionPaymentMethodReplacement,
    SubscriptionRecoveryReservation, SubscriptionRenewalReservation,
};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    BillingTransaction, BillingTransactionError,
    attempts::{
        AttemptApproval, AttemptResolutionStatus, AttemptTransition, BindBillingAddress,
        PaymentAttemptStoreError, find_payment_attempt_by_id_on_connection,
        lock_payment_attempt_for_outcome, lock_subscription_aggregate, persist_attempt_transition,
    },
    processor_charges::{
        ChargeRecord, LockFreeApprovedEvidenceOutcome, ObservedCharge, observe_charge_for_review,
        observe_processor_charge, transition_processor_charge_in_transaction,
    },
    renewal_failure::RenewalFailureStoreError,
    subscription_persistence::{
        SubscriptionPersistenceCodecError, subscription_from_row as decode_subscription_row,
    },
};

mod evidence_identity;
use evidence_identity::FOREIGN_APPROVAL_TEXT;
pub(crate) use evidence_identity::matches_legacy_approval_note;
use evidence_identity::{ADDITIONAL_APPROVED_CHARGE_TEXT, ADDITIONAL_APPROVED_VALIDATION_TEXT};
mod initial;
mod outcome_support;
mod payment_method_replacement;
mod recovery;
mod renewal;

pub(crate) use evidence_identity::{
    processor_identity_conflict_diagnostics, reconcile_non_approved_evidence,
};

pub(crate) use outcome_support::*;

pub(crate) use initial::resolve_non_approved_outcome;
pub use initial::{
    AdmittedSubscriptionEnrollment, SubscriptionEnrollmentAdmissionOutcome,
    SubscriptionEnrollmentProviderResult, admit_subscription_enrollment_submission,
    apply_reconciled_subscription_enrollment_gateway_outcome,
    apply_subscription_enrollment_gateway_outcome, submit_admitted_subscription_enrollment,
};
pub(crate) use payment_method_replacement::resolve_payment_method_replacement_non_approved_outcome;
pub use payment_method_replacement::{
    AdmittedSubscriptionPaymentMethodReplacement,
    SubscriptionPaymentMethodReplacementAdmissionOutcome,
    SubscriptionPaymentMethodReplacementProviderResult,
    admit_subscription_payment_method_replacement,
    apply_reconciled_subscription_payment_method_replacement_gateway_outcome,
    apply_subscription_payment_method_replacement_gateway_outcome,
    submit_admitted_subscription_payment_method_replacement,
};
pub(crate) use recovery::resolve_recovery_non_approved_outcome;
pub use recovery::{
    AdmittedSubscriptionRecovery, SubscriptionRecoveryAdmissionOutcome,
    SubscriptionRecoveryProviderResult, admit_subscription_recovery_submission,
    admit_subscription_recovery_submission_with_transaction,
    apply_reconciled_subscription_recovery_gateway_outcome,
    apply_subscription_recovery_gateway_outcome, submit_admitted_subscription_recovery,
};
pub use renewal::{
    AdmittedSubscriptionRenewal, SubscriptionRenewalAdmissionOutcome,
    SubscriptionRenewalProviderResult, admit_subscription_renewal_submission,
    apply_reconciled_subscription_renewal_gateway_outcome,
    apply_subscription_renewal_gateway_outcome, submit_admitted_subscription_renewal,
};
pub(crate) use renewal::{
    admit_subscription_renewal_submission_with_policy, resolve_renewal_non_approved_outcome,
};

const BILLING_LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const APPROVED_EVIDENCE_WRITE_ATTEMPTS: usize = 3;
const APPROVED_EVIDENCE_RETRY_DELAY: Duration = Duration::from_millis(50);
const APPROVED_APPLICATION_ATTEMPTS: usize = 3;
const INVALID_APPLICATION_STATE: &str = "canonical initial-enrollment application state is invalid";
const CURRENT_SUBSCRIPTION_CONFLICT_TEXT: &str =
    "Approved subscription enrollment conflicts with a current subscription.";
const CURRENT_GRANT_CONFLICT_TEXT: &str =
    "Approved subscription enrollment conflicts with an active subscription grant.";
const INCOMPLETE_APPROVAL_TEXT: &str =
    "Approved subscription enrollment is missing required processor identity.";
const APPROVED_STORAGE_FAILURE_TEXT: &str =
    "Approved subscription enrollment could not be applied; manual review is required.";
const TERMINAL_APPROVAL_RACE_TEXT: &str =
    "Approved processor evidence arrived after the enrollment attempt became terminal.";
const RECOVERY_INCOMPLETE_APPROVAL_TEXT: &str =
    "Approved subscription recovery is missing required processor identity.";
const RECOVERY_APPROVED_STORAGE_FAILURE_TEXT: &str =
    "Approved subscription recovery could not be applied; manual review is required.";
const RECOVERY_STALE_STATE_TEXT: &str = "Approved subscription recovery could not update billing state because the subscription changed.";
const RENEWAL_INCOMPLETE_APPROVAL_TEXT: &str =
    "Approved subscription renewal is missing required processor identity.";
const RENEWAL_APPROVED_STORAGE_FAILURE_TEXT: &str =
    "Approved subscription renewal could not be applied; manual review is required.";
const RENEWAL_STALE_STATE_TEXT: &str = "Approved subscription renewal could not update billing state because the subscription changed.";
const PERIOD_EXPIRED_APPROVAL_TEXT: &str = "Approved subscription payment arrived after its billing period ended; external reversal is required.";
const PAYMENT_METHOD_REPLACEMENT_INCOMPLETE_APPROVAL_TEXT: &str =
    "Approved payment method replacement is missing required processor identity.";
const PAYMENT_METHOD_REPLACEMENT_STORAGE_FAILURE_TEXT: &str =
    "Approved payment method replacement could not be applied; manual review is required.";
const PAYMENT_METHOD_REPLACEMENT_STALE_STATE_TEXT: &str =
    "Approved payment method replacement could not attach because the subscription changed.";

#[derive(Error)]
pub enum SubscriptionEnrollmentApplicationError {
    #[error("subscription enrollment application storage failed")]
    Sql(#[from] sqlx::Error),
    #[error("subscription enrollment attempt storage failed")]
    Attempt(#[from] PaymentAttemptStoreError),
    #[error("host billing transaction failed")]
    Transaction(#[from] BillingTransactionError),
    #[error("host billing event append failed")]
    Event(#[from] crate::BillingEventWriteError),
    #[error("approved subscription enrollment could not be durably applied or parked")]
    ApprovedEvidenceNotDurable,
    #[error("admitted subscription enrollment does not match the submission command or gateway")]
    SubmissionIdentityMismatch,
    #[error("{0}")]
    InvalidState(&'static str),
}

impl From<crate::processor_charges::ProcessorChargeStoreError>
    for SubscriptionEnrollmentApplicationError
{
    fn from(error: crate::processor_charges::ProcessorChargeStoreError) -> Self {
        match error {
            crate::processor_charges::ProcessorChargeStoreError::Sql(error) => Self::Sql(error),
            crate::processor_charges::ProcessorChargeStoreError::Attempt(error) => {
                Self::Attempt(error)
            }
            crate::processor_charges::ProcessorChargeStoreError::InvalidState(message) => {
                Self::InvalidState(message)
            }
        }
    }
}

impl From<RenewalFailureStoreError> for SubscriptionEnrollmentApplicationError {
    fn from(error: RenewalFailureStoreError) -> Self {
        match error {
            RenewalFailureStoreError::Sql(error) => Self::Sql(error),
            RenewalFailureStoreError::Attempt(error) => Self::Attempt(error),
            RenewalFailureStoreError::InvalidState(message) => Self::InvalidState(message),
        }
    }
}

impl From<SubscriptionEnrollmentPaymentResultBuildError>
    for SubscriptionEnrollmentApplicationError
{
    fn from(_: SubscriptionEnrollmentPaymentResultBuildError) -> Self {
        Self::InvalidState(INVALID_APPLICATION_STATE)
    }
}

fn map_subscription_persistence_error(
    error: SubscriptionPersistenceCodecError,
) -> SubscriptionEnrollmentApplicationError {
    match error {
        SubscriptionPersistenceCodecError::RowRead(error) => {
            SubscriptionEnrollmentApplicationError::Sql(error)
        }
        SubscriptionPersistenceCodecError::InvalidState => {
            SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE)
        }
    }
}

pub(crate) fn map_attempt_transition_error(
    error: PaymentAttemptStoreError,
) -> SubscriptionEnrollmentApplicationError {
    match error {
        PaymentAttemptStoreError::Sql(error) => SubscriptionEnrollmentApplicationError::Sql(error),
        PaymentAttemptStoreError::InvalidState(_) => {
            SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE)
        }
    }
}

impl fmt::Debug for SubscriptionEnrollmentApplicationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(_) => formatter.write_str("SubscriptionEnrollmentApplicationError::Sql"),
            Self::Attempt(_) => {
                formatter.write_str("SubscriptionEnrollmentApplicationError::Attempt")
            }
            Self::Transaction(_) => {
                formatter.write_str("SubscriptionEnrollmentApplicationError::Transaction")
            }
            Self::Event(_) => formatter.write_str("SubscriptionEnrollmentApplicationError::Event"),
            Self::ApprovedEvidenceNotDurable => formatter
                .write_str("SubscriptionEnrollmentApplicationError::ApprovedEvidenceNotDurable"),
            Self::SubmissionIdentityMismatch => formatter
                .write_str("SubscriptionEnrollmentApplicationError::SubmissionIdentityMismatch"),
            Self::InvalidState(detail) => formatter
                .debug_tuple("SubscriptionEnrollmentApplicationError::InvalidState")
                .field(detail)
                .finish(),
        }
    }
}

async fn finalize_approved_application(
    mut transaction: Box<dyn BillingTransaction>,
    application: Result<
        (SubscriptionEnrollmentPaymentResult, Option<BillingEvent>),
        SubscriptionEnrollmentApplicationError,
    >,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let (result, event) = match application {
        Ok(application) => application,
        Err(error) => {
            let _ = transaction.rollback().await;
            return Err(error);
        }
    };
    if let Some(event) = event.as_ref()
        && let Err(error) = transaction.append_event(event).await
    {
        let _ = transaction.rollback().await;
        return Err(error.into());
    }
    transaction.commit().await?;
    Ok(result)
}

async fn lock_expected_reservation_attempt(
    connection: &mut PgConnection,
    reservation: OutcomeReservation<'_>,
) -> Result<PaymentAttempt, SubscriptionEnrollmentApplicationError> {
    let identity = reservation.identity();
    let attempt = lock_payment_attempt_for_outcome(
        connection,
        identity.billing_scope_id(),
        identity.attempt_id(),
    )
    .await?
    .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
        INVALID_APPLICATION_STATE,
    ))?;
    if !reservation.matches_attempt(&attempt) {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            INVALID_APPLICATION_STATE,
        ));
    }
    if attempt.status().is_resolvable()
        && attempt.charge_disposition() != syrup_rail::AttemptChargeDisposition::Unobserved
        && let Some(id) = attempt.state().processor_evidence().transaction_id()
        && let Some(reversal) =
            crate::processor_charges::attestation_for_transaction(connection, &attempt, id).await?
    {
        crate::attempts::close_attested_attempt(connection, &attempt, &reversal).await?;
        return Ok(crate::attempts::reload_payment_attempt(connection, &attempt).await?);
    }
    Ok(attempt)
}

async fn recovery_subscription_matches(
    connection: &mut PgConnection,
    reservation: &SubscriptionRecoveryReservation,
) -> Result<bool, SubscriptionEnrollmentApplicationError> {
    let identity = reservation.identity();
    let expected = reservation.expected_state();
    let row = sqlx::query(
        r#"
        SELECT status, payment_method_id, initial_transaction_id, next_renewal_at,
            required_gateway_account_mode
        FROM billing_subscriptions
        WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
            AND gateway_account_id = $4 AND plan_key = $5
        FOR UPDATE
        "#,
    )
    .bind(reservation.subscription_id().as_uuid())
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.subscriber_id().as_uuid())
    .bind(identity.gateway_account_id().as_uuid())
    .bind(reservation.plan_key().as_str())
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let status = row.try_get::<String, _>("status")?;
    let payment_method_id: Uuid = row.try_get("payment_method_id")?;
    let initial_transaction_id: String = row.try_get("initial_transaction_id")?;
    let next_renewal_at: DateTime<Utc> = row.try_get("next_renewal_at")?;
    Ok(status == expected.status().as_str()
        && matches!(status.as_str(), "active" | "past_due")
        && payment_method_id == expected.payment_method_id().into_uuid()
        && syrup_rail::canonical_gateway_transaction_ids_equal(
            &initial_transaction_id,
            expected.initial_transaction_id().expose(),
        )
        && row.try_get::<String, _>("required_gateway_account_mode")?
            == identity.required_gateway_account_mode().as_str()
        && next_renewal_at == *reservation.period().start_at())
}

async fn renewal_subscription_matches(
    connection: &mut PgConnection,
    reservation: &SubscriptionRenewalReservation,
) -> Result<bool, SubscriptionEnrollmentApplicationError> {
    let identity = reservation.identity();
    let expected = reservation.expected_state();
    let row = sqlx::query(
        r#"
        SELECT status, payment_method_id, initial_transaction_id,
            amount_cents, currency, next_renewal_at, required_gateway_account_mode
        FROM billing_subscriptions
        WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
            AND gateway_account_id = $4 AND plan_key = $5
        FOR UPDATE
        "#,
    )
    .bind(reservation.subscription_id().as_uuid())
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.subscriber_id().as_uuid())
    .bind(identity.gateway_account_id().as_uuid())
    .bind(reservation.plan_key().as_str())
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let status = row.try_get::<String, _>("status")?;
    let initial_transaction_id: String = row.try_get("initial_transaction_id")?;
    Ok(status == expected.status().as_str()
        && matches!(status.as_str(), "active" | "past_due")
        && row.try_get::<Uuid, _>("payment_method_id")? == expected.payment_method_id().into_uuid()
        && syrup_rail::canonical_gateway_transaction_ids_equal(
            &initial_transaction_id,
            expected.initial_transaction_id().expose(),
        )
        && row.try_get::<i32, _>("amount_cents")? == reservation.request().amount().cents()
        && row.try_get::<String, _>("currency")?
            == reservation.request().amount().currency().as_str()
        && row.try_get::<String, _>("required_gateway_account_mode")?
            == identity.required_gateway_account_mode().as_str()
        && row.try_get::<DateTime<Utc>, _>("next_renewal_at")? == *reservation.period().start_at())
}

async fn disable_payment_method_if_unreferenced(
    connection: &mut PgConnection,
    payment_method_id: PaymentMethodId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE billing_payment_methods AS methods
        SET status = 'disabled', updated_at = clock_timestamp()
        WHERE methods.id = $1 AND methods.status = 'active'
            AND NOT EXISTS (
                SELECT 1 FROM billing_subscriptions AS subscriptions
                WHERE subscriptions.payment_method_id = methods.id
                    AND subscriptions.status IN ('active', 'past_due')
            )
        "#,
    )
    .bind(payment_method_id.as_uuid())
    .execute(connection)
    .await?;
    Ok(())
}

async fn advance_subscription_discount_after_successful_charge(
    connection: &mut PgConnection,
    subscription_id: SubscriptionId,
    plan_key: &PlanKey,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    let row = sqlx::query(
        r#"
        SELECT duration, status, periods_total, periods_applied, base_amount_cents
        FROM billing_subscription_discounts
        WHERE subscription_id = $1 AND plan_key = $2
        FOR UPDATE
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(plan_key.as_str())
    .fetch_optional(&mut *connection)
    .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let duration: String = row.try_get("duration")?;
    let status: String = row.try_get("status")?;
    if status == "completed" {
        return Ok(());
    }
    let periods_applied: i32 = row.try_get("periods_applied")?;
    if duration == "indefinite" {
        match periods_applied {
            0 => {
                sqlx::query(
                    r#"
                    UPDATE billing_subscription_discounts
                    SET periods_applied = 1
                    WHERE subscription_id = $1 AND plan_key = $2
                        AND status = 'active' AND periods_applied = 0
                    "#,
                )
                .bind(subscription_id.as_uuid())
                .bind(plan_key.as_str())
                .execute(&mut *connection)
                .await?;
                return Ok(());
            }
            1 => return Ok(()),
            _ => {
                return Err(SubscriptionEnrollmentApplicationError::InvalidState(
                    INVALID_APPLICATION_STATE,
                ));
            }
        }
    }
    if duration != "limited_months" {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            INVALID_APPLICATION_STATE,
        ));
    }
    let periods_total: i32 = row.try_get("periods_total")?;
    if periods_applied >= periods_total {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            INVALID_APPLICATION_STATE,
        ));
    }
    let next_periods_applied = periods_applied + 1;
    let completed = next_periods_applied == periods_total;
    sqlx::query(
        r#"
        UPDATE billing_subscription_discounts
        SET periods_applied = $3,
            status = CASE WHEN $4 THEN 'completed' ELSE 'active' END,
            completed_at = CASE WHEN $4 THEN clock_timestamp() ELSE NULL END
        WHERE subscription_id = $1 AND plan_key = $2
        "#,
    )
    .bind(subscription_id.as_uuid())
    .bind(plan_key.as_str())
    .bind(next_periods_applied)
    .bind(completed)
    .execute(&mut *connection)
    .await?;
    if completed {
        let base_amount_cents: i32 = row.try_get("base_amount_cents")?;
        sqlx::query(
            "UPDATE billing_subscriptions SET amount_cents = $2, updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(subscription_id.as_uuid())
        .bind(base_amount_cents)
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutcomeResolutionBoundary {
    Prepared,
    AdmittedNotSubmitted,
    Submitted,
}

impl OutcomeResolutionBoundary {
    pub(crate) const fn permits(self, attempt: &PaymentAttempt) -> bool {
        use syrup_rail::{ApprovalPark, PaymentAttemptPhase};
        match self {
            Self::Prepared => attempt.is_prepared_for_submission(),
            _ if matches!(
                attempt.phase(),
                PaymentAttemptPhase::ParkedApproval(ApprovalPark::ExpiredPeriod)
            ) =>
            {
                false
            }
            Self::AdmittedNotSubmitted => {
                matches!(attempt.phase(), PaymentAttemptPhase::SubmittedPending)
            }
            Self::Submitted => attempt.status().is_resolvable(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RateLimitCooldown {
    Account,
    Provider,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RateLimitCooldownPersistence {
    Applied,
    IdentityChanged,
    MissingProviderCooldown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RateLimitCooldownCommitDisposition {
    Applied,
    IdentityNotDurable,
    IdentityChanged,
    MissingProviderCooldown,
}

#[derive(Clone, Copy)]
pub(crate) enum RateLimitCooldownOperation {
    Subscription,
    HostCharge,
}

impl RateLimitCooldownOperation {
    const fn identity_not_durable_message(self) -> &'static str {
        match self {
            Self::Subscription => {
                "skipped cooldown for a gateway identity that is no longer authoritative"
            }
            Self::HostCharge => {
                "skipped host-charge cooldown for a gateway identity that is no longer authoritative"
            }
        }
    }

    const fn identity_changed_message(self) -> &'static str {
        match self {
            Self::Subscription => "skipped cooldown after the gateway account identity changed",
            Self::HostCharge => {
                "skipped host-charge cooldown after the gateway account identity changed"
            }
        }
    }

    const fn missing_provider_message(self) -> &'static str {
        match self {
            Self::Subscription => {
                "provider-scoped cooldown storage is missing; leaving the canonical attempt unresolved"
            }
            Self::HostCharge => {
                "provider-scoped cooldown storage is missing; leaving the canonical host-charge attempt unresolved"
            }
        }
    }
}

pub(crate) enum RateLimitCooldownCommitError {
    Sql(sqlx::Error),
    MissingProviderCooldown,
}

impl From<sqlx::Error> for RateLimitCooldownCommitError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReservationOperation {
    Initial,
    Recovery,
    Renewal,
    PaymentMethodReplacement,
}

impl ReservationOperation {
    const fn expected_kind(self) -> PaymentAttemptKind {
        match self {
            Self::Initial => PaymentAttemptKind::SubscriptionInitial,
            Self::Recovery => PaymentAttemptKind::SubscriptionRecovery,
            Self::Renewal => PaymentAttemptKind::SubscriptionRenewal,
            Self::PaymentMethodReplacement => PaymentAttemptKind::SubscriptionPaymentMethodUpdate,
        }
    }

    const fn preserves_review_required_for_unknown(self) -> bool {
        matches!(self, Self::PaymentMethodReplacement)
    }
}

/// A closed, secret-free view of the durable terms used while applying a
/// provider outcome. It keeps each operation's matching rule explicit while
/// sharing only the common locking and cooldown mechanics.
#[derive(Clone, Copy)]
pub(crate) enum OutcomeReservation<'a> {
    Initial(&'a SubscriptionEnrollmentReservation),
    Recovery(&'a SubscriptionRecoveryReservation),
    Renewal(&'a SubscriptionRenewalReservation),
    PaymentMethodReplacement(&'a SubscriptionPaymentMethodReplacement),
}

impl<'a> OutcomeReservation<'a> {
    const fn operation(self) -> ReservationOperation {
        match self {
            Self::Initial(_) => ReservationOperation::Initial,
            Self::Recovery(_) => ReservationOperation::Recovery,
            Self::Renewal(_) => ReservationOperation::Renewal,
            Self::PaymentMethodReplacement(_) => ReservationOperation::PaymentMethodReplacement,
        }
    }

    const fn identity(self) -> PaymentAttemptIdentity {
        match self {
            Self::Initial(reservation) => reservation.identity(),
            Self::Recovery(reservation) => reservation.identity(),
            Self::Renewal(reservation) => reservation.identity(),
            Self::PaymentMethodReplacement(reservation) => reservation.identity(),
        }
    }

    const fn plan_key(self) -> &'a PlanKey {
        match self {
            Self::Initial(reservation) => reservation.plan_key(),
            Self::Recovery(reservation) => reservation.plan_key(),
            Self::Renewal(reservation) => reservation.plan_key(),
            Self::PaymentMethodReplacement(reservation) => reservation.plan_key(),
        }
    }

    const fn provider_key(self) -> &'a GatewayProviderKey {
        match self {
            Self::Initial(reservation) => reservation.provider_key(),
            Self::Recovery(reservation) => reservation.provider_key(),
            Self::Renewal(reservation) => reservation.provider_key(),
            Self::PaymentMethodReplacement(reservation) => reservation.provider_key(),
        }
    }

    const fn expected_kind(self) -> PaymentAttemptKind {
        self.operation().expected_kind()
    }

    const fn prepared_attempt_replay(self) -> PreparedAttemptReplay {
        if self.expected_kind().supports_prepared_replay() {
            PreparedAttemptReplay::Supported
        } else {
            PreparedAttemptReplay::Unsupported
        }
    }

    fn expected_attempt(self) -> ReservationAttemptExpectation<'a> {
        match self {
            Self::Initial(reservation) => ReservationAttemptExpectation::Initial {
                identity: reservation.identity(),
                plan_key: reservation.plan_key(),
                gateway_order_id: reservation.gateway_order_id(),
            },
            Self::Recovery(reservation) => ReservationAttemptExpectation::SubscriptionRequest {
                identity: reservation.identity(),
                kind: self.expected_kind(),
                request: reservation.request(),
            },
            Self::Renewal(reservation) => ReservationAttemptExpectation::SubscriptionRequest {
                identity: reservation.identity(),
                kind: self.expected_kind(),
                request: reservation.request(),
            },
            Self::PaymentMethodReplacement(reservation) => {
                ReservationAttemptExpectation::SubscriptionRequest {
                    identity: reservation.identity(),
                    kind: self.expected_kind(),
                    request: reservation.request(),
                }
            }
        }
    }

    fn matches_attempt(self, attempt: &PaymentAttempt) -> bool {
        self.expected_attempt().matches(attempt)
    }
}

/// Initial enrollment preserves its historical application match: identity,
/// kind, plan, and gateway order. Later reservations also carry the immutable
/// request fingerprint, idempotency key and financial dimensions.
enum ReservationAttemptExpectation<'a> {
    Initial {
        identity: PaymentAttemptIdentity,
        plan_key: &'a PlanKey,
        gateway_order_id: &'a GatewayOrderId,
    },
    SubscriptionRequest {
        identity: PaymentAttemptIdentity,
        kind: PaymentAttemptKind,
        request: &'a PaymentAttemptRequest,
    },
}

impl ReservationAttemptExpectation<'_> {
    const fn expected_kind(&self) -> PaymentAttemptKind {
        match self {
            Self::Initial { .. } => PaymentAttemptKind::SubscriptionInitial,
            Self::SubscriptionRequest { kind, .. } => *kind,
        }
    }

    fn matches(&self, attempt: &PaymentAttempt) -> bool {
        match self {
            Self::Initial {
                identity,
                plan_key,
                gateway_order_id,
            } => {
                attempt.identity() == *identity
                    && attempt.kind() == self.expected_kind()
                    && attempt.request().target().plan_key() == Some(*plan_key)
                    && attempt.request().gateway_order_id() == *gateway_order_id
            }
            Self::SubscriptionRequest {
                identity,
                kind,
                request,
            } => {
                if attempt.identity() != *identity || attempt.kind() != *kind {
                    return false;
                }
                if !attempt.status().is_terminal() {
                    return attempt.request() == *request;
                }
                // A completed attempt may contain the applied method and scrubbed contact.
                // Its reserved subscription snapshot and financial identity stay immutable.
                (attempt.request().billing_contact().is_empty()
                    || attempt.request().billing_contact() == request.billing_contact())
                    && attempt.request().fingerprint() == request.fingerprint()
                    && attempt.request().idempotency_key() == request.idempotency_key()
                    && attempt.request().amount() == request.amount()
                    && attempt.request().gateway_order_id() == request.gateway_order_id()
                    && attempt.request().target().plan_key() == request.target().plan_key()
                    && attempt.request().target().subscription_id()
                        == request.target().subscription_id()
                    && attempt.request().target().period() == request.target().period()
                    && attempt.request().target().payment_method_update_snapshot()
                        == request.target().payment_method_update_snapshot()
                    && attempt
                        .request()
                        .target()
                        .subscription_payment_state_snapshot()
                        == request.target().subscription_payment_state_snapshot()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutcomeResolutionKind {
    NonApproved,
    Unknown,
}

/// Typed durable resolution inputs. This separates a provider outcome's
/// status/code/cooldown/boundary from the mechanics that persist it.
#[derive(Clone, Copy)]
pub(crate) struct OutcomeResolutionCommand {
    kind: OutcomeResolutionKind,
    status: AttemptResolutionStatus,
    resolution_code: Option<PaymentResolutionCode>,
    cooldown: Option<RateLimitCooldown>,
    boundary: OutcomeResolutionBoundary,
}

impl OutcomeResolutionCommand {
    pub(crate) const fn non_approved(
        status: AttemptResolutionStatus,
        resolution_code: Option<PaymentResolutionCode>,
        cooldown: Option<RateLimitCooldown>,
        boundary: OutcomeResolutionBoundary,
    ) -> Self {
        Self {
            kind: OutcomeResolutionKind::NonApproved,
            status,
            resolution_code,
            cooldown,
            boundary,
        }
    }

    const fn unknown(cooldown: Option<RateLimitCooldown>) -> Self {
        Self {
            kind: OutcomeResolutionKind::Unknown,
            status: AttemptResolutionStatus::Unknown,
            resolution_code: None,
            cooldown,
            boundary: OutcomeResolutionBoundary::Submitted,
        }
    }

    fn resolved_status(
        self,
        operation: ReservationOperation,
        current: PaymentAttemptStatus,
    ) -> AttemptResolutionStatus {
        if self.kind == OutcomeResolutionKind::Unknown
            && operation.preserves_review_required_for_unknown()
            && current == PaymentAttemptStatus::ReviewRequired
        {
            AttemptResolutionStatus::ReviewRequired
        } else {
            self.status
        }
    }

    fn clears_submitted_at(self) -> bool {
        self.boundary == OutcomeResolutionBoundary::AdmittedNotSubmitted
    }

    fn records_pending_evidence(self, status: AttemptResolutionStatus) -> bool {
        self.kind == OutcomeResolutionKind::Unknown
            && status != AttemptResolutionStatus::ReviewRequired
    }

    fn marks_renewal_past_due(self, status: AttemptResolutionStatus) -> bool {
        self.boundary == OutcomeResolutionBoundary::Submitted
            && matches!(
                status,
                AttemptResolutionStatus::Declined | AttemptResolutionStatus::Failed
            )
    }
}

pub(crate) struct OutcomeApplication {
    payment: SubscriptionEnrollmentPaymentResult,
    applied: bool,
    prepared_attempt_replay: PreparedAttemptReplay,
}

impl OutcomeApplication {
    pub(crate) fn into_payment(self) -> SubscriptionEnrollmentPaymentResult {
        self.payment
    }

    fn should_surface_not_submitted(&self, policy: GatewayNotSubmittedPolicy) -> bool {
        self.applied
            || should_surface_prepared_not_submitted(
                self.payment.attempt(),
                policy,
                self.prepared_attempt_replay,
            )
    }
}

pub(crate) fn append_subscription_observation_diagnostics(
    result: SubscriptionEnrollmentPaymentResult,
    diagnostics: &[GatewayPaymentDiagnostic],
) -> SubscriptionEnrollmentPaymentResult {
    let mut combined = result.observation_diagnostics().to_vec();
    combined.extend_from_slice(diagnostics);
    result.with_observation_diagnostics(combined)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PreparedAttemptReplay {
    Supported,
    Unsupported,
}

pub(crate) fn should_surface_prepared_not_submitted(
    attempt: &PaymentAttempt,
    policy: GatewayNotSubmittedPolicy,
    prepared_attempt_replay: PreparedAttemptReplay,
) -> bool {
    prepared_attempt_replay == PreparedAttemptReplay::Supported
        && policy.restores_prepared_attempt_when_supported()
        && attempt.is_prepared_for_submission()
}

async fn resolve_pool_outcome(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
    evidence: &ProcessorEvidence,
    resolution: OutcomeResolutionCommand,
) -> Result<OutcomeApplication, SubscriptionEnrollmentApplicationError> {
    let identity = reservation.identity();
    if let Some(cooldown) = resolution.cooldown {
        commit_rate_limit_cooldown(pool, reservation, cooldown).await?;
    }
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    lock_subscription_aggregate(
        &mut transaction,
        identity.subscriber_id(),
        reservation.plan_key(),
    )
    .await?;
    let attempt = lock_reservation_for_resolution(&mut transaction, reservation).await?;
    let application =
        resolve_locked_outcome(&mut transaction, reservation, attempt, evidence, resolution)
            .await?;
    transaction.commit().await?;
    Ok(application)
}

pub(crate) fn same_processor_transaction(
    attempt: &PaymentAttempt,
    observed: &ProcessorEvidence,
) -> bool {
    let persisted = attempt.state().processor_evidence().transaction_id();
    persisted.is_some() && persisted == observed.transaction_id()
}

/// Stops a conflicting approval before it can replace the durable identity or
/// mutate subscription state. The newly observed charge remains traceable for
/// operator reconciliation while the canonical attempt stays unresolved.
pub(crate) async fn stop_conflicting_subscription_approval(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    approval: &syrup_rail::ApprovedProcessorEvidence,
) -> Result<
    (
        Option<SubscriptionEnrollmentPaymentResult>,
        Vec<GatewayPaymentDiagnostic>,
    ),
    SubscriptionEnrollmentApplicationError,
> {
    let observed = approval.evidence();
    let diagnostics = processor_identity_conflict_diagnostics(attempt, observed);
    if diagnostics.is_empty() {
        return Ok((None, diagnostics));
    }
    if !attempt.status().is_resolvable() && attempt.status() != PaymentAttemptStatus::Approved {
        return Ok((None, diagnostics));
    }
    if attempt.status() == PaymentAttemptStatus::Approved
        && same_processor_transaction(attempt, observed)
    {
        let payment = payment_result_for_attempt(connection, attempt.clone()).await?;
        return Ok((
            Some(payment.with_observation_diagnostics(diagnostics)),
            Vec::new(),
        ));
    }
    let progression = if attempt.status().is_resolvable() || attempt.request().amount().cents() == 0
    {
        ProcessorChargeProgression::ReconciliationRequired
    } else {
        ProcessorChargeProgression::ExternalReversalRequired
    };
    let observation = observe_charge_for_review(connection, attempt, observed, progression).await?;
    let payment = match observation {
        ObservedCharge::Owned(charge) => {
            subscription_result_after_observation(
                connection,
                attempt.identity(),
                charge.id,
                approval,
            )
            .await?
        }
        ObservedCharge::OwnedByOtherAttempt => {
            payment_result_for_attempt(connection, attempt.clone()).await?
        }
    };
    Ok((
        Some(payment.with_observation_diagnostics(diagnostics)),
        Vec::new(),
    ))
}

async fn resolve_locked_outcome(
    connection: &mut PgConnection,
    reservation: OutcomeReservation<'_>,
    attempt: PaymentAttempt,
    evidence: &ProcessorEvidence,
    mut resolution: OutcomeResolutionCommand,
) -> Result<OutcomeApplication, SubscriptionEnrollmentApplicationError> {
    let applied = resolution.boundary.permits(&attempt);
    let reconciled = reconcile_non_approved_evidence(&attempt, evidence);
    let diagnostics = reconciled.identity_conflict_diagnostics();
    if reconciled.has_identity_conflict() {
        resolution = OutcomeResolutionCommand::unknown(None);
    }
    let evidence = &reconciled.evidence;
    let prepared_attempt_replay = reservation.prepared_attempt_replay();
    if applied {
        let status = resolution.resolved_status(reservation.operation(), attempt.status());
        let reversal = persist_attempt_transition(
            connection,
            &attempt,
            evidence,
            AttemptTransition::Resolved {
                status,
                resolution_code: resolution.resolution_code,
            },
        )
        .await
        .map_err(map_attempt_transition_error)?;
        if reversal.is_none() && resolution.clears_submitted_at() {
            clear_resolved_attempt_submission(connection, &attempt).await?;
        }
        if reversal.is_none()
            && resolution.records_pending_evidence(status)
            && evidence.indicates_approved_payment()
        {
            observe_processor_charge(
                connection,
                &attempt,
                evidence,
                ProcessorChargeProgression::Pending,
            )
            .await?;
        }
    }
    let result = append_subscription_observation_diagnostics(
        payment_result_for_reservation_attempt(connection, reservation).await?,
        &diagnostics,
    );
    Ok(OutcomeApplication {
        payment: result,
        applied,
        prepared_attempt_replay,
    })
}

/// Atomically returns an admitted-but-unsubmitted attempt to its prepared
/// state when a control-plane check proves that the mutation endpoint was not
/// contacted. Concurrent terminal outcomes remain canonical.
async fn restore_admitted_attempt_for_retry(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
) -> Result<OutcomeApplication, SubscriptionEnrollmentApplicationError> {
    // Subscriber reservations share this lock/result projection; host charges
    // intentionally use their own domain wrapper around the same atomic
    // submitted-at restoration primitive.
    let identity = reservation.identity();
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    lock_subscription_aggregate(
        &mut transaction,
        identity.subscriber_id(),
        reservation.plan_key(),
    )
    .await?;
    let attempt = lock_reservation_for_resolution(&mut transaction, reservation).await?;
    let restored = restore_prepared_attempt_submission(&mut transaction, &attempt).await?;
    let result = payment_result_for_reservation_attempt(&mut transaction, reservation).await?;
    transaction.commit().await?;
    if restored {
        tracing::warn!(
            target: "syrup_rail::gateway_control_plane",
            attempt_id = %identity.attempt_id().as_uuid(),
            attempt_kind = attempt.kind().as_str(),
            required_gateway_account_mode = identity.required_gateway_account_mode().as_str(),
            "restored admitted payment attempt after pre-submission control-plane failure"
        );
    }
    Ok(OutcomeApplication {
        payment: result,
        applied: restored,
        prepared_attempt_replay: reservation.prepared_attempt_replay(),
    })
}

async fn apply_resumable_not_submitted_policy(
    pool: &PgPool,
    reservation: OutcomeReservation<'_>,
    evidence: &ProcessorEvidence,
    policy: GatewayNotSubmittedPolicy,
) -> Result<OutcomeApplication, SubscriptionEnrollmentApplicationError> {
    if policy.restores_prepared_attempt_when_supported()
        && reservation.prepared_attempt_replay() == PreparedAttemptReplay::Supported
    {
        return restore_admitted_attempt_for_retry(pool, reservation).await;
    }
    resolve_pool_outcome(
        pool,
        reservation,
        evidence,
        OutcomeResolutionCommand::non_approved(
            AttemptResolutionStatus::Failed,
            Some(policy.resolution_code()),
            policy.cooldown(),
            OutcomeResolutionBoundary::AdmittedNotSubmitted,
        ),
    )
    .await
}

/// Clears the economic-submission timestamp after the locked attempt has
/// already transitioned to a terminal or review status. This deliberately
/// cannot use the pending-state predicate of
/// [`restore_prepared_attempt_submission`].
async fn clear_resolved_attempt_submission(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    let result = sqlx::query(
        "UPDATE billing_payment_attempts SET submitted_at = NULL, updated_at = clock_timestamp() WHERE id = $1",
    )
    .bind(attempt.identity().attempt_id().as_uuid())
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            INVALID_APPLICATION_STATE,
        ));
    }
    Ok(())
}

/// Restores a still-pending, admitted attempt after a trusted control-plane
/// check proves that the mutation endpoint was not contacted. Unlike
/// [`clear_resolved_attempt_submission`], the state predicate is part of the
/// atomic update so this function cannot clear a concurrent resolution.
pub(crate) async fn restore_prepared_attempt_submission(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<bool, SubscriptionEnrollmentApplicationError> {
    if attempt.phase() != syrup_rail::PaymentAttemptPhase::SubmittedPending {
        return Ok(false);
    }
    let result = sqlx::query(
        "UPDATE billing_payment_attempts SET submitted_at = NULL, updated_at = clock_timestamp() \
         WHERE id = $1 AND status = 'pending' AND submitted_at IS NOT NULL",
    )
    .bind(attempt.identity().attempt_id().as_uuid())
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            INVALID_APPLICATION_STATE,
        ));
    }
    Ok(true)
}

async fn payment_result_for_reservation_attempt(
    connection: &mut PgConnection,
    reservation: OutcomeReservation<'_>,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let identity = reservation.identity();
    let attempt = find_payment_attempt_by_id_on_connection(
        connection,
        identity.billing_scope_id(),
        identity.attempt_id(),
    )
    .await?
    .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
        INVALID_APPLICATION_STATE,
    ))?;
    payment_result_for_attempt(connection, attempt).await
}

fn is_retryable_evidence_error(error: &SubscriptionEnrollmentApplicationError) -> bool {
    let sqlstate = match error {
        SubscriptionEnrollmentApplicationError::Sql(sqlx::Error::Database(error)) => error.code(),
        SubscriptionEnrollmentApplicationError::Attempt(PaymentAttemptStoreError::Sql(
            sqlx::Error::Database(error),
        )) => error.code(),
        _ => None,
    };
    matches!(
        sqlstate.as_deref(),
        Some("40001" | "40P01" | "55P03" | "57014")
    )
}

pub(crate) use crate::attempts::set_enrollment_timeouts as set_application_timeouts;

pub(crate) async fn lock_payment_method_domain(
    connection: &mut PgConnection,
    subscriber_id: SubscriberId,
    gateway_account_id: &Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text || ':' || $2::uuid::text, 0))",
    )
    .bind(gateway_account_id)
    .bind(subscriber_id.as_uuid())
    .execute(connection)
    .await?;
    Ok(())
}

/// Enters every listed payment-method domain in ascending, deduplicated
/// gateway-account order so concurrent multi-account callers cannot invert it.
pub(crate) async fn lock_payment_method_domains(
    connection: &mut PgConnection,
    subscriber_id: SubscriberId,
    gateway_account_ids: impl IntoIterator<Item = Uuid>,
) -> Result<(), sqlx::Error> {
    for gateway_account_id in ordered_payment_method_domains(gateway_account_ids) {
        lock_payment_method_domain(connection, subscriber_id, &gateway_account_id).await?;
    }
    Ok(())
}

fn ordered_payment_method_domains(
    gateway_account_ids: impl IntoIterator<Item = Uuid>,
) -> Vec<Uuid> {
    let mut gateway_account_ids = gateway_account_ids.into_iter().collect::<Vec<_>>();
    gateway_account_ids.sort_unstable();
    gateway_account_ids.dedup();
    gateway_account_ids
}

async fn upsert_payment_method(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
) -> Result<PaymentMethodId, SubscriptionEnrollmentApplicationError> {
    let identity = attempt.identity();
    let reference = evidence.payment_method_reference().ok_or(
        SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE),
    )?;
    let descriptor = evidence.descriptor();
    // The address is one value that belongs to the stored card. An approval
    // that carries an address replaces all six columns; a same-reference
    // approval without one keeps all six. A shared predicate, rather than
    // per-column COALESCE, can never splice fields from two addresses. Names
    // and email keep their overwrite-on-conflict behavior.
    let row_id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO billing_payment_methods (
            id, billing_scope_id, subscriber_id, gateway_account_id,
            gateway_payment_method_reference, status, payment_type, card_brand,
            card_last4, card_exp_month, card_exp_year, billing_name, billing_email,
            billing_address_line1, billing_address_line2, billing_address_city,
            billing_address_region, billing_address_postal_code, billing_address_country
        ) VALUES (
            $1, $2, $3, $4, $5, 'active', $6, $7, $8, $9, $10, $11, $12,
            $13, $14, $15, $16, $17, $18
        )
        ON CONFLICT (gateway_account_id, subscriber_id, gateway_payment_method_reference)
        DO UPDATE SET status = 'active', payment_type = EXCLUDED.payment_type,
            card_brand = EXCLUDED.card_brand, card_last4 = EXCLUDED.card_last4,
            card_exp_month = EXCLUDED.card_exp_month,
            card_exp_year = EXCLUDED.card_exp_year,
            billing_name = EXCLUDED.billing_name,
            billing_email = EXCLUDED.billing_email,
            billing_address_line1 = CASE WHEN EXCLUDED.billing_address_line1 IS NULL
                THEN billing_payment_methods.billing_address_line1
                ELSE EXCLUDED.billing_address_line1 END,
            billing_address_line2 = CASE WHEN EXCLUDED.billing_address_line1 IS NULL
                THEN billing_payment_methods.billing_address_line2
                ELSE EXCLUDED.billing_address_line2 END,
            billing_address_city = CASE WHEN EXCLUDED.billing_address_line1 IS NULL
                THEN billing_payment_methods.billing_address_city
                ELSE EXCLUDED.billing_address_city END,
            billing_address_region = CASE WHEN EXCLUDED.billing_address_line1 IS NULL
                THEN billing_payment_methods.billing_address_region
                ELSE EXCLUDED.billing_address_region END,
            billing_address_postal_code = CASE WHEN EXCLUDED.billing_address_line1 IS NULL
                THEN billing_payment_methods.billing_address_postal_code
                ELSE EXCLUDED.billing_address_postal_code END,
            billing_address_country = CASE WHEN EXCLUDED.billing_address_line1 IS NULL
                THEN billing_payment_methods.billing_address_country
                ELSE EXCLUDED.billing_address_country END,
            updated_at = clock_timestamp()
        RETURNING id
        "#,
    )
    .bind(Uuid::now_v7())
    .bind(identity.billing_scope_id().as_uuid())
    .bind(identity.subscriber_id().as_uuid())
    .bind(identity.gateway_account_id().as_uuid())
    .bind(reference.expose())
    .bind(descriptor.payment_type().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_brand().map(GatewayDiagnostic::expose))
    .bind(descriptor.card_last_four().map(|value| value.expose()))
    .bind(descriptor.card_exp_month())
    .bind(descriptor.card_exp_year())
    .bind(attempt.request().billing_contact().name())
    .bind(attempt.request().billing_contact().email())
    .bind_billing_address(attempt.request().billing_contact().address())
    .fetch_one(connection)
    .await?;
    Ok(PaymentMethodId::new(row_id))
}

async fn mark_attempt_approved(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    evidence: &ProcessorEvidence,
    subscription_id: SubscriptionId,
    method_id: PaymentMethodId,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    persist_attempt_transition(
        connection,
        attempt,
        evidence,
        AttemptTransition::Approved(AttemptApproval::Subscription {
            subscription_id,
            payment_method_id: method_id,
        }),
    )
    .await
    .map(|_| ())
    .map_err(map_attempt_transition_error)
}

/// Expired-period approvals stay parked across changes to the host expiry policy.
pub(crate) fn attempt_row_records_expiry(attempt: &PaymentAttempt) -> bool {
    attempt.status() == PaymentAttemptStatus::ReviewRequired
        && attempt.state().resolution_code()
            == Some(PaymentResolutionCode::SubscriptionApprovedPeriodExpired)
}

/// Re-observes approved evidence for an attempt already parked for an expired
/// period. The exact charge replays unchanged; different evidence becomes an
/// additional charge that itself requires external reversal.
pub(crate) async fn observe_parked_expired_period_approval(
    connection: &mut PgConnection,
    attempt: PaymentAttempt,
    approved: &syrup_rail::ApprovedProcessorEvidence,
) -> Result<
    (SubscriptionEnrollmentPaymentResult, Option<BillingEvent>),
    SubscriptionEnrollmentApplicationError,
> {
    let observation = observe_processor_charge(
        connection,
        &attempt,
        approved.evidence(),
        ProcessorChargeProgression::ExternalReversalRequired,
    )
    .await?;
    let payment = match observation {
        ObservedCharge::Owned(charge) => {
            subscription_result_after_observation(
                connection,
                attempt.identity(),
                charge.id,
                approved,
            )
            .await?
        }
        ObservedCharge::OwnedByOtherAttempt => {
            payment_result_for_attempt(connection, attempt).await?
        }
    };
    Ok((payment, None))
}

/// Parks an approved primary charge whose billing period ended before it could
/// be applied. The charge requires external reversal and carries the typed
/// expiry code, the attempt becomes review-required with the same code, and
/// no subscription, payment method, discount, or event changes.
pub(crate) async fn park_expired_period_approval(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    charge: ChargeRecord,
    approved: &syrup_rail::ApprovedProcessorEvidence,
) -> Result<
    (SubscriptionEnrollmentPaymentResult, Option<BillingEvent>),
    SubscriptionEnrollmentApplicationError,
> {
    write_expired_period_park(connection, attempt, charge, approved.evidence()).await?;
    Ok((
        subscription_result_after_observation(connection, attempt.identity(), charge.id, approved)
            .await?,
        None,
    ))
}

async fn write_expired_period_park(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    charge: ChargeRecord,
    evidence: &ProcessorEvidence,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    transition_processor_charge_in_transaction(
        connection,
        syrup_rail::ProcessorChargeId::new(charge.id),
        &[
            ProcessorChargeProgression::Pending,
            ProcessorChargeProgression::ReconciliationRequired,
            ProcessorChargeProgression::ExternalReversalRequired,
        ],
        ProcessorChargeProgression::ExternalReversalRequired,
        Some(syrup_rail::ProcessorChargeStateCode::PaymentResolution(
            PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
        )),
    )
    .await?;
    park_locked_attempt(
        connection,
        attempt,
        charge,
        evidence,
        Some(PaymentResolutionCode::SubscriptionApprovedPeriodExpired),
        PERIOD_EXPIRED_APPROVAL_TEXT,
    )
    .await
}

/// Parks approved evidence on the storage-failure compensation path.
///
/// An attempt already parked for an expired period keeps that disposition;
/// only the evidence is re-observed. Otherwise, when `expired_period_end` is
/// supplied because the host's expiry policy applies, an identified primary
/// charge whose period ended at or before the database clock receives the
/// typed expiry disposition instead of generic storage-failure review.
pub(crate) async fn park_compensated_approved_attempt(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    approved: &syrup_rail::ApprovedProcessorEvidence,
    message: &'static str,
    expired_period_end: Option<DateTime<Utc>>,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    if attempt_row_records_expiry(attempt) {
        return observe_parked_expired_period_approval(connection, attempt.clone(), approved)
            .await
            .map(|(payment, _)| payment);
    }
    let evidence = approved.evidence();
    let observation = observe_processor_charge(
        connection,
        attempt,
        evidence,
        ProcessorChargeProgression::Pending,
    )
    .await?;
    let ObservedCharge::Owned(charge) = observation else {
        let parked = park_foreign_approval(connection, attempt).await?;
        return Ok(SubscriptionEnrollmentPaymentResult::not_applied(parked)?);
    };
    if !park_observed_approval_if_period_expired(
        connection,
        attempt,
        &observation,
        evidence,
        expired_period_end,
    )
    .await?
    {
        park_locked_attempt(connection, attempt, charge, evidence, None, message).await?;
    }
    subscription_result_after_observation(connection, attempt.identity(), charge.id, approved).await
}

/// Applies the typed expiry disposition to a just-observed approval on a path
/// that holds the attempt lock. Returns whether the attempt itself was parked.
///
/// It acts only when `expired_period_end` is supplied because the host's
/// expiry policy applies, the attempt is neither approved nor already parked,
/// the evidence identifies its transaction, the observed charge is the
/// attempt's primary charge, and the period ended at or before the database
/// clock. A nonterminal attempt is parked with its charge. A terminal attempt
/// is reopened only under the subscription aggregate lock, so here it keeps
/// its status while its charge moves to external-reversal review with the
/// typed expiry code; the operator reversal path can then resolve it even
/// when reconciliation no longer rescans that terminal attempt. Otherwise, or
/// for a terminal attempt, it returns false.
pub(crate) async fn park_observed_approval_if_period_expired(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
    observation: &ObservedCharge,
    evidence: &ProcessorEvidence,
    expired_period_end: Option<DateTime<Utc>>,
) -> Result<bool, SubscriptionEnrollmentApplicationError> {
    if attempt.status() == PaymentAttemptStatus::Approved
        || attempt_row_records_expiry(attempt)
        || evidence.transaction_id().is_none()
    {
        return Ok(false);
    }
    let ObservedCharge::Owned(charge) = observation else {
        return Ok(false);
    };
    if !charge.is_unreversed_primary() {
        return Ok(false);
    }
    if !charge.parked_for_expired_period() {
        let Some(end) = expired_period_end else {
            return Ok(false);
        };
        if !crate::period_expiry::period_has_expired_at_database_time(connection, end).await? {
            return Ok(false);
        }
    }
    if attempt.status().is_terminal() {
        transition_processor_charge_in_transaction(
            connection,
            syrup_rail::ProcessorChargeId::new(charge.id),
            &[
                ProcessorChargeProgression::Pending,
                ProcessorChargeProgression::ReconciliationRequired,
                ProcessorChargeProgression::ExternalReversalRequired,
            ],
            ProcessorChargeProgression::ExternalReversalRequired,
            Some(syrup_rail::ProcessorChargeStateCode::PaymentResolution(
                PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
            )),
        )
        .await?;
        return Ok(false);
    }
    write_expired_period_park(connection, attempt, *charge, evidence).await?;
    Ok(true)
}

pub(crate) async fn payment_result_for_attempt(
    connection: &mut PgConnection,
    attempt: PaymentAttempt,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    if attempt.status() == PaymentAttemptStatus::Approved {
        let subscription = load_applied_subscription(connection, &attempt)
            .await?
            .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
                INVALID_APPLICATION_STATE,
            ))?;
        Ok(SubscriptionEnrollmentPaymentResult::applied(
            attempt,
            subscription,
        )?)
    } else {
        Ok(SubscriptionEnrollmentPaymentResult::not_applied(attempt)?)
    }
}

async fn load_applied_subscription(
    connection: &mut PgConnection,
    attempt: &PaymentAttempt,
) -> Result<Option<Subscription>, SubscriptionEnrollmentApplicationError> {
    let Some(subscription_id) = attempt.request().target().subscription_id() else {
        return Ok(None);
    };
    load_subscription(
        connection,
        attempt.identity().billing_scope_id(),
        subscription_id,
    )
    .await
}

async fn load_subscription(
    connection: &mut PgConnection,
    billing_scope_id: BillingScopeId,
    subscription_id: SubscriptionId,
) -> Result<Option<Subscription>, SubscriptionEnrollmentApplicationError> {
    let row = sqlx::query(
        r#"
        SELECT id, plan_key, status, payment_method_id, amount_cents, currency,
            current_period_start_at, current_period_end_at, next_renewal_at,
            phase, recurring_period_kind, recurring_period_count,
            dunning_retry_delays_seconds, dunning_exhaustion, past_due_access,
            next_payment_attempt_at, required_gateway_account_mode
        FROM billing_subscriptions
        WHERE billing_scope_id = $1 AND id = $2
        "#,
    )
    .bind(billing_scope_id.as_uuid())
    .bind(subscription_id.as_uuid())
    .fetch_optional(connection)
    .await?;
    row.map(|row| decode_subscription_row(&row).map_err(map_subscription_persistence_error))
        .transpose()
}

#[cfg(test)]
mod tests;
