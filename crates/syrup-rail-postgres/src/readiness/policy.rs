use sqlx::PgPool;
use syrup_rail::{
    GatewayAccountMode, GatewayDiagnostic, GatewayError, GatewayPaymentDescriptor,
    GatewayProviderKey, PaymentResolutionCode, ProcessorEvidence,
    SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentReservation,
    SubscriptionPaymentMethodReplacement, SubscriptionRecoveryReservation,
    SubscriptionRenewalReservation,
};

use crate::{
    BillingTransactionCoordinator, GatewayMutationCooldownScope,
    SubscriptionEnrollmentApplicationError,
    attempts::AttemptResolutionStatus,
    enrollment_application::{
        GatewayNotSubmittedPolicy, OutcomeApplication, OutcomeResolutionBoundary,
        OutcomeResolutionCommand, RateLimitCooldown, resolve_non_approved_outcome,
        resolve_payment_method_replacement_non_approved_outcome,
        resolve_recovery_non_approved_outcome, resolve_renewal_non_approved_outcome,
    },
    mode_verified_gateway::gateway_account_mode_mismatch_detail,
};

pub(crate) fn subscriber_cooldown_detail_and_code(
    scope: GatewayMutationCooldownScope,
) -> (GatewayDiagnostic, PaymentResolutionCode) {
    match scope {
        GatewayMutationCooldownScope::Account => (
            GatewayDiagnostic::new("gateway account mutation cooldown is active"),
            PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission,
        ),
        GatewayMutationCooldownScope::Provider => (
            GatewayDiagnostic::new("gateway provider cooldown is active"),
            PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission,
        ),
    }
}

pub(crate) fn host_charge_cooldown_detail_and_code(
    provider_key: &GatewayProviderKey,
    scope: GatewayMutationCooldownScope,
) -> (GatewayDiagnostic, PaymentResolutionCode) {
    let provider_name = provider_key.as_str().to_ascii_uppercase();
    let detail = match scope {
        GatewayMutationCooldownScope::Account => GatewayDiagnostic::new(&format!(
            "{provider_name} account mutation cooldown is active."
        )),
        GatewayMutationCooldownScope::Provider => GatewayDiagnostic::new(&format!(
            "{provider_name} system provider cooldown is active."
        )),
    };
    let code = match scope {
        GatewayMutationCooldownScope::Account => {
            PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission
        }
        GatewayMutationCooldownScope::Provider => {
            PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission
        }
    };
    (detail, code)
}

pub(crate) async fn resolve_renewal_before_submission_with_policy(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    reservation: &SubscriptionRenewalReservation,
    detail: GatewayDiagnostic,
    code: PaymentResolutionCode,
    cooldown: Option<RateLimitCooldown>,
    boundary: OutcomeResolutionBoundary,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let condition = (code != PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission)
        .then(|| GatewayDiagnostic::new("failed"));
    let evidence = ProcessorEvidence::new(
        None,
        None,
        None,
        None,
        Some(detail),
        condition,
        GatewayPaymentDescriptor::default(),
    );
    resolve_renewal_non_approved_outcome(
        pool,
        coordinator,
        reservation,
        &evidence,
        OutcomeResolutionCommand::non_approved(
            AttemptResolutionStatus::Failed,
            Some(code),
            cooldown,
            boundary,
        ),
    )
    .await
    .map(OutcomeApplication::into_payment)
}

/// The subscriber-initiated reservation families share readiness resolution,
/// while keeping their operation-specific durable application functions
/// explicit.
#[derive(Clone, Copy)]
pub(crate) enum SubscriberInitiatedReservation<'a> {
    Initial(&'a SubscriptionEnrollmentReservation),
    Recovery(&'a SubscriptionRecoveryReservation),
    PaymentMethodReplacement(&'a SubscriptionPaymentMethodReplacement),
}

impl SubscriberInitiatedReservation<'_> {
    pub(crate) async fn resolve_non_approved(
        self,
        pool: &PgPool,
        evidence: &ProcessorEvidence,
        code: PaymentResolutionCode,
        cooldown: Option<RateLimitCooldown>,
        boundary: OutcomeResolutionBoundary,
    ) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
        match self {
            Self::Initial(reservation) => {
                resolve_non_approved_outcome(
                    pool,
                    reservation,
                    evidence,
                    AttemptResolutionStatus::Failed,
                    Some(code),
                    cooldown,
                    boundary,
                )
                .await
            }
            Self::Recovery(reservation) => {
                resolve_recovery_non_approved_outcome(
                    pool,
                    reservation,
                    evidence,
                    AttemptResolutionStatus::Failed,
                    Some(code),
                    cooldown,
                    boundary,
                )
                .await
            }
            Self::PaymentMethodReplacement(reservation) => {
                resolve_payment_method_replacement_non_approved_outcome(
                    pool,
                    reservation,
                    evidence,
                    AttemptResolutionStatus::Failed,
                    Some(code),
                    cooldown,
                    boundary,
                )
                .await
            }
        }
    }
}

/// A closed representation of the only pre-submission readiness failures
/// shared by subscriber-initiated mutations.
pub(crate) enum SubscriberReadinessFailure {
    Cooldown(GatewayMutationCooldownScope),
    Gateway(GatewayError),
    AccountMode(GatewayAccountMode),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SubscriberReadinessPolicy {
    resolution_code: PaymentResolutionCode,
    cooldown: Option<RateLimitCooldown>,
    cooldown_error_scope: Option<GatewayMutationCooldownScope>,
}

impl SubscriberReadinessPolicy {
    pub(crate) const fn resolution_code(self) -> PaymentResolutionCode {
        self.resolution_code
    }

    pub(crate) const fn cooldown(self) -> Option<RateLimitCooldown> {
        self.cooldown
    }

    pub(crate) const fn cooldown_error_scope(self) -> Option<GatewayMutationCooldownScope> {
        self.cooldown_error_scope
    }
}

impl SubscriberReadinessFailure {
    pub(crate) fn gateway_error(&self) -> Option<GatewayError> {
        let Self::Gateway(error) = self else {
            return None;
        };
        Some(clone_gateway_error(error))
    }

    pub(crate) fn into_detail(self) -> GatewayDiagnostic {
        match self {
            Self::Cooldown(scope) => subscriber_cooldown_detail_and_code(scope).0,
            Self::Gateway(error) => error.detail().clone(),
            Self::AccountMode(_) => gateway_account_mode_mismatch_detail(),
        }
    }

    pub(crate) const fn policy(&self) -> SubscriberReadinessPolicy {
        match self {
            Self::Cooldown(GatewayMutationCooldownScope::Account) => SubscriberReadinessPolicy {
                resolution_code:
                    PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission,
                cooldown: None,
                cooldown_error_scope: Some(GatewayMutationCooldownScope::Account),
            },
            Self::Cooldown(GatewayMutationCooldownScope::Provider) => SubscriberReadinessPolicy {
                resolution_code: PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission,
                cooldown: None,
                cooldown_error_scope: Some(GatewayMutationCooldownScope::Provider),
            },
            Self::Gateway(error) => {
                let policy = GatewayNotSubmittedPolicy::for_readiness_error(error);
                let cooldown = policy.cooldown();
                SubscriberReadinessPolicy {
                    resolution_code: policy.resolution_code(),
                    cooldown,
                    cooldown_error_scope: match cooldown {
                        Some(cooldown) => Some(
                            GatewayMutationCooldownScope::from_rate_limit_cooldown(cooldown),
                        ),
                        None => None,
                    },
                }
            }
            Self::AccountMode(required) => {
                let policy = GatewayNotSubmittedPolicy::for_account_mode_mismatch(*required);
                SubscriberReadinessPolicy {
                    resolution_code: policy.resolution_code(),
                    cooldown: policy.cooldown(),
                    cooldown_error_scope: None,
                }
            }
        }
    }
}

pub(crate) fn clone_gateway_error(error: &GatewayError) -> GatewayError {
    match error {
        GatewayError::RequestRejected(detail) => GatewayError::RequestRejected(detail.clone()),
        GatewayError::Malformed(detail) => GatewayError::Malformed(detail.clone()),
        GatewayError::Configuration(detail) => GatewayError::Configuration(detail.clone()),
        GatewayError::Unavailable(detail) => GatewayError::Unavailable(detail.clone()),
        GatewayError::RateLimited(detail) => GatewayError::RateLimited(detail.clone()),
    }
}

/// Records one readiness failure on its prepared or admitted reservation: the
/// failure's resolution code, the cooldown it implies, and its diagnostic.
pub(crate) async fn record_readiness_failure(
    pool: &PgPool,
    reservation: SubscriberInitiatedReservation<'_>,
    failure: SubscriberReadinessFailure,
    boundary: OutcomeResolutionBoundary,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let policy = failure.policy();
    let evidence = ProcessorEvidence::new(
        None,
        None,
        None,
        None,
        Some(failure.into_detail()),
        Some(GatewayDiagnostic::new("failed")),
        GatewayPaymentDescriptor::default(),
    );
    reservation
        .resolve_non_approved(
            pool,
            &evidence,
            policy.resolution_code(),
            policy.cooldown(),
            boundary,
        )
        .await
}
