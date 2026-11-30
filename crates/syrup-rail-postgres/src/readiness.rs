#![warn(missing_docs)]

use std::fmt;

use sqlx::PgPool;
use syrup_rail::{
    BillingScopeId, GatewayAccountId, GatewayProviderKey, HostChargePaymentResult,
    HostChargeReservation, PaymentAttempt, PaymentAttemptStatus,
    SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentReservation,
    SubscriptionPaymentMethodReplacement, SubscriptionRecoveryReservation,
    SubscriptionRenewalReservation,
};
use thiserror::Error;

use crate::{
    AdmittedHostCharge, AdmittedSubscriptionEnrollment,
    AdmittedSubscriptionPaymentMethodReplacement, AdmittedSubscriptionRecovery,
    AdmittedSubscriptionRenewal, BillingTransactionCoordinator,
    GatewayAccountModeVerificationError, GatewayMutationCooldownScope, HostChargeApplicationError,
    HostChargeTargetStore, SubscriptionEnrollmentApplicationError,
    enrollment_application::{
        GatewayNotSubmittedPolicy, OutcomeReservation, OutcomeResolutionBoundary,
        RateLimitCooldownPersistence, persist_bound_provider_rate_limit_cooldown,
        set_application_timeouts,
    },
    host_charge_application::{
        HostChargeBeforeSubmissionResolution, resolve_host_charge_before_submission,
    },
    host_charges::host_charge_attempt_matches_reservation,
    mode_verified_gateway::gateway_account_mode_mismatch_detail,
};

mod policy;

pub(crate) use policy::{
    SubscriberInitiatedReservation, SubscriberReadinessFailure, clone_gateway_error,
    host_charge_cooldown_detail_and_code, record_readiness_failure,
    resolve_renewal_before_submission_with_policy, subscriber_cooldown_detail_and_code,
};

/// Error returned when reading or recording a durable gateway mutation cooldown.
#[derive(Error)]
pub enum GatewayCooldownError {
    /// Database query or transaction failed.
    #[error("gateway cooldown storage operation failed")]
    Sql(#[from] sqlx::Error),
    /// The gateway account or its provider cooldown row was not found.
    #[error("gateway account cooldown metadata was not found")]
    GatewayAccountNotFound,
}

impl fmt::Debug for GatewayCooldownError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(_) => formatter.write_str("GatewayCooldownError::Sql"),
            Self::GatewayAccountNotFound => {
                formatter.write_str("GatewayCooldownError::GatewayAccountNotFound")
            }
        }
    }
}

/// Outcome of applying pre-admission gateway readiness policy to a prepared,
/// resumable payment attempt.
#[derive(Debug)]
pub enum PreparedAttemptReadinessResolution<T> {
    /// A transient provider outage occurred: nothing was recorded, and the
    /// prepared attempt (including any claimed host target) remains resumable
    /// by an exact same-key replay.
    Retained,
    /// The attempt resolved before submission with its canonical resolution
    /// code. A rate-limited readiness query also recorded the provider-scoped
    /// cooldown, and a host charge released its claimed target via
    /// [`syrup_rail::HostChargeTargetTransitionKind::ReleasedBeforeSubmission`].
    Resolved(Box<T>),
}

impl<T> PreparedAttemptReadinessResolution<T> {
    /// Returns `true` when the prepared attempt was kept pending for retry.
    pub const fn is_retained(&self) -> bool {
        matches!(self, Self::Retained)
    }

    /// Borrows the resolved payment result when the readiness failure resolved
    /// the attempt terminally.
    pub fn resolved(&self) -> Option<&T> {
        match self {
            Self::Retained => None,
            Self::Resolved(payment) => Some(payment),
        }
    }

    /// Consumes `self`, returning the resolved payment result when terminal.
    pub fn into_resolved(self) -> Option<T> {
        match self {
            Self::Retained => None,
            Self::Resolved(payment) => Some(*payment),
        }
    }
}

/// Pre-admission readiness resolution for a resumable subscription attempt
/// (initial enrollment or payment-method replacement).
pub type SubscriptionReadinessResolution =
    PreparedAttemptReadinessResolution<SubscriptionEnrollmentPaymentResult>;

/// What became of a prepared subscription recovery whose gateway readiness
/// check failed before admission.
#[derive(Debug)]
pub enum SubscriptionRecoveryReadinessResolution {
    /// A transient provider outage: nothing was recorded, and the prepared
    /// attempt stays resumable by an exact replay.
    Retained,
    /// The attempt resolved before submission with the resolution code
    /// [`crate::SubscriptionBillingService::recover`] records for the same
    /// failure. A rate-limited readiness query also recorded the
    /// provider-scoped cooldown that fences every subscriber mutation on that
    /// provider.
    Resolved(Box<SubscriptionEnrollmentPaymentResult>),
}

impl SubscriptionRecoveryReadinessResolution {
    /// Returns `true` when the prepared recovery attempt was kept pending for retry.
    pub const fn is_retained(&self) -> bool {
        matches!(self, Self::Retained)
    }

    /// Borrows the resolved payment result when the readiness failure resolved
    /// the attempt terminally.
    pub fn resolved(&self) -> Option<&SubscriptionEnrollmentPaymentResult> {
        match self {
            Self::Retained => None,
            Self::Resolved(payment) => Some(payment),
        }
    }

    /// Consumes `self`, returning the resolved payment result when terminal.
    pub fn into_resolved(self) -> Option<SubscriptionEnrollmentPaymentResult> {
        match self {
            Self::Retained => None,
            Self::Resolved(payment) => Some(*payment),
        }
    }
}

impl From<SubscriptionReadinessResolution> for SubscriptionRecoveryReadinessResolution {
    fn from(resolution: SubscriptionReadinessResolution) -> Self {
        match resolution {
            SubscriptionReadinessResolution::Retained => Self::Retained,
            SubscriptionReadinessResolution::Resolved(payment) => Self::Resolved(payment),
        }
    }
}

/// Pre-admission readiness resolution for a prepared host-charge attempt.
pub type HostChargeReadinessResolution =
    PreparedAttemptReadinessResolution<HostChargePaymentResult>;

/// Reads active account- or provider-scoped gateway mutation cooldown state in
/// one snapshot.
///
/// Returns [`GatewayCooldownError::GatewayAccountNotFound`] when the account or
/// its provider rate-limit row is missing so callers fail closed.
pub async fn check_gateway_mutation_cooldown(
    pool: &PgPool,
    gateway_account_id: GatewayAccountId,
    provider_key: &GatewayProviderKey,
) -> Result<Option<GatewayMutationCooldownScope>, GatewayCooldownError> {
    let row =
        crate::gateway_accounts::load_gateway_cooldown(pool, gateway_account_id, provider_key)
            .await?
            .ok_or(GatewayCooldownError::GatewayAccountNotFound)?;
    Ok(row.active_scope())
}

/// Extends the shared provider-scoped rate-limit cooldown when an unreserved
/// readiness query fails with [`syrup_rail::GatewayError::RateLimited`].
///
/// If the gateway account was concurrently rotated or removed under the same
/// scope, the advisory throttle is skipped with a warning rather than failing.
pub async fn record_gateway_provider_rate_limit_cooldown(
    pool: &PgPool,
    billing_scope_id: BillingScopeId,
    gateway_account_id: GatewayAccountId,
    provider_key: &GatewayProviderKey,
) -> Result<(), GatewayCooldownError> {
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    match persist_bound_provider_rate_limit_cooldown(
        &mut transaction,
        billing_scope_id,
        gateway_account_id,
        provider_key,
    )
    .await?
    {
        RateLimitCooldownPersistence::Applied => {
            transaction.commit().await?;
            Ok(())
        }
        RateLimitCooldownPersistence::IdentityChanged => {
            transaction.rollback().await?;
            tracing::warn!(
                target: "syrup_rail::gateway_cooldown",
                billing_scope_id = %billing_scope_id.as_uuid(),
                gateway_account_id = %gateway_account_id.as_uuid(),
                provider_key = provider_key.as_str(),
                "skipped pre-reservation provider cooldown after the gateway account identity changed"
            );
            Ok(())
        }
        RateLimitCooldownPersistence::MissingProviderCooldown => {
            transaction.rollback().await?;
            Err(GatewayCooldownError::GatewayAccountNotFound)
        }
    }
}

/// Applies [`crate::SubscriptionBillingService::enroll`]'s readiness policy to
/// a host-composed initial enrollment whose [`crate::verify_gateway_account_mode`]
/// failed before admission.
pub async fn resolve_subscription_enrollment_readiness_failure(
    pool: &PgPool,
    reservation: &SubscriptionEnrollmentReservation,
    error: GatewayAccountModeVerificationError,
) -> Result<SubscriptionReadinessResolution, SubscriptionEnrollmentApplicationError> {
    resolve_subscriber_readiness(
        pool,
        SubscriberInitiatedReservation::Initial(reservation),
        error,
    )
    .await
}

/// Applies [`crate::SubscriptionBillingService::recover`]'s readiness policy to
/// a host-composed recovery whose [`crate::verify_gateway_account_mode`] failed
/// before [`crate::admit_subscription_recovery_submission_with_transaction`].
pub async fn resolve_subscription_recovery_readiness_failure(
    pool: &PgPool,
    reservation: &SubscriptionRecoveryReservation,
    error: GatewayAccountModeVerificationError,
) -> Result<SubscriptionRecoveryReadinessResolution, SubscriptionEnrollmentApplicationError> {
    resolve_subscriber_readiness(
        pool,
        SubscriberInitiatedReservation::Recovery(reservation),
        error,
    )
    .await
    .map(SubscriptionRecoveryReadinessResolution::from)
}

/// Applies [`crate::SubscriptionBillingService::replace_payment_method`]'s
/// readiness policy to a host-composed payment-method replacement whose
/// [`crate::verify_gateway_account_mode`] failed before admission.
pub async fn resolve_subscription_payment_method_replacement_readiness_failure(
    pool: &PgPool,
    reservation: &SubscriptionPaymentMethodReplacement,
    error: GatewayAccountModeVerificationError,
) -> Result<SubscriptionReadinessResolution, SubscriptionEnrollmentApplicationError> {
    resolve_subscriber_readiness(
        pool,
        SubscriberInitiatedReservation::PaymentMethodReplacement(reservation),
        error,
    )
    .await
}

/// Applies [`crate::SubscriptionBillingService::renew`]'s readiness policy to a
/// reserved automatic renewal whose [`crate::verify_gateway_account_mode`]
/// failed before admission.
///
/// Automatic renewal does not retain prepared attempts for replay, so every
/// failure resolves the prepared attempt terminally and records the provider
/// cooldown on [`syrup_rail::GatewayError::RateLimited`].
pub async fn resolve_subscription_renewal_readiness_failure(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    reservation: &SubscriptionRenewalReservation,
    error: GatewayAccountModeVerificationError,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let (policy, detail) = match error {
        GatewayAccountModeVerificationError::AccountModeMismatch { required, .. } => (
            GatewayNotSubmittedPolicy::for_account_mode_mismatch(required),
            gateway_account_mode_mismatch_detail(),
        ),
        GatewayAccountModeVerificationError::Gateway(error) => (
            GatewayNotSubmittedPolicy::for_readiness_error(&error),
            error.detail().clone(),
        ),
    };
    resolve_renewal_before_submission_with_policy(
        pool,
        coordinator,
        reservation,
        detail,
        policy.resolution_code(),
        policy.cooldown(),
        OutcomeResolutionBoundary::Prepared,
    )
    .await
}

/// Applies [`crate::SubscriptionBillingService::charge_host_target`]'s
/// readiness policy to a prepared host charge whose
/// [`crate::verify_gateway_account_mode`] failed before admission.
///
/// Transient [`syrup_rail::GatewayError::Unavailable`] keeps the prepared attempt and
/// claimed host target intact for same-key replay; determinate failures and
/// rate limits release the target via
/// [`syrup_rail::HostChargeTargetTransitionKind::ReleasedBeforeSubmission`].
pub async fn resolve_host_charge_readiness_failure(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    provider_key: &GatewayProviderKey,
    error: GatewayAccountModeVerificationError,
) -> Result<HostChargeReadinessResolution, HostChargeApplicationError> {
    let (policy, detail) = match error {
        GatewayAccountModeVerificationError::AccountModeMismatch { required, .. } => (
            GatewayNotSubmittedPolicy::for_account_mode_mismatch(required),
            gateway_account_mode_mismatch_detail(),
        ),
        GatewayAccountModeVerificationError::Gateway(error) => {
            let policy = GatewayNotSubmittedPolicy::for_readiness_error(&error);
            if policy.restores_prepared_attempt_when_supported() {
                return Ok(HostChargeReadinessResolution::Retained);
            }
            (policy, error.detail().clone())
        }
    };
    resolve_host_charge_before_submission(
        pool,
        targets,
        reservation,
        provider_key,
        detail,
        policy.resolution_code(),
        HostChargeBeforeSubmissionResolution::prepared().with_not_submitted_policy(policy),
    )
    .await
    .map(|payment| HostChargeReadinessResolution::Resolved(Box::new(payment)))
}

/// Resolves a prepared initial-enrollment attempt when an active durable
/// cooldown blocks submission before admission.
pub async fn resolve_subscription_enrollment_cooldown_before_submission(
    pool: &PgPool,
    reservation: &SubscriptionEnrollmentReservation,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    record_readiness_failure(
        pool,
        SubscriberInitiatedReservation::Initial(reservation),
        SubscriberReadinessFailure::Cooldown(scope),
        OutcomeResolutionBoundary::Prepared,
    )
    .await
}

/// Resolves a prepared recovery attempt when an active durable cooldown blocks
/// submission before admission.
pub async fn resolve_subscription_recovery_cooldown_before_submission(
    pool: &PgPool,
    reservation: &SubscriptionRecoveryReservation,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    record_readiness_failure(
        pool,
        SubscriberInitiatedReservation::Recovery(reservation),
        SubscriberReadinessFailure::Cooldown(scope),
        OutcomeResolutionBoundary::Prepared,
    )
    .await
}

/// Resolves a prepared payment-method replacement attempt when an active
/// durable cooldown blocks submission before admission.
pub async fn resolve_subscription_payment_method_replacement_cooldown_before_submission(
    pool: &PgPool,
    reservation: &SubscriptionPaymentMethodReplacement,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    record_readiness_failure(
        pool,
        SubscriberInitiatedReservation::PaymentMethodReplacement(reservation),
        SubscriberReadinessFailure::Cooldown(scope),
        OutcomeResolutionBoundary::Prepared,
    )
    .await
}

/// Resolves a prepared automatic-renewal attempt when an active durable
/// cooldown blocks submission before admission.
pub async fn resolve_subscription_renewal_cooldown_before_submission(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    reservation: &SubscriptionRenewalReservation,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let (detail, code) = subscriber_cooldown_detail_and_code(scope);
    resolve_renewal_before_submission_with_policy(
        pool,
        coordinator,
        reservation,
        detail,
        code,
        None,
        OutcomeResolutionBoundary::Prepared,
    )
    .await
}

/// Resolves a prepared host-charge attempt and releases its claimed target when
/// an active durable cooldown blocks submission before admission.
pub async fn resolve_host_charge_cooldown_before_submission(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
    provider_key: &GatewayProviderKey,
    scope: GatewayMutationCooldownScope,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    let (detail, code) = host_charge_cooldown_detail_and_code(provider_key, scope);
    resolve_host_charge_before_submission(
        pool,
        targets,
        reservation,
        provider_key,
        detail,
        code,
        HostChargeBeforeSubmissionResolution::prepared(),
    )
    .await
}

/// Consumes an admitted initial-enrollment capability when an active durable
/// cooldown is observed before contacting the gateway, clearing `submitted_at`
/// and resolving the attempt with the canonical cooldown code.
pub async fn abort_admitted_subscription_enrollment_for_cooldown(
    pool: &PgPool,
    admission: AdmittedSubscriptionEnrollment,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    ensure_admitted_subscription_matches(
        admission.attempt(),
        OutcomeReservation::Initial(admission.reservation()),
    )?;
    record_readiness_failure(
        pool,
        SubscriberInitiatedReservation::Initial(admission.reservation()),
        SubscriberReadinessFailure::Cooldown(scope),
        OutcomeResolutionBoundary::AdmittedNotSubmitted,
    )
    .await
}

/// Consumes an admitted recovery capability when an active durable cooldown is
/// observed before contacting the gateway, clearing `submitted_at` and
/// resolving the attempt with the canonical cooldown code.
pub async fn abort_admitted_subscription_recovery_for_cooldown(
    pool: &PgPool,
    admission: AdmittedSubscriptionRecovery,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    ensure_admitted_subscription_matches(
        admission.attempt(),
        OutcomeReservation::Recovery(admission.reservation()),
    )?;
    record_readiness_failure(
        pool,
        SubscriberInitiatedReservation::Recovery(admission.reservation()),
        SubscriberReadinessFailure::Cooldown(scope),
        OutcomeResolutionBoundary::AdmittedNotSubmitted,
    )
    .await
}

/// Consumes an admitted payment-method replacement capability when an active
/// durable cooldown is observed before contacting the gateway, clearing
/// `submitted_at` and resolving the attempt with the canonical cooldown code.
pub async fn abort_admitted_subscription_payment_method_replacement_for_cooldown(
    pool: &PgPool,
    admission: AdmittedSubscriptionPaymentMethodReplacement,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    ensure_admitted_subscription_matches(
        admission.attempt(),
        OutcomeReservation::PaymentMethodReplacement(admission.reservation()),
    )?;
    record_readiness_failure(
        pool,
        SubscriberInitiatedReservation::PaymentMethodReplacement(admission.reservation()),
        SubscriberReadinessFailure::Cooldown(scope),
        OutcomeResolutionBoundary::AdmittedNotSubmitted,
    )
    .await
}

/// Consumes an admitted automatic-renewal capability when an active durable
/// cooldown is observed before contacting the gateway, clearing `submitted_at`
/// and resolving the attempt without consuming dunning.
pub async fn abort_admitted_subscription_renewal_for_cooldown(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    admission: AdmittedSubscriptionRenewal,
    scope: GatewayMutationCooldownScope,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    ensure_admitted_subscription_matches(
        admission.attempt(),
        OutcomeReservation::Renewal(admission.reservation()),
    )?;
    let (detail, code) = subscriber_cooldown_detail_and_code(scope);
    resolve_renewal_before_submission_with_policy(
        pool,
        coordinator,
        admission.reservation(),
        detail,
        code,
        None,
        OutcomeResolutionBoundary::AdmittedNotSubmitted,
    )
    .await
}

/// Consumes an admitted host-charge capability when an active durable cooldown
/// is observed before contacting the gateway, clearing `submitted_at` and
/// releasing the claimed host target via
/// [`syrup_rail::HostChargeTargetTransitionKind::ReleasedBeforeSubmission`].
pub async fn abort_admitted_host_charge_for_cooldown(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    admission: AdmittedHostCharge,
    provider_key: &GatewayProviderKey,
    scope: GatewayMutationCooldownScope,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    if !host_charge_attempt_matches_reservation(admission.attempt(), admission.reservation())
        || admission.attempt().status() != PaymentAttemptStatus::Pending
        || admission
            .attempt()
            .state()
            .timestamps()
            .submitted_at()
            .is_none()
    {
        return Err(HostChargeApplicationError::SubmissionIdentityMismatch);
    }
    let (detail, code) = host_charge_cooldown_detail_and_code(provider_key, scope);
    resolve_host_charge_before_submission(
        pool,
        targets,
        admission.reservation(),
        provider_key,
        detail,
        code,
        HostChargeBeforeSubmissionResolution::admitted_not_submitted(),
    )
    .await
}

fn ensure_admitted_subscription_matches(
    attempt: &PaymentAttempt,
    reservation: OutcomeReservation<'_>,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    if !reservation.matches_attempt(attempt)
        || attempt.status() != PaymentAttemptStatus::Pending
        || attempt.state().timestamps().submitted_at().is_none()
    {
        return Err(SubscriptionEnrollmentApplicationError::SubmissionIdentityMismatch);
    }
    Ok(())
}

async fn resolve_subscriber_readiness(
    pool: &PgPool,
    reservation: SubscriberInitiatedReservation<'_>,
    error: GatewayAccountModeVerificationError,
) -> Result<SubscriptionReadinessResolution, SubscriptionEnrollmentApplicationError> {
    let failure = match error {
        GatewayAccountModeVerificationError::AccountModeMismatch { required, .. } => {
            SubscriberReadinessFailure::AccountMode(required)
        }
        GatewayAccountModeVerificationError::Gateway(error) => {
            if GatewayNotSubmittedPolicy::for_readiness_error(&error)
                .restores_prepared_attempt_when_supported()
            {
                return Ok(SubscriptionReadinessResolution::Retained);
            }
            SubscriberReadinessFailure::Gateway(error)
        }
    };
    record_readiness_failure(
        pool,
        reservation,
        failure,
        OutcomeResolutionBoundary::Prepared,
    )
    .await
    .map(|payment| SubscriptionReadinessResolution::Resolved(Box::new(payment)))
}
