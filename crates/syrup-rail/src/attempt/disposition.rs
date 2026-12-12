#![warn(missing_docs)]

use crate::{
    ApprovalPark, PaymentAttempt, PaymentAttemptStatus, PaymentResolutionCategory,
    PaymentResolutionCode,
};

/// Replay action for a durable payment attempt.
///
/// Provider submission and durable status are separate dimensions. A prepared
/// attempt (pending without admission or retained charge evidence) can resume to provider
/// submission, while an unsubmitted `ReviewRequired` attempt is locally
/// repairable (expirable once its stale window elapses) without contacting a
/// provider. Once an attempt has crossed the submission boundary or reached a
/// canonical review/terminal state, its recorded state is the authoritative
/// idempotency response.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PaymentAttemptReplayDisposition {
    /// The attempt is prepared and a
    /// matching same-mode replay may continue to provider submission.
    ResumePrepared,
    /// An automatic renewal is reserved by its worker. Repeating the renewal
    /// command skips this reservation until the worker admits it or it expires.
    AwaitPreparedRenewal,
    /// The unsubmitted attempt needs local expiry revalidation. A replay can
    /// return the recorded outcome or expire it without contacting the provider.
    CheckLocalExpiry,
    /// The attempt has crossed the submission boundary or reached a canonical
    /// outcome; replay returns its durable state without mutating live context.
    ReturnCanonical,
}

impl PaymentAttemptReplayDisposition {
    /// Returns whether replay can still proceed to a first provider submission.
    pub const fn may_reach_provider(self) -> bool {
        matches!(self, Self::ResumePrepared)
    }
}

/// Mutually exclusive lifecycle phase of a durable [`PaymentAttempt`].
///
/// Combines [`PaymentAttemptStatus`], submission timestamp presence, primary charge
/// disposition, and [`PaymentResolutionCategory`] for the observed attempt.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PaymentAttemptPhase {
    /// Durable pending reservation with no recorded admission or processor charge.
    Prepared,
    /// Admitted to provider submission (`Pending` with `submitted_at`) while
    /// awaiting its first retained processor charge or recorded outcome.
    SubmittedPending,
    /// Indeterminate provider outcome or separately retained approval
    /// awaiting confirmation.
    OutcomeUnknown,
    /// Escalated to review without a recorded submission timestamp and without
    /// a parked-approval code. Locally expirable once its stale window elapses
    /// or resolvable through operator review.
    UnsubmittedReview,
    /// Escalated to operator or reconciliation review after provider submission
    /// without a parked-approval code. Confirmation remains pending until
    /// reconciliation or operator review resolves it.
    SubmittedReviewRequired,
    /// Provider-approved outcome that could not be applied to current state and
    /// was parked for external refund or void.
    ParkedApproval(ApprovalPark),
    /// Deterministically applied approval (`Approved`).
    Approved,
    /// Deterministically declined by the processor (`Declined`).
    Declined,
    /// A stale local reservation expired, possibly after review of processor evidence.
    ReservationExpired,
    /// Terminal failure established to have occurred before provider submission.
    StoppedBeforeSubmission {
        /// Reason recorded by the ledger.
        code: PaymentResolutionCode,
    },
    /// Terminally attested or reconciled as externally refunded or voided
    /// for this attempt's sale identity (`Failed` with a verified
    /// [`PaymentResolutionCategory::ExternallyReversed`] code).
    ExternallyReversed {
        /// Exact canonical external-reversal code.
        code: PaymentResolutionCode,
    },
    /// Terminal failure (`Failed` without a pre-submission or external-reversal
    /// resolution code).
    Failed {
        /// Whether the attempt ledger recorded admission to submission.
        submission_recorded: bool,
    },
}

impl PaymentAttemptPhase {
    pub(super) const fn from_attempt(attempt: &PaymentAttempt) -> Self {
        let state = attempt.state();
        let resolution = match state.resolution_code() {
            Some(code) => Some((code.category(), code)),
            None => None,
        };
        if state.status().is_resolvable() {
            let primary = match attempt.reversal_review() {
                Some(crate::ChargeReversalReview::Primary(park)) => Some(park),
                _ => None,
            };
            // Expiry is permanent. Otherwise retain the attempt's explicit review
            // reason, or the primary charge's reason when only the charge records it.
            let park = match (primary, state.status(), resolution) {
                (Some(ApprovalPark::ExpiredPeriod), _, _) => Some(ApprovalPark::ExpiredPeriod),
                (
                    _,
                    PaymentAttemptStatus::ReviewRequired,
                    Some((PaymentResolutionCategory::ParkedApproval(park), _)),
                ) => Some(park),
                _ => primary,
            };
            if let Some(park) = park {
                return Self::ParkedApproval(park);
            }
        }
        match (state.status(), resolution) {
            (PaymentAttemptStatus::Pending, _) => match attempt.charge_disposition {
                crate::AttemptChargeDisposition::Unobserved
                    if state.timestamps().submitted_at().is_some() =>
                {
                    Self::SubmittedPending
                }
                crate::AttemptChargeDisposition::Unobserved
                    if matches!(attempt.kind(), crate::PaymentAttemptKind::HostCharge)
                        && (!state.processor_evidence().is_empty()
                            || state.resolution_code().is_some()
                            || state.timestamps().resolved_at().is_some()
                            || !matches!(
                                state.lifecycle(),
                                super::PaymentAttemptLifecycle {
                                    state: crate::GatewayLifecycleState::Unknown,
                                    action: None,
                                    effective_at: None,
                                    reconciled_at: None
                                }
                            )) =>
                {
                    Self::OutcomeUnknown
                }
                crate::AttemptChargeDisposition::Unobserved => Self::Prepared,
                _ => Self::OutcomeUnknown,
            },
            (PaymentAttemptStatus::Unknown, _) => Self::OutcomeUnknown,
            (PaymentAttemptStatus::ReviewRequired, _)
                if state.timestamps().submitted_at().is_some() =>
            {
                Self::SubmittedReviewRequired
            }
            (PaymentAttemptStatus::ReviewRequired, _) => Self::UnsubmittedReview,
            (PaymentAttemptStatus::Approved, _) => Self::Approved,
            (PaymentAttemptStatus::Declined, _) => Self::Declined,
            (
                PaymentAttemptStatus::Failed,
                Some((PaymentResolutionCategory::StoppedBeforeSubmission, code)),
            ) => Self::StoppedBeforeSubmission { code },
            (
                PaymentAttemptStatus::Failed,
                Some((PaymentResolutionCategory::ExternallyReversed, _)),
            ) if matches!(
                attempt.sale_attestation,
                crate::AttemptSaleAttestation::Unverified
            ) =>
            {
                if state.timestamps().submitted_at().is_some() {
                    Self::SubmittedReviewRequired
                } else {
                    Self::UnsubmittedReview
                }
            }
            (
                PaymentAttemptStatus::Failed,
                Some((PaymentResolutionCategory::ExternallyReversed, code)),
            ) => Self::ExternallyReversed { code },
            (
                PaymentAttemptStatus::Failed,
                Some((PaymentResolutionCategory::ReservationExpired, _)),
            ) => Self::ReservationExpired,
            (PaymentAttemptStatus::Failed, _) => Self::Failed {
                submission_recorded: state.timestamps().submitted_at().is_some(),
            },
        }
    }

    /// Returns whether final payment confirmation is still pending
    /// reconciliation or operator resolution.
    ///
    /// Prepared reservations (`Prepared`) and parked approvals awaiting
    /// external refund or void (`ParkedApproval`) return false.
    pub const fn is_confirmation_pending(self) -> bool {
        matches!(
            self,
            Self::SubmittedPending
                | Self::OutcomeUnknown
                | Self::UnsubmittedReview
                | Self::SubmittedReviewRequired
        )
    }

    /// Returns whether this phase represents a closed terminal outcome.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Approved
                | Self::Declined
                | Self::ReservationExpired
                | Self::StoppedBeforeSubmission { .. }
                | Self::ExternallyReversed { .. }
                | Self::Failed { .. }
        )
    }
}
