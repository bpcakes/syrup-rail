#![warn(missing_docs)]

use thiserror::Error;

use crate::gateway::normalize_gateway_payment_diagnostics;
use crate::{
    ApprovedProcessorEvidence, GatewayPaymentDiagnostic, PaymentAttempt, PaymentAttemptKind,
    PaymentAttemptPhase, PaymentAttemptStatus, PaymentResolutionCode, ProcessorEvidence,
    Subscription,
};

/// Exhaustive product- and host-facing decision for a
/// [`SubscriptionEnrollmentPaymentResult`].
///
/// Separates applied subscription state, unsubmitted reservations, pending
/// confirmation (both lock-free fallback observations and durable `Unknown`,
/// submitted-pending, or non-parked `ReviewRequired` rows), parked approvals
/// awaiting external reversal, and terminal failures.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubscriptionPaymentDecision<'a> {
    /// The payment was approved and applied atomically to the returned
    /// subscription state.
    Applied(&'a Subscription),
    /// The attempt remains a token-free prepared reservation (`Pending` without
    /// `submitted_at`) and has not crossed the provider boundary.
    Prepared,
    /// Payment outcome confirmation is pending: either approved evidence could
    /// not yet be attached under the application lock, or the durable attempt
    /// is submitted-pending, `Unknown`, or in non-parked operator/reconciliation
    /// review.
    ConfirmationPending,
    /// A provider-approved charge could not be applied to current state and was
    /// parked for external refund or void. Subscription state was not applied
    /// and will not activate from reconciliation.
    ParkedApproval {
        /// Canonical reason the approved outcome was parked.
        code: PaymentResolutionCode,
    },
    /// The attempt was deterministically stopped before provider submission.
    StoppedBeforeSubmission {
        /// Canonical pre-submission stop code.
        code: PaymentResolutionCode,
    },
    /// The processor deterministically declined the payment.
    Declined,
    /// A previously observed charge was attested or reconciled as externally
    /// refunded or voided.
    ExternallyReversed {
        /// Canonical external-reversal code.
        code: PaymentResolutionCode,
    },
    /// The attempt failed terminally without applying subscription state.
    Failed,
}

/// Durable result of applying one subscription provider outcome.
///
/// Construction distinguishes an applied approval, a result that was not
/// applied, and approved evidence whose confirmation is still pending. A
/// subscription is therefore present only after the approval, payment method,
/// recurring economics, discount, processor charge, and host event have
/// committed in one transaction.
///
/// Equality compares this durable result only. Call-scoped gateway diagnostics
/// are intentionally excluded because an exact replay may not reproduce them.
#[derive(Clone, Debug)]
pub struct SubscriptionEnrollmentPaymentResult {
    attempt: PaymentAttempt,
    state: SubscriptionEnrollmentPaymentResultState,
    observation_diagnostics: Vec<GatewayPaymentDiagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SubscriptionEnrollmentPaymentResultState {
    Applied(Subscription),
    NotApplied,
    ConfirmationPending(ApprovedProcessorEvidence),
}

impl PartialEq for SubscriptionEnrollmentPaymentResult {
    fn eq(&self, other: &Self) -> bool {
        self.attempt == other.attempt && self.state == other.state
    }
}

impl Eq for SubscriptionEnrollmentPaymentResult {}

/// Invalid attempt state supplied to a payment-result constructor.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum SubscriptionEnrollmentPaymentResultBuildError {
    /// Returned when a `HostCharge` attempt is passed to a subscription result constructor.
    #[error("a subscription payment result requires a subscription attempt")]
    AttemptNotSubscription,
    /// Returned when `applied` is called with a non-`Approved` attempt.
    #[error("an applied payment result requires an approved attempt")]
    AppliedAttemptNotApproved,
    /// Returned when the supplied subscription ID differs from the attempt target.
    #[error("the applied subscription ID does not match the payment attempt target")]
    AppliedSubscriptionIdMismatch,
    /// Returned when the supplied subscription plan differs from the attempt target.
    #[error("the applied subscription plan does not match the payment attempt target")]
    AppliedSubscriptionPlanMismatch,
    /// Returned when `not_applied` is called with an `Approved` attempt.
    #[error("an approved attempt cannot produce a not-applied payment result")]
    NotAppliedAttemptApproved,
    /// Returned when `confirmation_pending` is called with an already `Approved` attempt.
    #[error("an approved attempt cannot produce a confirmation-pending payment result")]
    ConfirmationPendingAttemptApproved,
}

impl SubscriptionEnrollmentPaymentResult {
    /// Builds a result whose approved outcome was applied atomically.
    pub fn applied(
        attempt: PaymentAttempt,
        subscription: Subscription,
    ) -> Result<Self, SubscriptionEnrollmentPaymentResultBuildError> {
        require_subscription_attempt(&attempt)?;
        if attempt.status() != PaymentAttemptStatus::Approved {
            return Err(SubscriptionEnrollmentPaymentResultBuildError::AppliedAttemptNotApproved);
        }
        if attempt.request().target().subscription_id() != Some(subscription.id()) {
            return Err(
                SubscriptionEnrollmentPaymentResultBuildError::AppliedSubscriptionIdMismatch,
            );
        }
        if attempt.request().target().plan_key() != Some(subscription.plan_key()) {
            return Err(
                SubscriptionEnrollmentPaymentResultBuildError::AppliedSubscriptionPlanMismatch,
            );
        }
        Ok(Self {
            attempt,
            state: SubscriptionEnrollmentPaymentResultState::Applied(subscription),
            observation_diagnostics: Vec::new(),
        })
    }

    /// Builds a canonical result that did not apply subscription state.
    pub fn not_applied(
        attempt: PaymentAttempt,
    ) -> Result<Self, SubscriptionEnrollmentPaymentResultBuildError> {
        require_subscription_attempt(&attempt)?;
        if attempt.status() == PaymentAttemptStatus::Approved {
            return Err(SubscriptionEnrollmentPaymentResultBuildError::NotAppliedAttemptApproved);
        }
        Ok(Self {
            attempt,
            state: SubscriptionEnrollmentPaymentResultState::NotApplied,
            observation_diagnostics: Vec::new(),
        })
    }

    /// Returns a result for approved evidence that is durable but could not be
    /// attached to the locked attempt in this call. The durable attempt remains
    /// authoritative; callers must present this observation as confirmation
    /// pending rather than as the attempt's older status.
    pub fn confirmation_pending(
        attempt: PaymentAttempt,
        evidence: ApprovedProcessorEvidence,
    ) -> Result<Self, SubscriptionEnrollmentPaymentResultBuildError> {
        require_subscription_attempt(&attempt)?;
        if attempt.status() == PaymentAttemptStatus::Approved {
            return Err(
                SubscriptionEnrollmentPaymentResultBuildError::ConfirmationPendingAttemptApproved,
            );
        }
        Ok(Self {
            attempt,
            state: SubscriptionEnrollmentPaymentResultState::ConfirmationPending(evidence),
            observation_diagnostics: Vec::new(),
        })
    }

    /// Attaches payload-free diagnostics from the gateway observation applied
    /// by the current call.
    ///
    /// These diagnostics are foreground routing facts, not durable attempt
    /// state. A later replay reconstructs the canonical payment result from
    /// persisted processor evidence and may not contain them. Duplicate values
    /// are removed and order carries no chronology or precedence semantics.
    pub fn with_observation_diagnostics(
        mut self,
        diagnostics: Vec<GatewayPaymentDiagnostic>,
    ) -> Self {
        self.observation_diagnostics = normalize_gateway_payment_diagnostics(diagnostics);
        self
    }

    /// Returns payload-free diagnostics from the gateway observation applied
    /// by the current call. Route by membership rather than sequence.
    pub fn observation_diagnostics(&self) -> &[GatewayPaymentDiagnostic] {
        &self.observation_diagnostics
    }

    /// Deprecated alias for [`Self::with_observation_diagnostics`].
    #[deprecated(
        since = "0.5.1",
        note = "use SubscriptionEnrollmentPaymentResult::with_observation_diagnostics"
    )]
    pub fn with_gateway_diagnostics(self, diagnostics: Vec<GatewayPaymentDiagnostic>) -> Self {
        self.with_observation_diagnostics(diagnostics)
    }

    /// Deprecated alias for [`Self::observation_diagnostics`].
    #[deprecated(
        since = "0.5.1",
        note = "use SubscriptionEnrollmentPaymentResult::observation_diagnostics"
    )]
    pub fn gateway_diagnostics(&self) -> &[GatewayPaymentDiagnostic] {
        self.observation_diagnostics()
    }

    /// Returns the canonical durable payment attempt.
    pub const fn attempt(&self) -> &PaymentAttempt {
        &self.attempt
    }

    /// Returns the applied subscription when this result committed an approval.
    pub const fn subscription(&self) -> Option<&Subscription> {
        match &self.state {
            SubscriptionEnrollmentPaymentResultState::Applied(subscription) => Some(subscription),
            SubscriptionEnrollmentPaymentResultState::NotApplied
            | SubscriptionEnrollmentPaymentResultState::ConfirmationPending(_) => None,
        }
    }

    /// Returns the effective attempt status for this result, reporting
    /// [`PaymentAttemptStatus::Unknown`] when unattached approved evidence is
    /// still awaiting confirmation.
    pub const fn status(&self) -> PaymentAttemptStatus {
        match &self.state {
            SubscriptionEnrollmentPaymentResultState::ConfirmationPending(_) => {
                PaymentAttemptStatus::Unknown
            }
            SubscriptionEnrollmentPaymentResultState::Applied(_)
            | SubscriptionEnrollmentPaymentResultState::NotApplied => self.attempt.status(),
        }
    }

    /// Returns the processor evidence associated with this result, preferring
    /// unattached approved evidence when confirmation is pending.
    pub fn processor_evidence(&self) -> &ProcessorEvidence {
        match &self.state {
            SubscriptionEnrollmentPaymentResultState::ConfirmationPending(evidence) => {
                evidence.evidence()
            }
            SubscriptionEnrollmentPaymentResultState::Applied(_)
            | SubscriptionEnrollmentPaymentResultState::NotApplied => {
                self.attempt.state().processor_evidence()
            }
        }
    }

    /// Returns the exhaustive payment decision for this result.
    pub const fn decision(&self) -> SubscriptionPaymentDecision<'_> {
        match &self.state {
            SubscriptionEnrollmentPaymentResultState::Applied(subscription) => {
                SubscriptionPaymentDecision::Applied(subscription)
            }
            SubscriptionEnrollmentPaymentResultState::ConfirmationPending(_) => {
                SubscriptionPaymentDecision::ConfirmationPending
            }
            SubscriptionEnrollmentPaymentResultState::NotApplied => match self.attempt.phase() {
                PaymentAttemptPhase::Prepared => SubscriptionPaymentDecision::Prepared,
                PaymentAttemptPhase::SubmittedPending
                | PaymentAttemptPhase::OutcomeUnknown
                | PaymentAttemptPhase::UnsubmittedReview
                | PaymentAttemptPhase::SubmittedReviewRequired => {
                    SubscriptionPaymentDecision::ConfirmationPending
                }
                PaymentAttemptPhase::ParkedApproval { code } => {
                    SubscriptionPaymentDecision::ParkedApproval { code }
                }
                PaymentAttemptPhase::StoppedBeforeSubmission { code } => {
                    SubscriptionPaymentDecision::StoppedBeforeSubmission { code }
                }
                PaymentAttemptPhase::Declined => SubscriptionPaymentDecision::Declined,
                PaymentAttemptPhase::ExternallyReversed { code } => {
                    SubscriptionPaymentDecision::ExternallyReversed { code }
                }
                PaymentAttemptPhase::Failed => SubscriptionPaymentDecision::Failed,
                PaymentAttemptPhase::Approved => {
                    panic!("not-applied payment results cannot wrap an approved attempt")
                }
            },
        }
    }

    /// Returns whether payment outcome confirmation is still pending, covering
    /// both unattached approved evidence and durable submitted-pending,
    /// `Unknown`, or non-parked `ReviewRequired` attempts.
    ///
    /// Prepared reservations (`Pending` without `submitted_at`) and parked
    /// approvals awaiting external reversal return `false`.
    pub const fn is_confirmation_pending(&self) -> bool {
        matches!(
            self.decision(),
            SubscriptionPaymentDecision::ConfirmationPending
        )
    }

    /// Returns whether this result carries approved processor evidence that
    /// could not yet be attached to the locked attempt row in this call.
    pub const fn has_unattached_approved_evidence(&self) -> bool {
        matches!(
            &self.state,
            SubscriptionEnrollmentPaymentResultState::ConfirmationPending(_)
        )
    }

    /// Consumes the result into its original durable parts.
    ///
    /// This compatibility method drops observation-local diagnostics. Use
    /// [`Self::into_parts_with_observation_diagnostics`] when routing them matters.
    #[deprecated(
        note = "this drops observation diagnostics; use SubscriptionEnrollmentPaymentResult::into_parts_with_observation_diagnostics"
    )]
    pub fn into_parts(
        self,
    ) -> (
        PaymentAttempt,
        Option<Subscription>,
        Option<ProcessorEvidence>,
    ) {
        let (attempt, subscription, pending_evidence, _) =
            self.into_parts_with_observation_diagnostics();
        (attempt, subscription, pending_evidence)
    }

    /// Consumes the result without discarding observation-local diagnostics.
    pub fn into_parts_with_observation_diagnostics(
        self,
    ) -> (
        PaymentAttempt,
        Option<Subscription>,
        Option<ProcessorEvidence>,
        Vec<GatewayPaymentDiagnostic>,
    ) {
        let diagnostics = self.observation_diagnostics;
        let (attempt, subscription, pending_evidence) = match self.state {
            SubscriptionEnrollmentPaymentResultState::Applied(subscription) => {
                (self.attempt, Some(subscription), None)
            }
            SubscriptionEnrollmentPaymentResultState::NotApplied => (self.attempt, None, None),
            SubscriptionEnrollmentPaymentResultState::ConfirmationPending(evidence) => {
                (self.attempt, None, Some(evidence.into_evidence()))
            }
        };
        (attempt, subscription, pending_evidence, diagnostics)
    }

    /// Deprecated alias for [`Self::into_parts_with_observation_diagnostics`].
    #[deprecated(
        since = "0.5.1",
        note = "use SubscriptionEnrollmentPaymentResult::into_parts_with_observation_diagnostics"
    )]
    pub fn into_parts_with_gateway_diagnostics(
        self,
    ) -> (
        PaymentAttempt,
        Option<Subscription>,
        Option<ProcessorEvidence>,
        Vec<GatewayPaymentDiagnostic>,
    ) {
        self.into_parts_with_observation_diagnostics()
    }
}

fn require_subscription_attempt(
    attempt: &PaymentAttempt,
) -> Result<(), SubscriptionEnrollmentPaymentResultBuildError> {
    match attempt.kind() {
        PaymentAttemptKind::SubscriptionInitial
        | PaymentAttemptKind::SubscriptionRenewal
        | PaymentAttemptKind::SubscriptionRecovery
        | PaymentAttemptKind::SubscriptionPaymentMethodUpdate => Ok(()),
        PaymentAttemptKind::HostCharge => {
            Err(SubscriptionEnrollmentPaymentResultBuildError::AttemptNotSubscription)
        }
    }
}
