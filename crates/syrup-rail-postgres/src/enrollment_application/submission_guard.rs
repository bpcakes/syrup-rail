use sqlx::{PgPool, Postgres, Transaction};
use sqlx_core::transaction::TransactionManager;
use syrup_rail::{
    GatewayNotSubmittedError, GatewayPaymentMethodReference, PaymentAttempt, PaymentAttemptStatus,
    SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentReservation,
    SubscriptionEnrollmentSubmissionOutcome, SubscriptionPaymentMethodReplacement,
    SubscriptionPaymentMethodReplacementSubmissionOutcome, SubscriptionPeriodExpiryPolicy,
    SubscriptionPhase, SubscriptionRecoveryReservation, SubscriptionRecoverySubmissionOutcome,
    SubscriptionRenewalReservation, SubscriptionRenewalSubmissionOutcome,
};

use crate::{BillingTransactionCoordinator, SubscriptionOfferStore};

use super::{
    AdmittedSubscriptionEnrollment, AdmittedSubscriptionPaymentMethodReplacement,
    AdmittedSubscriptionRecovery, AdmittedSubscriptionRenewal, AttemptResolutionStatus,
    GatewayNotSubmittedPolicy, INVALID_APPLICATION_STATE, OutcomeApplication, OutcomeReservation,
    OutcomeResolutionBoundary, OutcomeResolutionCommand, SubscriptionEnrollmentAdmissionOutcome,
    SubscriptionEnrollmentApplicationError, SubscriptionPaymentMethodReplacementAdmissionOutcome,
    SubscriptionRecoveryAdmissionOutcome, SubscriptionRenewalAdmissionOutcome,
    lock_expected_reservation_attempt, lock_subscription_aggregate, mutation_error_evidence,
    payment_result_for_reservation_attempt, resolve_renewal_non_approved_outcome,
    restore_prepared_attempt_submission, set_application_timeouts,
};

const NESTED_ENROLLMENT_ADMISSION_TEXT: &str =
    "subscription enrollment admission requires a top-level transaction";
const NESTED_RECOVERY_ADMISSION_TEXT: &str =
    "subscription recovery admission requires a top-level transaction";
const NESTED_PAYMENT_METHOD_REPLACEMENT_ADMISSION_TEXT: &str =
    "subscription payment method replacement admission requires a top-level transaction";
const NESTED_RENEWAL_ADMISSION_TEXT: &str =
    "subscription renewal admission requires a top-level transaction";

fn ensure_top_level_transaction(
    transaction: &Transaction<'_, Postgres>,
    message: &'static str,
) -> Result<(), SubscriptionEnrollmentApplicationError> {
    if <Postgres as sqlx::Database>::TransactionManager::get_transaction_depth(transaction) != 1 {
        return Err(SubscriptionEnrollmentApplicationError::InvalidState(
            message,
        ));
    }
    Ok(())
}

fn ensure_admitted_reservation_matches(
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

/// Owns and commits final enrollment admission before exposing a one-shot
/// submission capability. A rolled-back transaction can never yield the
/// capability consumed by [`super::submit_admitted_subscription_enrollment`].
pub async fn admit_subscription_enrollment_submission(
    pool: &PgPool,
    offers: &dyn SubscriptionOfferStore,
    reservation: &SubscriptionEnrollmentReservation,
) -> Result<SubscriptionEnrollmentAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    let transaction = pool.begin().await?;
    admit_subscription_enrollment_submission_with_transaction(transaction, offers, reservation)
        .await
}

/// Runs final enrollment admission on a caller-owned top-level transaction,
/// commits it, and only then exposes the one-shot submission capability.
pub async fn admit_subscription_enrollment_submission_with_transaction(
    mut transaction: Transaction<'_, Postgres>,
    offers: &dyn SubscriptionOfferStore,
    reservation: &SubscriptionEnrollmentReservation,
) -> Result<SubscriptionEnrollmentAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    ensure_top_level_transaction(&transaction, NESTED_ENROLLMENT_ADMISSION_TEXT)?;
    let outcome = crate::admit_subscription_enrollment_submission_in_transaction(
        &mut transaction,
        offers,
        reservation,
    )
    .await?;
    transaction.commit().await?;
    Ok(match outcome {
        SubscriptionEnrollmentSubmissionOutcome::Admitted(attempt) => {
            SubscriptionEnrollmentAdmissionOutcome::Admitted(Box::new(
                AdmittedSubscriptionEnrollment::new(reservation.clone(), attempt),
            ))
        }
        SubscriptionEnrollmentSubmissionOutcome::AlreadyAdmitted(attempt) => {
            SubscriptionEnrollmentAdmissionOutcome::AlreadyAdmitted(attempt)
        }
        SubscriptionEnrollmentSubmissionOutcome::Rejected { attempt, reason } => {
            SubscriptionEnrollmentAdmissionOutcome::Rejected { attempt, reason }
        }
    })
}

/// Commits final recovery admission before exposing its one-shot capability.
///
/// This historical entrypoint opens its own transaction and admits with
/// [`SubscriptionPeriodExpiryPolicy::Disabled`].
#[deprecated(
    since = "0.7.0",
    note = "pass an explicit SubscriptionPeriodExpiryPolicy via admit_subscription_recovery_submission_with_policy or admit_subscription_recovery_submission_with_transaction"
)]
pub async fn admit_subscription_recovery_submission(
    pool: &PgPool,
    reservation: &SubscriptionRecoveryReservation,
) -> Result<SubscriptionRecoveryAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    admit_subscription_recovery_submission_with_policy(
        pool,
        reservation,
        SubscriptionPeriodExpiryPolicy::Disabled,
    )
    .await
}

/// Final recovery admission on a pool connection under an explicit
/// billing-period expiry policy.
pub async fn admit_subscription_recovery_submission_with_policy(
    pool: &PgPool,
    reservation: &SubscriptionRecoveryReservation,
    expiry_policy: SubscriptionPeriodExpiryPolicy,
) -> Result<SubscriptionRecoveryAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    let transaction = pool.begin().await?;
    admit_subscription_recovery_submission_with_transaction(transaction, reservation, expiry_policy)
        .await
}

/// Runs final recovery admission on a caller-owned transaction, commits that
/// transaction, and only then exposes the one-shot submission capability.
///
/// A host may first take its own locks and repeat its own target,
/// accepted-terms, and cancellation checks on `transaction`; the same commit
/// then publishes those checks together with the admission. The transaction is
/// consumed: an admission error or a failed commit returns an error, drops the
/// transaction so it rolls back, and never yields authority. No provider I/O
/// happens here, and an already-admitted attempt never yields another
/// capability.
///
/// `transaction` must be a top-level transaction. A nested transaction would
/// commit only a savepoint, so its outer transaction could still roll back
/// after authority was returned; it is rejected before any admission work.
///
/// A semantic rejection terminalizes the prepared attempt and commits that
/// rejection. Under [`SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods`], a
/// reserved period that ended at or before the database clock is rejected as
/// [`syrup_rail::SubscriptionRecoverySubmissionRejection::BillingPeriodExpired`].
pub async fn admit_subscription_recovery_submission_with_transaction(
    mut transaction: Transaction<'_, Postgres>,
    reservation: &SubscriptionRecoveryReservation,
    expiry_policy: SubscriptionPeriodExpiryPolicy,
) -> Result<SubscriptionRecoveryAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    ensure_top_level_transaction(&transaction, NESTED_RECOVERY_ADMISSION_TEXT)?;
    let outcome =
        crate::attempts::admit_subscription_recovery_submission_with_policy_in_transaction(
            &mut transaction,
            reservation,
            expiry_policy,
        )
        .await?;
    transaction.commit().await?;
    Ok(match outcome {
        SubscriptionRecoverySubmissionOutcome::Admitted(attempt) => {
            SubscriptionRecoveryAdmissionOutcome::Admitted(Box::new(
                AdmittedSubscriptionRecovery::new(reservation.clone(), attempt),
            ))
        }
        SubscriptionRecoverySubmissionOutcome::AlreadyAdmitted(attempt) => {
            SubscriptionRecoveryAdmissionOutcome::AlreadyAdmitted(attempt)
        }
        SubscriptionRecoverySubmissionOutcome::Rejected { attempt, reason } => {
            SubscriptionRecoveryAdmissionOutcome::Rejected { attempt, reason }
        }
    })
}

/// Commits final payment-method replacement admission before exposing its
/// one-shot Customer Vault capability.
pub async fn admit_subscription_payment_method_replacement(
    pool: &PgPool,
    reservation: &SubscriptionPaymentMethodReplacement,
) -> Result<
    SubscriptionPaymentMethodReplacementAdmissionOutcome,
    SubscriptionEnrollmentApplicationError,
> {
    let transaction = pool.begin().await?;
    admit_subscription_payment_method_replacement_with_transaction(transaction, reservation).await
}

/// Runs final payment-method replacement admission on a caller-owned top-level
/// transaction, commits it, and only then exposes the Customer Vault
/// capability.
pub async fn admit_subscription_payment_method_replacement_with_transaction(
    mut transaction: Transaction<'_, Postgres>,
    reservation: &SubscriptionPaymentMethodReplacement,
) -> Result<
    SubscriptionPaymentMethodReplacementAdmissionOutcome,
    SubscriptionEnrollmentApplicationError,
> {
    ensure_top_level_transaction(
        &transaction,
        NESTED_PAYMENT_METHOD_REPLACEMENT_ADMISSION_TEXT,
    )?;
    let outcome = crate::admit_subscription_payment_method_replacement_in_transaction(
        &mut transaction,
        reservation,
    )
    .await?;
    transaction.commit().await?;
    Ok(match outcome {
        SubscriptionPaymentMethodReplacementSubmissionOutcome::Admitted(attempt) => {
            SubscriptionPaymentMethodReplacementAdmissionOutcome::Admitted(Box::new(
                AdmittedSubscriptionPaymentMethodReplacement::new(reservation.clone(), attempt),
            ))
        }
        SubscriptionPaymentMethodReplacementSubmissionOutcome::AlreadyAdmitted(attempt) => {
            SubscriptionPaymentMethodReplacementAdmissionOutcome::AlreadyAdmitted(attempt)
        }
        SubscriptionPaymentMethodReplacementSubmissionOutcome::Rejected { attempt, reason } => {
            SubscriptionPaymentMethodReplacementAdmissionOutcome::Rejected { attempt, reason }
        }
    })
}

/// Commits final automatic-renewal admission and captures the exact stored credential.
///
/// This historical entrypoint admits with
/// [`SubscriptionPeriodExpiryPolicy::Disabled`].
#[deprecated(
    since = "0.7.0",
    note = "pass an explicit SubscriptionPeriodExpiryPolicy via admit_subscription_renewal_submission_with_policy or admit_subscription_renewal_submission_with_transaction"
)]
pub async fn admit_subscription_renewal_submission(
    pool: &PgPool,
    reservation: &SubscriptionRenewalReservation,
) -> Result<SubscriptionRenewalAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    admit_subscription_renewal_submission_with_policy(
        pool,
        reservation,
        SubscriptionPeriodExpiryPolicy::Disabled,
    )
    .await
}

/// Final automatic-renewal admission under an explicit expiry policy.
pub async fn admit_subscription_renewal_submission_with_policy(
    pool: &PgPool,
    reservation: &SubscriptionRenewalReservation,
    expiry_policy: SubscriptionPeriodExpiryPolicy,
) -> Result<SubscriptionRenewalAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    let transaction = pool.begin().await?;
    admit_subscription_renewal_submission_with_transaction(transaction, reservation, expiry_policy)
        .await
}

/// Runs final automatic-renewal admission on a caller-owned top-level
/// transaction, commits it, and only then exposes the one-shot recurring-sale
/// capability.
pub async fn admit_subscription_renewal_submission_with_transaction(
    mut transaction: Transaction<'_, Postgres>,
    reservation: &SubscriptionRenewalReservation,
    expiry_policy: SubscriptionPeriodExpiryPolicy,
) -> Result<SubscriptionRenewalAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    ensure_top_level_transaction(&transaction, NESTED_RENEWAL_ADMISSION_TEXT)?;
    let outcome =
        crate::attempts::admit_subscription_renewal_submission_with_policy_in_transaction(
            &mut transaction,
            reservation,
            expiry_policy,
        )
        .await?;
    let outcome = match outcome {
        SubscriptionRenewalSubmissionOutcome::Admitted(attempt) => {
            let identity = reservation.identity();
            let reference = sqlx::query_scalar::<_, String>(
                r#"
                SELECT gateway_payment_method_reference
                FROM billing_payment_methods
                WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
                    AND gateway_account_id = $4 AND status = 'active'
                FOR SHARE
                "#,
            )
            .bind(reservation.expected_state().payment_method_id().as_uuid())
            .bind(identity.billing_scope_id().as_uuid())
            .bind(identity.subscriber_id().as_uuid())
            .bind(identity.gateway_account_id().as_uuid())
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
                INVALID_APPLICATION_STATE,
            ))?;
            let payment_method_reference =
                GatewayPaymentMethodReference::new(reference).map_err(|_| {
                    SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE)
                })?;
            // Only an applied renewal or recovery approval sets the phase to
            // `recurring`, and either one pays the period that was due, so
            // under the admission lock `paid_trial` means this sale is the
            // first recurring charge after the trial.
            let phase = sqlx::query_scalar::<_, String>(
                r#"
                SELECT phase
                FROM billing_subscriptions
                WHERE id = $1 AND billing_scope_id = $2 AND subscriber_id = $3
                "#,
            )
            .bind(reservation.subscription_id().as_uuid())
            .bind(identity.billing_scope_id().as_uuid())
            .bind(identity.subscriber_id().as_uuid())
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or(SubscriptionEnrollmentApplicationError::InvalidState(
                INVALID_APPLICATION_STATE,
            ))?
            .parse::<SubscriptionPhase>()
            .map_err(|_| {
                SubscriptionEnrollmentApplicationError::InvalidState(INVALID_APPLICATION_STATE)
            })?;
            SubscriptionRenewalAdmissionOutcome::Admitted(Box::new(
                AdmittedSubscriptionRenewal::new(
                    reservation.clone(),
                    attempt,
                    payment_method_reference,
                    phase,
                ),
            ))
        }
        SubscriptionRenewalSubmissionOutcome::AlreadyAdmitted(attempt) => {
            SubscriptionRenewalAdmissionOutcome::AlreadyAdmitted(attempt)
        }
        SubscriptionRenewalSubmissionOutcome::Rejected { attempt, reason } => {
            SubscriptionRenewalAdmissionOutcome::Rejected { attempt, reason }
        }
    };
    transaction.commit().await?;
    Ok(outcome)
}

/// Consumes an admitted enrollment capability when the caller aborts before
/// contacting the gateway, atomically clearing `submitted_at` so a same-key
/// retry can resume the prepared attempt. Concurrent terminal outcomes remain
/// canonical.
pub async fn restore_admitted_subscription_enrollment_before_submission(
    pool: &PgPool,
    admission: AdmittedSubscriptionEnrollment,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let reservation = OutcomeReservation::Initial(admission.reservation());
    ensure_admitted_reservation_matches(admission.attempt(), reservation)?;
    restore_admitted_attempt_for_retry(pool, reservation)
        .await
        .map(OutcomeApplication::into_payment)
}

/// Consumes an admitted recovery capability when the caller aborts before
/// contacting the gateway, atomically clearing `submitted_at` so a same-key
/// retry can resume the prepared attempt. Concurrent terminal outcomes remain
/// canonical.
pub async fn restore_admitted_subscription_recovery_before_submission(
    pool: &PgPool,
    admission: AdmittedSubscriptionRecovery,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let reservation = OutcomeReservation::Recovery(admission.reservation());
    ensure_admitted_reservation_matches(admission.attempt(), reservation)?;
    restore_admitted_attempt_for_retry(pool, reservation)
        .await
        .map(OutcomeApplication::into_payment)
}

/// Consumes an admitted payment-method replacement capability when the caller
/// aborts before contacting the gateway, atomically clearing `submitted_at` so
/// a same-key retry can resume the prepared attempt. Concurrent terminal
/// outcomes remain canonical.
pub async fn restore_admitted_subscription_payment_method_replacement_before_submission(
    pool: &PgPool,
    admission: AdmittedSubscriptionPaymentMethodReplacement,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let reservation = OutcomeReservation::PaymentMethodReplacement(admission.reservation());
    ensure_admitted_reservation_matches(admission.attempt(), reservation)?;
    restore_admitted_attempt_for_retry(pool, reservation)
        .await
        .map(OutcomeApplication::into_payment)
}

/// Consumes an admitted automatic-renewal capability when the caller proves
/// before contacting the gateway that the charge will not be submitted.
///
/// Automatic renewal does not resume prepared attempts, so this resolves the
/// attempt terminally at the admitted-not-submitted boundary, clears
/// `submitted_at`, records any implied rate-limit cooldown, and leaves
/// subscription dunning untouched.
pub async fn abort_admitted_subscription_renewal_before_submission(
    pool: &PgPool,
    coordinator: &dyn BillingTransactionCoordinator,
    admission: AdmittedSubscriptionRenewal,
    error: &GatewayNotSubmittedError,
) -> Result<SubscriptionEnrollmentPaymentResult, SubscriptionEnrollmentApplicationError> {
    let reservation = OutcomeReservation::Renewal(admission.reservation());
    ensure_admitted_reservation_matches(admission.attempt(), reservation)?;
    let evidence = mutation_error_evidence(error.detail());
    let policy = GatewayNotSubmittedPolicy::for_error(error);
    resolve_renewal_non_approved_outcome(
        pool,
        coordinator,
        admission.reservation(),
        &evidence,
        OutcomeResolutionCommand::non_approved(
            AttemptResolutionStatus::Failed,
            Some(policy.resolution_code()),
            policy.cooldown(),
            OutcomeResolutionBoundary::AdmittedNotSubmitted,
        ),
    )
    .await
    .map(OutcomeApplication::into_payment)
}

/// Atomically returns an admitted-but-unsubmitted attempt to its prepared
/// state when a control-plane check proves that the mutation endpoint was not
/// contacted. Concurrent terminal outcomes remain canonical.
pub(super) async fn restore_admitted_attempt_for_retry(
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
    let attempt = lock_expected_reservation_attempt(&mut transaction, reservation).await?;
    let restored = attempt.status() == PaymentAttemptStatus::Pending
        && attempt.state().timestamps().submitted_at().is_some();
    if restored {
        restore_prepared_attempt_submission(&mut transaction, &attempt).await?;
    }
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
