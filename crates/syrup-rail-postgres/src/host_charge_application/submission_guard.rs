use sqlx::{PgPool, Postgres, Transaction};
use sqlx_core::transaction::TransactionManager;
use syrup_rail::{
    HostChargePaymentResult, HostChargeReservation, PaymentAttempt, PaymentAttemptStatus,
};

use crate::{
    HostChargeSubmissionOutcome, HostChargeTargetStore,
    admit_host_charge_submission_in_transaction,
    attempts::find_payment_attempt_by_id_on_connection,
    enrollment_application::{restore_prepared_attempt_submission, set_application_timeouts},
    host_charges::host_charge_attempt_matches_reservation,
};

use super::{
    AdmittedHostCharge, HostChargeAdmissionOutcome, HostChargeApplicationError,
    HostChargeResolutionApplication, INVALID_HOST_CHARGE_STATE, lock_expected_host_charge,
};

const NESTED_HOST_CHARGE_ADMISSION_TEXT: &str =
    "host charge admission requires a top-level transaction";

fn ensure_admitted_host_charge_matches(
    attempt: &PaymentAttempt,
    reservation: &HostChargeReservation,
) -> Result<(), HostChargeApplicationError> {
    if !host_charge_attempt_matches_reservation(attempt, reservation)
        || attempt.status() != PaymentAttemptStatus::Pending
        || attempt.state().timestamps().submitted_at().is_none()
    {
        return Err(HostChargeApplicationError::SubmissionIdentityMismatch);
    }
    Ok(())
}

/// Owns and commits final host-charge admission before exposing a one-shot
/// submission capability.
pub async fn admit_host_charge_submission(
    pool: &PgPool,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
) -> Result<HostChargeAdmissionOutcome, HostChargeApplicationError> {
    let transaction = pool.begin().await?;
    admit_host_charge_submission_with_transaction(transaction, targets, reservation).await
}

/// Runs final host-charge admission on a caller-owned top-level transaction,
/// commits it, and only then exposes the one-shot submission capability.
pub async fn admit_host_charge_submission_with_transaction(
    mut transaction: Transaction<'_, Postgres>,
    targets: &dyn HostChargeTargetStore,
    reservation: &HostChargeReservation,
) -> Result<HostChargeAdmissionOutcome, HostChargeApplicationError> {
    if <Postgres as sqlx::Database>::TransactionManager::get_transaction_depth(&transaction) != 1 {
        return Err(HostChargeApplicationError::InvalidState(
            NESTED_HOST_CHARGE_ADMISSION_TEXT,
        ));
    }
    let outcome =
        admit_host_charge_submission_in_transaction(&mut transaction, targets, reservation).await?;
    transaction.commit().await?;
    Ok(match outcome {
        HostChargeSubmissionOutcome::Admitted(attempt) => HostChargeAdmissionOutcome::Admitted(
            Box::new(AdmittedHostCharge::new(reservation.clone(), attempt)),
        ),
        HostChargeSubmissionOutcome::AlreadyAdmitted(attempt) => {
            HostChargeAdmissionOutcome::AlreadyAdmitted(attempt)
        }
        HostChargeSubmissionOutcome::Rejected { attempt, reason } => {
            HostChargeAdmissionOutcome::Rejected { attempt, reason }
        }
    })
}

/// Consumes an admitted host-charge capability when the caller aborts before
/// contacting the gateway, atomically clearing `submitted_at` while keeping the
/// host target claimed when still `Pending` (so a same-key retry can resume it),
/// or retiring submission authority on a reference-free `ReviewRequired` row
/// moved by exact reconciliation so operator manual failure can safely release
/// it. Concurrent terminal outcomes remain canonical.
pub async fn restore_admitted_host_charge_before_submission(
    pool: &PgPool,
    admission: AdmittedHostCharge,
) -> Result<HostChargePaymentResult, HostChargeApplicationError> {
    ensure_admitted_host_charge_matches(admission.attempt(), admission.reservation())?;
    restore_admitted_host_charge_for_retry(pool, admission.reservation())
        .await
        .map(HostChargeResolutionApplication::into_payment)
}

pub(super) async fn restore_admitted_host_charge_for_retry(
    pool: &PgPool,
    reservation: &HostChargeReservation,
) -> Result<HostChargeResolutionApplication, HostChargeApplicationError> {
    // Keep this domain wrapper separate from subscriber restoration: host
    // charges have their own exact lock and result projection. Both wrappers
    // delegate the atomic submitted-at transition to the shared primitive.
    let identity = reservation.identity();
    let mut transaction = pool.begin().await?;
    set_application_timeouts(&mut transaction).await?;
    let attempt = lock_expected_host_charge(&mut transaction, reservation).await?;
    let mut restored = false;
    let mut retired_review_authority = false;
    if attempt.status() == PaymentAttemptStatus::Pending
        && attempt.state().timestamps().submitted_at().is_some()
    {
        restore_prepared_attempt_submission(&mut transaction, &attempt).await?;
        restored = true;
    } else if syrup_rail::host_charge_review_can_retire_submission(&attempt) {
        let updated = sqlx::query(
            r#"
            UPDATE billing_payment_attempts
            SET submitted_at = NULL,
                updated_at = clock_timestamp()
            WHERE id = $1
                AND status = 'review_required'
                AND submitted_at IS NOT NULL
                AND NOT EXISTS (
                    SELECT 1
                    FROM billing_processor_charges
                    WHERE attempt_id = $1
                )
            "#,
        )
        .bind(identity.attempt_id().as_uuid())
        .execute(&mut *transaction)
        .await?;
        retired_review_authority = updated.rows_affected() == 1;
    }
    let attempt = find_payment_attempt_by_id_on_connection(
        &mut transaction,
        identity.billing_scope_id(),
        identity.attempt_id(),
    )
    .await?
    .ok_or(HostChargeApplicationError::InvalidState(
        INVALID_HOST_CHARGE_STATE,
    ))?;
    transaction.commit().await?;
    if restored || retired_review_authority {
        tracing::warn!(
            target: "syrup_rail::gateway_control_plane",
            attempt_id = %identity.attempt_id().as_uuid(),
            attempt_kind = attempt.kind().as_str(),
            required_gateway_account_mode = identity.required_gateway_account_mode().as_str(),
            retired_review_authority,
            "restored admitted host charge after pre-submission control-plane failure"
        );
    }
    Ok(HostChargeResolutionApplication {
        payment: HostChargePaymentResult::new(attempt)?,
        applied: restored,
    })
}
