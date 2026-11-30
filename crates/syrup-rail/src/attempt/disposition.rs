#![warn(missing_docs)]

use chrono::{DateTime, Utc};

use crate::{
    PaymentAttemptState, PaymentAttemptStatus, PaymentResolutionCategory, PaymentResolutionCode,
};

/// Replay action for a durable payment attempt.
///
/// Provider submission and durable status are separate dimensions. A prepared
/// attempt (`Pending` with `submitted_at == None`) can resume to provider
/// submission, while an unsubmitted `ReviewRequired` attempt is locally
/// repairable (expirable once its stale window elapses) without contacting a
/// provider. Once an attempt has crossed the submission boundary or reached a
/// canonical review/terminal state, its recorded state is the authoritative
/// idempotency response.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PaymentAttemptReplayDisposition {
    /// The attempt is prepared (`Pending` without `submitted_at`) and a
    /// matching same-mode replay may continue to provider submission.
    ResumePrepared,
    /// The attempt is `ReviewRequired` without `submitted_at`; local replay
    /// checks whether its stale window has elapsed before returning its
    /// canonical result and never submits to a provider.
    RepairUnsubmittedReview,
    /// The attempt has crossed the submission boundary or reached a canonical
    /// outcome; replay returns its durable state without mutating live context.
    ReturnCanonical,
}

impl PaymentAttemptReplayDisposition {
    /// Returns whether replay can still proceed to a first provider submission.
    pub const fn may_reach_provider(self) -> bool {
        matches!(self, Self::ResumePrepared)
    }

    /// Returns whether the attempt is wholly local and eligible for stale
    /// unsubmitted expiry once its kind-specific window elapses.
    pub const fn is_locally_expirable(self) -> bool {
        matches!(self, Self::ResumePrepared | Self::RepairUnsubmittedReview)
    }

    /// Classifies raw `(status, submitted_at)` persistence scalars using the
    /// canonical replay state machine.
    pub const fn for_status_and_submission(
        status: PaymentAttemptStatus,
        submitted_at: Option<DateTime<Utc>>,
    ) -> Self {
        match (status, submitted_at) {
            (PaymentAttemptStatus::Pending, None) => Self::ResumePrepared,
            (PaymentAttemptStatus::ReviewRequired, None) => Self::RepairUnsubmittedReview,
            (PaymentAttemptStatus::Pending | PaymentAttemptStatus::ReviewRequired, Some(_))
            | (
                PaymentAttemptStatus::Approved
                | PaymentAttemptStatus::Declined
                | PaymentAttemptStatus::Unknown
                | PaymentAttemptStatus::Failed,
                _,
            ) => Self::ReturnCanonical,
        }
    }
}

/// Mutually exclusive lifecycle phase of a durable [`PaymentAttemptState`].
///
/// Combines [`PaymentAttemptStatus`], submission timestamp presence, and
/// [`PaymentResolutionCategory`] so callers do not have to cross-match raw
/// status, `submitted_at`, and optional `resolution_code` fields by hand.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PaymentAttemptPhase {
    /// Durable token-free reservation (`Pending` without `submitted_at`) that
    /// has not yet been admitted to provider submission.
    Prepared,
    /// Admitted to provider submission (`Pending` with `submitted_at`) while
    /// awaiting a recorded provider outcome.
    SubmittedPending,
    /// Indeterminate provider or reconciliation observation (`Unknown`)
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
    ParkedApproval {
        /// Exact canonical reason the approved outcome was parked.
        code: PaymentResolutionCode,
    },
    /// Deterministically applied approval (`Approved`).
    Approved,
    /// Deterministically declined by the processor (`Declined`).
    Declined,
    /// Terminally stopped before provider submission (`Failed` with a
    /// [`PaymentResolutionCategory::StoppedBeforeSubmission`] code).
    StoppedBeforeSubmission {
        /// Exact canonical reason submission did not occur.
        code: PaymentResolutionCode,
    },
    /// Terminally attested or reconciled as externally refunded or voided
    /// (`Failed` with a [`PaymentResolutionCategory::ExternallyReversed`] code).
    ExternallyReversed {
        /// Exact canonical external-reversal code.
        code: PaymentResolutionCode,
    },
    /// Terminal failure (`Failed` without a pre-submission or external-reversal
    /// resolution code).
    Failed,
}

impl PaymentAttemptPhase {
    /// Derives the canonical phase of `state`.
    pub const fn from_state(state: &PaymentAttemptState) -> Self {
        let submitted = state.timestamps().submitted_at().is_some();
        match state.status() {
            PaymentAttemptStatus::Pending => {
                if submitted {
                    Self::SubmittedPending
                } else {
                    Self::Prepared
                }
            }
            PaymentAttemptStatus::Unknown => Self::OutcomeUnknown,
            PaymentAttemptStatus::ReviewRequired => match state.resolution_code() {
                Some(code)
                    if matches!(code.category(), PaymentResolutionCategory::ParkedApproval) =>
                {
                    Self::ParkedApproval { code }
                }
                _ if submitted => Self::SubmittedReviewRequired,
                _ => Self::UnsubmittedReview,
            },
            PaymentAttemptStatus::Approved => Self::Approved,
            PaymentAttemptStatus::Declined => Self::Declined,
            PaymentAttemptStatus::Failed => match state.resolution_code() {
                Some(code) => match code.category() {
                    PaymentResolutionCategory::StoppedBeforeSubmission => {
                        Self::StoppedBeforeSubmission { code }
                    }
                    PaymentResolutionCategory::ExternallyReversed => {
                        Self::ExternallyReversed { code }
                    }
                    PaymentResolutionCategory::ParkedApproval => Self::Failed,
                },
                None => Self::Failed,
            },
        }
    }

    /// Returns whether final payment confirmation is still pending
    /// reconciliation or operator resolution.
    ///
    /// Prepared reservations (`Prepared`) and parked approvals awaiting
    /// external refund or void (`ParkedApproval`) are excluded: prepared work
    /// has not been submitted, and parked approvals will never apply to
    /// subscription or host-target state.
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
                | Self::StoppedBeforeSubmission { .. }
                | Self::ExternallyReversed { .. }
                | Self::Failed
        )
    }
}
