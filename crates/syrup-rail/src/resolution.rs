use thiserror::Error;

/// A foreground approval retained separately from the durable attempt evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApprovalObservation {
    /// The observed charge still needs confirmation.
    AwaitingConfirmation(crate::ApprovedProcessorEvidence),
    /// The charge ledger routed this approval to external reversal review.
    AwaitingReversal(crate::ApprovedProcessorEvidence),
}

impl ApprovalObservation {
    /// A separately observed approval rules out first submission. A reversal can
    /// coexist with a terminal product outcome or an already parked primary.
    pub(crate) const fn requires_confirmation(
        observation: Option<&Self>,
        attempt: &crate::PaymentAttempt,
    ) -> bool {
        let phase = attempt.phase();
        // Closed renewals and recoveries determine dunning. A closed validation
        // determines whether the replacement took effect, even with retained evidence.
        if phase.is_terminal()
            && matches!(
                attempt.kind(),
                crate::PaymentAttemptKind::SubscriptionRenewal
                    | crate::PaymentAttemptKind::SubscriptionRecovery
                    | crate::PaymentAttemptKind::SubscriptionPaymentMethodUpdate
            )
        {
            return false;
        }
        if matches!(
            phase,
            crate::PaymentAttemptPhase::Approved
                | crate::PaymentAttemptPhase::ParkedApproval(_)
                | crate::PaymentAttemptPhase::ExternallyReversed { .. }
        ) {
            return false;
        }
        matches!(
            attempt.charge_disposition(),
            crate::AttemptChargeDisposition::Unresolved { .. }
        ) || matches!(observation, Some(Self::AwaitingConfirmation(_)))
            || (observation.is_some() && matches!(phase, crate::PaymentAttemptPhase::Prepared))
    }

    pub(crate) const fn evidence(&self) -> &crate::ProcessorEvidence {
        match self {
            Self::AwaitingConfirmation(evidence) | Self::AwaitingReversal(evidence) => {
                evidence.evidence()
            }
        }
    }

    pub(crate) fn into_evidence(self) -> crate::ProcessorEvidence {
        match self {
            Self::AwaitingConfirmation(evidence) | Self::AwaitingReversal(evidence) => {
                evidence.into_evidence()
            }
        }
    }
}

/// Product outcome and charge-ledger work observed in the same payment snapshot.
/// A terminal or applied payment can have a separate charge awaiting reversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PaymentDecision<T> {
    /// Outcome of the requested payment.
    pub outcome: T,
    /// An owned processor charge requires external reversal review.
    pub has_charge_awaiting_reversal: bool,
}

impl<T> PaymentDecision<T> {
    pub(crate) const fn from_observation(
        outcome: T,
        attempt: &crate::PaymentAttempt,
        observation: Option<&ApprovalObservation>,
    ) -> Self {
        Self {
            outcome,
            has_charge_awaiting_reversal: attempt.reversal_review().is_some()
                || matches!(observation, Some(ApprovalObservation::AwaitingReversal(_))),
        }
    }

    /// Projects the product outcome while preserving the charge-ledger disposition.
    pub fn map<U>(self, project: impl FnOnce(T) -> U) -> PaymentDecision<U> {
        PaymentDecision {
            outcome: project(self.outcome),
            has_charge_awaiting_reversal: self.has_charge_awaiting_reversal,
        }
    }
}

/// Reason a charge is in external reversal review.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ApprovalPark {
    /// An owned charge requires external reversal review without a more specific attempt reason.
    ChargeReversalRequired,
    /// Current application state conflicts with the approval. A later
    /// reconciled application can recheck the conflict.
    StateConflict(PaymentResolutionCode),
    /// The approved billing period ended. Reconciliation cannot apply it.
    ExpiredPeriod,
}

/// High-level lifecycle category for a canonical [`PaymentResolutionCode`].
///
/// Every resolution code belongs to exactly one category so callers can route
/// pre-submission stops, validation review, charge reversal review, and
/// completed external reversals exhaustively without maintaining string or
/// variant allowlists.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PaymentResolutionCategory {
    /// A local reservation expired. Review or processor observations may precede expiry.
    ReservationExpired,
    /// The attempt or reservation was deterministically stopped before any
    /// provider mutation was submitted. No money moved and no external reversal
    /// is required.
    StoppedBeforeSubmission,
    /// A provider-approved outcome could not be applied to current state and
    /// was parked for external refund or void.
    ParkedApproval(ApprovalPark),
    /// An approved payment-method validation requires reconciliation.
    ValidationReview,
    /// A previously observed provider charge was attested or reconciled as
    /// externally refunded or voided.
    ExternallyReversed,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PaymentResolutionCode {
    SubscriptionInitialCurrentSubscriptionConflict,
    SubscriptionInitialCurrentGrantConflict,
    SubscriptionInitialExternallyRefunded,
    SubscriptionInitialExternallyVoided,
    ProcessorChargeExternallyRefunded,
    ProcessorChargeExternallyVoided,
    SubscriptionInitialPreparedAttemptExpired,
    SubscriptionRenewalRetryStateChangedBeforeCharge,
    GatewayLiveReadinessFailedBeforeSubmission,
    GatewayTestReadinessFailedBeforeSubmission,
    GatewayMalformedBeforeSubmission,
    GatewayRequestRejectedBeforeSubmission,
    GatewayConfigurationBeforeSubmission,
    GatewayUnavailableBeforeSubmission,
    GatewayProviderRateLimitedBeforeSubmission,
    GatewayAccountRateLimitedBeforeSubmission,
    GatewayAccountMutationCooldownBeforeSubmission,
    HostChargeApprovedStaleState,
    SubscriptionApprovedRenewalStaleState,
    SubscriptionApprovedRecoveryStaleState,
    SubscriptionApprovedRecoveryInactiveReplacementMethod,
    SubscriptionApprovedPaymentMethodUpdateSubscriptionIneligible,
    SubscriptionApprovedPaymentMethodUpdateStaleState,
    SubscriptionApprovedPaymentMethodUpdateInactiveReplacementMethod,
    /// A prepared renewal or recovery was rejected before provider submission
    /// because its billing period had already ended.
    SubscriptionPeriodExpiredBeforeCharge,
    /// A provider-approved renewal, recovery, or initial charge arrived after
    /// its billing period ended. The charge is parked for external reversal
    /// and never applied to the subscription.
    SubscriptionApprovedPeriodExpired,
}

impl PaymentResolutionCode {
    pub const ALL: &'static [Self] = &[
        Self::SubscriptionInitialCurrentSubscriptionConflict,
        Self::SubscriptionInitialCurrentGrantConflict,
        Self::SubscriptionInitialExternallyRefunded,
        Self::SubscriptionInitialExternallyVoided,
        Self::ProcessorChargeExternallyRefunded,
        Self::ProcessorChargeExternallyVoided,
        Self::SubscriptionInitialPreparedAttemptExpired,
        Self::SubscriptionRenewalRetryStateChangedBeforeCharge,
        Self::GatewayLiveReadinessFailedBeforeSubmission,
        Self::GatewayTestReadinessFailedBeforeSubmission,
        Self::GatewayMalformedBeforeSubmission,
        Self::GatewayRequestRejectedBeforeSubmission,
        Self::GatewayConfigurationBeforeSubmission,
        Self::GatewayUnavailableBeforeSubmission,
        Self::GatewayProviderRateLimitedBeforeSubmission,
        Self::GatewayAccountRateLimitedBeforeSubmission,
        Self::GatewayAccountMutationCooldownBeforeSubmission,
        Self::HostChargeApprovedStaleState,
        Self::SubscriptionApprovedRenewalStaleState,
        Self::SubscriptionApprovedRecoveryStaleState,
        Self::SubscriptionApprovedRecoveryInactiveReplacementMethod,
        Self::SubscriptionApprovedPaymentMethodUpdateSubscriptionIneligible,
        Self::SubscriptionApprovedPaymentMethodUpdateStaleState,
        Self::SubscriptionApprovedPaymentMethodUpdateInactiveReplacementMethod,
        Self::SubscriptionPeriodExpiredBeforeCharge,
        Self::SubscriptionApprovedPeriodExpired,
    ];

    pub const RENEWAL_INFRASTRUCTURE_RETRY_CODES: &'static [Self] = &[
        Self::GatewayLiveReadinessFailedBeforeSubmission,
        Self::GatewayTestReadinessFailedBeforeSubmission,
        Self::GatewayMalformedBeforeSubmission,
        Self::GatewayRequestRejectedBeforeSubmission,
        Self::GatewayConfigurationBeforeSubmission,
        Self::GatewayUnavailableBeforeSubmission,
        Self::GatewayProviderRateLimitedBeforeSubmission,
        Self::GatewayAccountRateLimitedBeforeSubmission,
        Self::GatewayAccountMutationCooldownBeforeSubmission,
    ];

    pub const RENEWAL_INFRASTRUCTURE_PACING_CODES: &'static [Self] = &[
        Self::GatewayLiveReadinessFailedBeforeSubmission,
        Self::GatewayTestReadinessFailedBeforeSubmission,
        Self::GatewayMalformedBeforeSubmission,
        Self::GatewayRequestRejectedBeforeSubmission,
        Self::GatewayConfigurationBeforeSubmission,
        Self::GatewayUnavailableBeforeSubmission,
    ];

    /// Rate-limit outcomes that share the renewal fast-to-slow retry curve.
    /// Their durable codes remain distinct because their global cooldown
    /// scopes differ.
    pub const RENEWAL_RATE_LIMIT_PACING_CODES: &'static [Self] = &[
        Self::GatewayProviderRateLimitedBeforeSubmission,
        Self::GatewayAccountRateLimitedBeforeSubmission,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubscriptionInitialCurrentSubscriptionConflict => {
                "subscription_initial_current_subscription_conflict"
            }
            Self::SubscriptionInitialCurrentGrantConflict => {
                "subscription_initial_current_grant_conflict"
            }
            Self::SubscriptionInitialExternallyRefunded => {
                "subscription_initial_externally_refunded"
            }
            Self::SubscriptionInitialExternallyVoided => "subscription_initial_externally_voided",
            Self::ProcessorChargeExternallyRefunded => "processor_charge_externally_refunded",
            Self::ProcessorChargeExternallyVoided => "processor_charge_externally_voided",
            Self::SubscriptionInitialPreparedAttemptExpired => {
                "subscription_initial_prepared_attempt_expired"
            }
            Self::SubscriptionRenewalRetryStateChangedBeforeCharge => {
                "subscription_renewal_retry_state_changed_before_charge"
            }
            Self::GatewayLiveReadinessFailedBeforeSubmission => {
                "gateway_live_readiness_failed_before_submission"
            }
            Self::GatewayTestReadinessFailedBeforeSubmission => {
                "gateway_test_readiness_failed_before_submission"
            }
            Self::GatewayMalformedBeforeSubmission => "gateway_malformed_before_submission",
            Self::GatewayRequestRejectedBeforeSubmission => {
                "gateway_request_rejected_before_submission"
            }
            Self::GatewayConfigurationBeforeSubmission => "gateway_configuration_before_submission",
            Self::GatewayUnavailableBeforeSubmission => "gateway_unavailable_before_submission",
            Self::GatewayProviderRateLimitedBeforeSubmission => {
                "gateway_provider_rate_limited_before_submission"
            }
            Self::GatewayAccountRateLimitedBeforeSubmission => {
                "gateway_account_rate_limited_before_submission"
            }
            Self::GatewayAccountMutationCooldownBeforeSubmission => {
                "gateway_account_mutation_cooldown_before_submission"
            }
            Self::HostChargeApprovedStaleState => "host_charge_approved_stale_state",
            Self::SubscriptionApprovedRenewalStaleState => {
                "subscription_approved_renewal_stale_state"
            }
            Self::SubscriptionApprovedRecoveryStaleState => {
                "subscription_approved_recovery_stale_state"
            }
            Self::SubscriptionApprovedRecoveryInactiveReplacementMethod => {
                "subscription_approved_recovery_inactive_replacement_method"
            }
            Self::SubscriptionApprovedPaymentMethodUpdateSubscriptionIneligible => {
                "subscription_approved_payment_method_update_subscription_ineligible"
            }
            Self::SubscriptionApprovedPaymentMethodUpdateStaleState => {
                "subscription_approved_payment_method_update_stale_state"
            }
            Self::SubscriptionApprovedPaymentMethodUpdateInactiveReplacementMethod => {
                "subscription_approved_payment_method_update_inactive_replacement_method"
            }
            Self::SubscriptionPeriodExpiredBeforeCharge => {
                "subscription_period_expired_before_charge"
            }
            Self::SubscriptionApprovedPeriodExpired => "subscription_approved_period_expired",
        }
    }

    /// Returns the closed lifecycle category for this resolution code.
    pub const fn category(self) -> PaymentResolutionCategory {
        match self {
            Self::SubscriptionInitialPreparedAttemptExpired => {
                PaymentResolutionCategory::ReservationExpired
            }
            Self::SubscriptionRenewalRetryStateChangedBeforeCharge
            | Self::GatewayLiveReadinessFailedBeforeSubmission
            | Self::GatewayTestReadinessFailedBeforeSubmission
            | Self::GatewayMalformedBeforeSubmission
            | Self::GatewayRequestRejectedBeforeSubmission
            | Self::GatewayConfigurationBeforeSubmission
            | Self::GatewayUnavailableBeforeSubmission
            | Self::GatewayProviderRateLimitedBeforeSubmission
            | Self::GatewayAccountRateLimitedBeforeSubmission
            | Self::GatewayAccountMutationCooldownBeforeSubmission
            | Self::SubscriptionPeriodExpiredBeforeCharge => {
                PaymentResolutionCategory::StoppedBeforeSubmission
            }
            Self::SubscriptionInitialCurrentSubscriptionConflict
            | Self::SubscriptionInitialCurrentGrantConflict
            | Self::HostChargeApprovedStaleState
            | Self::SubscriptionApprovedRenewalStaleState
            | Self::SubscriptionApprovedRecoveryStaleState
            | Self::SubscriptionApprovedRecoveryInactiveReplacementMethod => {
                PaymentResolutionCategory::ParkedApproval(ApprovalPark::StateConflict(self))
            }
            Self::SubscriptionApprovedPeriodExpired => {
                PaymentResolutionCategory::ParkedApproval(ApprovalPark::ExpiredPeriod)
            }
            Self::SubscriptionApprovedPaymentMethodUpdateSubscriptionIneligible
            | Self::SubscriptionApprovedPaymentMethodUpdateStaleState
            | Self::SubscriptionApprovedPaymentMethodUpdateInactiveReplacementMethod => {
                PaymentResolutionCategory::ValidationReview
            }
            Self::SubscriptionInitialExternallyRefunded
            | Self::SubscriptionInitialExternallyVoided
            | Self::ProcessorChargeExternallyRefunded
            | Self::ProcessorChargeExternallyVoided => {
                PaymentResolutionCategory::ExternallyReversed
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("unknown payment resolution code")]
pub struct PaymentResolutionCodeParseError;

impl TryFrom<&str> for PaymentResolutionCode {
    type Error = PaymentResolutionCodeParseError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "subscription_initial_current_subscription_conflict" => {
                Ok(Self::SubscriptionInitialCurrentSubscriptionConflict)
            }
            "subscription_initial_current_grant_conflict" => {
                Ok(Self::SubscriptionInitialCurrentGrantConflict)
            }
            "subscription_initial_externally_refunded" => {
                Ok(Self::SubscriptionInitialExternallyRefunded)
            }
            "subscription_initial_externally_voided" => {
                Ok(Self::SubscriptionInitialExternallyVoided)
            }
            "processor_charge_externally_refunded" => Ok(Self::ProcessorChargeExternallyRefunded),
            "processor_charge_externally_voided" => Ok(Self::ProcessorChargeExternallyVoided),
            "subscription_initial_prepared_attempt_expired" => {
                Ok(Self::SubscriptionInitialPreparedAttemptExpired)
            }
            "subscription_renewal_retry_state_changed_before_charge" => {
                Ok(Self::SubscriptionRenewalRetryStateChangedBeforeCharge)
            }
            "gateway_live_readiness_failed_before_submission" => {
                Ok(Self::GatewayLiveReadinessFailedBeforeSubmission)
            }
            "gateway_test_readiness_failed_before_submission" => {
                Ok(Self::GatewayTestReadinessFailedBeforeSubmission)
            }
            "gateway_malformed_before_submission" => Ok(Self::GatewayMalformedBeforeSubmission),
            "gateway_request_rejected_before_submission" => {
                Ok(Self::GatewayRequestRejectedBeforeSubmission)
            }
            "gateway_configuration_before_submission" => {
                Ok(Self::GatewayConfigurationBeforeSubmission)
            }
            "gateway_unavailable_before_submission" => Ok(Self::GatewayUnavailableBeforeSubmission),
            "gateway_provider_rate_limited_before_submission" => {
                Ok(Self::GatewayProviderRateLimitedBeforeSubmission)
            }
            "gateway_account_rate_limited_before_submission" => {
                Ok(Self::GatewayAccountRateLimitedBeforeSubmission)
            }
            "gateway_account_mutation_cooldown_before_submission" => {
                Ok(Self::GatewayAccountMutationCooldownBeforeSubmission)
            }
            "host_charge_approved_stale_state" => Ok(Self::HostChargeApprovedStaleState),
            "subscription_approved_renewal_stale_state" => {
                Ok(Self::SubscriptionApprovedRenewalStaleState)
            }
            "subscription_approved_recovery_stale_state" => {
                Ok(Self::SubscriptionApprovedRecoveryStaleState)
            }
            "subscription_approved_recovery_inactive_replacement_method" => {
                Ok(Self::SubscriptionApprovedRecoveryInactiveReplacementMethod)
            }
            "subscription_approved_payment_method_update_subscription_ineligible" => {
                Ok(Self::SubscriptionApprovedPaymentMethodUpdateSubscriptionIneligible)
            }
            "subscription_approved_payment_method_update_stale_state" => {
                Ok(Self::SubscriptionApprovedPaymentMethodUpdateStaleState)
            }
            "subscription_approved_payment_method_update_inactive_replacement_method" => {
                Ok(Self::SubscriptionApprovedPaymentMethodUpdateInactiveReplacementMethod)
            }
            "subscription_period_expired_before_charge" => {
                Ok(Self::SubscriptionPeriodExpiredBeforeCharge)
            }
            "subscription_approved_period_expired" => Ok(Self::SubscriptionApprovedPeriodExpired),
            _ => Err(PaymentResolutionCodeParseError),
        }
    }
}

impl TryFrom<String> for PaymentResolutionCode {
    type Error = PaymentResolutionCodeParseError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_twenty_six_canonical_values_round_trip_exhaustively() {
        assert_eq!(PaymentResolutionCode::ALL.len(), 26);
        let values = PaymentResolutionCode::ALL
            .iter()
            .map(|code| code.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(values.len(), 26);
        for code in PaymentResolutionCode::ALL {
            assert_eq!(PaymentResolutionCode::try_from(code.as_str()), Ok(*code));
        }
        assert_eq!(
            PaymentResolutionCode::try_from("base_subscription_initial_prepared_attempt_expired"),
            Err(PaymentResolutionCodeParseError)
        );
        assert_eq!(
            PaymentResolutionCode::try_from("nmi_provider_rate_limited_before_submission"),
            Err(PaymentResolutionCodeParseError)
        );
    }

    #[test]
    fn retry_policy_sets_preserve_the_characterized_membership() {
        assert_eq!(
            PaymentResolutionCode::RENEWAL_INFRASTRUCTURE_RETRY_CODES.len(),
            9
        );
        assert_eq!(
            PaymentResolutionCode::RENEWAL_INFRASTRUCTURE_PACING_CODES.len(),
            6
        );
        assert_eq!(
            PaymentResolutionCode::RENEWAL_RATE_LIMIT_PACING_CODES,
            &[
                PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission,
                PaymentResolutionCode::GatewayAccountRateLimitedBeforeSubmission,
            ]
        );
        let pacing = PaymentResolutionCode::RENEWAL_INFRASTRUCTURE_PACING_CODES;
        assert!(
            !pacing.contains(&PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission)
        );
        assert!(
            !pacing.contains(&PaymentResolutionCode::GatewayAccountRateLimitedBeforeSubmission)
        );
        assert!(
            !pacing
                .contains(&PaymentResolutionCode::GatewayAccountMutationCooldownBeforeSubmission)
        );
        for code in pacing {
            assert!(PaymentResolutionCode::RENEWAL_INFRASTRUCTURE_RETRY_CODES.contains(code));
        }
    }

    #[test]
    fn infrastructure_retries_are_pre_submission_stops() {
        for code in PaymentResolutionCode::RENEWAL_INFRASTRUCTURE_RETRY_CODES {
            assert_eq!(
                code.category(),
                PaymentResolutionCategory::StoppedBeforeSubmission
            );
        }
    }
}
