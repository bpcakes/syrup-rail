//! Compile-tested host wiring for subscriber-owned subscription billing.
//!
//! The host authenticates and authorizes the subscriber before constructing a
//! command. Its implementations of the five ports below retain ownership of
//! plan pricing, gateway credentials, abuse controls, subject authorization,
//! host-charge target state, and transactional outbox encoding. `main` performs
//! no database or provider I/O; this example is intended to be copied into a
//! host application.

#[path = "host_integration/outbox.rs"]
mod outbox;

pub use outbox::{
    HostBillingEventAppendOutcomeV1, HostBillingEventEnvelopeV1,
    HostBillingEventReplayDecodeErrorV1, HostBillingEventReplayV1, append_host_billing_event_v1,
};

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use syrup_rail::{
    ApprovalPark, BillingEvent, BillingEventSubject, CancelSubscription, CancelSubscriptionOutcome,
    ChangeSubscriptionPastDueAccess, ClearSubscriptionDiscount, EndUserMutationAdmission,
    EnrollSubscription, EntitlementGuard, GatewayAccountMode, GatewayResolver, PaymentAttemptId,
    PaymentAttemptStatus, RenewalDispatchPage, RenewalDispatchPageCursor,
    RetireExpiredSubscriptionPeriod, SubscriptionBillingPortalQuery,
    SubscriptionBillingPortalSnapshot, SubscriptionDiscountClaim, SubscriptionDiscountClaimOutcome,
    SubscriptionDiscountClearOutcome, SubscriptionEnrollmentExpectedTerms,
    SubscriptionEnrollmentPaymentResult, SubscriptionId, SubscriptionPastDueAccessChangeOutcome,
    SubscriptionPaymentContext, SubscriptionPaymentHistoryCursor, SubscriptionPaymentHistoryPage,
    SubscriptionPaymentHistoryPageLimit, SubscriptionPaymentOutcome,
    SubscriptionPeriodExpiryPolicy, SubscriptionPeriodRetirementOutcome,
    SubscriptionRecoveryReservation,
};
use syrup_rail_postgres::{
    AdmittedEntitlementWriteTransaction, BillingEventWriteError, BillingTransaction,
    BillingTransactionCoordinator, BillingTransactionError, BillingTransactionSubjectState,
    EntitlementGuardError, EntitlementWriteTransaction, HostChargeTargetStore, RenewalStoreError,
    SchemaConformanceError, SubscriptionBillingPortalQueryError, SubscriptionBillingService,
    SubscriptionBillingServiceError, SubscriptionBillingServiceErrorDisposition,
    SubscriptionEnrollmentApplicationError, SubscriptionOfferStore, SubscriptionPeriodExpiryError,
    SubscriptionRecoveryAdmissionOutcome, admit_subscription_recovery_submission_with_transaction,
    assert_runtime_schema_v7_compatible, change_subscription_past_due_access_in_transaction,
    due_renewals_page_for_mode, require_entitlement_for_update, subscription_billing_portal,
    subscription_payment_history_page,
};

/// Host-owned implementations required by [`SubscriptionBillingService`].
///
/// `offers` must lock the exact host plan row on the supplied connection. A
/// subscriber-aware implementation should override
/// `SubscriptionOfferStore::lock_enrollment_offer`, lock eligibility state on
/// that same connection, and exclude the supplied in-flight attempt ID from
/// attempt-history eligibility checks.
///
/// `gateways` resolves the exact canonical configuration to a provider adapter
/// without placing credentials in Syrup Rail's durable model. `admission`
/// applies host abuse controls after host authentication and authorization.
/// `host_charge_targets` owns the optional host-charge target state machine;
/// its callbacks use only Syrup Rail's supplied connection, preserve the
/// target-before-attempt lock order, make submission admission repeat-safe,
/// and persist every successful transition so exact replay is distinguishable
/// from a stale or inapplicable target.
/// `billing_boundary` locks the host billing subject before shared billing rows
/// and writes every [`BillingEvent`] to the host outbox before commit.
pub struct HostBillingPorts {
    offers: Arc<dyn SubscriptionOfferStore>,
    gateways: Arc<dyn GatewayResolver>,
    admission: Arc<dyn EndUserMutationAdmission>,
    host_charge_targets: Arc<dyn HostChargeTargetStore>,
    billing_boundary: Arc<dyn HostBillingBoundary>,
}

impl HostBillingPorts {
    pub fn new(
        offers: Arc<dyn SubscriptionOfferStore>,
        gateways: Arc<dyn GatewayResolver>,
        admission: Arc<dyn EndUserMutationAdmission>,
        host_charge_targets: Arc<dyn HostChargeTargetStore>,
        billing_boundary: Arc<dyn HostBillingBoundary>,
    ) -> Self {
        Self {
            offers,
            gateways,
            admission,
            host_charge_targets,
            billing_boundary,
        }
    }
}

/// Constructs the service without installing or running a database migrator.
///
/// Materialize Syrup Rail's versioned schema through the host's normal
/// migration deployment before serving traffic. Pass the deployment's trusted
/// mode and route only matching renewal dispatch pages to the returned service.
pub fn build_subscription_billing_service(
    pool: PgPool,
    ports: HostBillingPorts,
    required_gateway_account_mode: GatewayAccountMode,
) -> SubscriptionBillingService {
    // Every subscription payment application and the service's renewal and
    // recovery final admission refuse periods that have already ended.
    let transactions = Arc::new(
        HostTransactionCoordinator::new(pool.clone(), ports.billing_boundary)
            .with_subscription_period_expiry_policy(
                SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods,
            ),
    );
    SubscriptionBillingService::new(
        pool,
        ports.offers,
        ports.gateways,
        ports.admission,
        transactions,
    )
    .with_required_gateway_account_mode(required_gateway_account_mode)
    .with_host_charge_targets(ports.host_charge_targets)
}

/// Verifies the host-applied database migration before this process serves
/// billing traffic.
///
/// Run the host's immutable Syrup Rail install or forward-only upgrade
/// migration through its normal deployment workflow first. This assertion uses
/// one repeatable-read, read-only catalog snapshot; it never installs,
/// upgrades, preflights, audits, or otherwise changes the schema. It requires
/// PostgreSQL 18 and rejects host-specific columns on canonical relations.
/// Schema v7 is required; a schema-v6 host must first deploy the 0.6.0 bridge
/// and commit the online `schema/v7/upgrade_from_v6.sql`.
pub async fn assert_host_runtime_schema_compatibility(
    pool: &PgPool,
) -> Result<(), SchemaConformanceError> {
    assert_runtime_schema_v7_compatible(pool).await
}

/// Admits a host-authorized protected write and returns its only valid transaction.
///
/// The host starts [`EntitlementWriteTransaction::begin`] and may make
/// preparatory writes through its connection before this call. The pending
/// value cannot commit. It must perform and commit the protected mutation only
/// with the admitted transaction returned here. Completed denial and database
/// failure await rollback; cancellation queues rollback of the owned
/// transaction, so no unguarded continuation is possible. Finish any nested
/// savepoint opened through its connection before consuming the admitted value
/// with `commit` or `rollback`.
pub async fn admit_authorized_protected_write(
    transaction: EntitlementWriteTransaction,
    guard: &EntitlementGuard,
) -> Result<AdmittedEntitlementWriteTransaction, EntitlementGuardError> {
    require_entitlement_for_update(transaction, guard).await
}

/// The host-specific half of Syrup Rail's transaction boundary.
///
/// `lock_billing_subject` must find the durable event recipient, acquire its
/// host row lock, and classify it as live or retained before it returns.
/// `append_outbox_event` maps the typed event to the host's durable outbox;
/// [`HostBillingEventEnvelopeV1`] demonstrates an exhaustive, versioned,
/// redacted mapping, while [`append_host_billing_event_v1`] demonstrates the
/// atomic insert/read/compare replay algorithm for the example table. The
/// coordinator retains and supplies the exact subject admitted at transaction
/// start so the writer never has to rediscover it. Both methods receive the
/// same transaction connection; implementations must not acquire another one.
#[async_trait]
pub trait HostBillingBoundary: Send + Sync {
    async fn lock_billing_subject(
        &self,
        connection: &mut PgConnection,
        subject: BillingEventSubject,
    ) -> Result<BillingTransactionSubjectState, BillingTransactionError>;

    async fn append_outbox_event(
        &self,
        connection: &mut PgConnection,
        subject: BillingEventSubject,
        event: &BillingEvent,
    ) -> Result<(), BillingEventWriteError>;
}

/// Adapter from a host subject/outbox boundary to Syrup Rail's coordinator.
#[derive(Clone)]
pub struct HostTransactionCoordinator {
    pool: PgPool,
    boundary: Arc<dyn HostBillingBoundary>,
    expiry_policy: SubscriptionPeriodExpiryPolicy,
}

impl HostTransactionCoordinator {
    pub fn new(pool: PgPool, boundary: Arc<dyn HostBillingBoundary>) -> Self {
        Self {
            pool,
            boundary,
            expiry_policy: SubscriptionPeriodExpiryPolicy::Disabled,
        }
    }

    /// Selects the billing-period expiry policy for every application that
    /// runs through this coordinator, foreground or reconciled.
    pub fn with_subscription_period_expiry_policy(
        mut self,
        expiry_policy: SubscriptionPeriodExpiryPolicy,
    ) -> Self {
        self.expiry_policy = expiry_policy;
        self
    }
}

#[async_trait]
impl BillingTransactionCoordinator for HostTransactionCoordinator {
    async fn begin(
        &self,
        subject: BillingEventSubject,
        lock_timeout: Duration,
    ) -> Result<Box<dyn BillingTransaction>, BillingTransactionError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(BillingTransactionError::new)?;

        // This session-local setting does not acquire a row lock. The host
        // subject lock below remains the first row lock in the transaction.
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(format!("{}ms", lock_timeout.as_millis().max(1)))
            .execute(&mut *transaction)
            .await
            .map_err(BillingTransactionError::new)?;

        let subject_state = self
            .boundary
            .lock_billing_subject(&mut transaction, subject)
            .await?;

        Ok(Box::new(HostTransaction {
            transaction,
            subject,
            subject_state,
            boundary: Arc::clone(&self.boundary),
        }))
    }

    fn subscription_period_expiry_policy(&self) -> SubscriptionPeriodExpiryPolicy {
        self.expiry_policy
    }
}

struct HostTransaction {
    transaction: Transaction<'static, Postgres>,
    subject: BillingEventSubject,
    subject_state: BillingTransactionSubjectState,
    boundary: Arc<dyn HostBillingBoundary>,
}

#[async_trait]
impl BillingTransaction for HostTransaction {
    fn connection(&mut self) -> &mut PgConnection {
        &mut self.transaction
    }

    fn subject_state(&self) -> BillingTransactionSubjectState {
        self.subject_state
    }

    async fn append_event(&mut self, event: &BillingEvent) -> Result<(), BillingEventWriteError> {
        self.boundary
            .append_outbox_event(&mut self.transaction, self.subject, event)
            .await
    }

    async fn commit(self: Box<Self>) -> Result<(), BillingTransactionError> {
        let Self { transaction, .. } = *self;
        transaction
            .commit()
            .await
            .map_err(BillingTransactionError::new)
    }

    async fn rollback(self: Box<Self>) -> Result<(), BillingTransactionError> {
        let Self { transaction, .. } = *self;
        transaction
            .rollback()
            .await
            .map_err(BillingTransactionError::new)
    }
}

/// Product-facing interpretation of a durable enrollment result.
///
/// `PaymentApplied` acknowledges the original enrollment payment. Authorize
/// current access from the entitlement projection. Unknown, submitted-pending, or
/// non-parked `ReviewRequired` attempts stay `ConfirmationPending` until
/// reconciliation or operator review resolves them. Approvals parked for
/// external reversal can still activate if an enrollment conflict clears and
/// reconciliation applies the approval. Expired periods stay parked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnrollmentDecision {
    PaymentApplied {
        attempt_id: PaymentAttemptId,
        subscription_id: SubscriptionId,
    },
    ConfirmationPending {
        attempt_id: PaymentAttemptId,
    },
    ParkedApproval {
        attempt_id: PaymentAttemptId,
        reason: ApprovalPark,
    },
    NotActivated {
        attempt_id: PaymentAttemptId,
        status: PaymentAttemptStatus,
    },
}

/// Maps a canonical [`SubscriptionEnrollmentPaymentResult`] exhaustively onto
/// the host's product-facing [`EnrollmentDecision`].
pub fn classify_enrollment_result(
    result: &SubscriptionEnrollmentPaymentResult,
) -> syrup_rail::PaymentDecision<EnrollmentDecision> {
    let attempt_id = result.attempt().identity().attempt_id();
    result.decision().map(|outcome| match outcome {
        SubscriptionPaymentOutcome::Applied(subscription) => EnrollmentDecision::PaymentApplied {
            attempt_id,
            subscription_id: subscription.id(),
        },
        SubscriptionPaymentOutcome::ConfirmationPending => {
            EnrollmentDecision::ConfirmationPending { attempt_id }
        }
        SubscriptionPaymentOutcome::ParkedApproval(reason) => {
            EnrollmentDecision::ParkedApproval { attempt_id, reason }
        }
        SubscriptionPaymentOutcome::Prepared
        | SubscriptionPaymentOutcome::ReservationExpired
        | SubscriptionPaymentOutcome::StoppedBeforeSubmission { .. }
        | SubscriptionPaymentOutcome::Declined
        | SubscriptionPaymentOutcome::ExternallyReversed { .. }
        | SubscriptionPaymentOutcome::Failed { .. } => EnrollmentDecision::NotActivated {
            attempt_id,
            status: result.attempt().status(),
        },
    })
}

/// Conservative automatic-retry action for a failed authorized billing
/// command.
///
/// [`ResubmitSameIdempotentCommand`](Self::ResubmitSameIdempotentCommand)
/// means the host must retain the exact command and idempotency key. It does
/// not promise that a later attempt will succeed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthorizedBillingCommandRetry {
    DoNotRetry,
    ResubmitSameIdempotentCommand { retry_after: Option<Duration> },
}

/// Chooses a conservative retry action without inspecting service-error
/// variants or provider diagnostics.
///
/// A conflict is not retried as-is: the host normally reloads/rebuilds current
/// authority or reconciles the existing idempotency key. A temporary error can
/// be resubmitted only as the same idempotent command. Gateway/account
/// cooldowns have no fabricated delay, so their retry action can carry `None`.
pub fn retry_action_for_authorized_billing_command(
    error: &SubscriptionBillingServiceError,
) -> AuthorizedBillingCommandRetry {
    match error.disposition() {
        SubscriptionBillingServiceErrorDisposition::TemporarilyUnavailable => {
            AuthorizedBillingCommandRetry::ResubmitSameIdempotentCommand {
                retry_after: error.retry_after(),
            }
        }
        SubscriptionBillingServiceErrorDisposition::Conflict
        | SubscriptionBillingServiceErrorDisposition::Rejected
        | SubscriptionBillingServiceErrorDisposition::Misconfigured
        | SubscriptionBillingServiceErrorDisposition::Internal => {
            AuthorizedBillingCommandRetry::DoNotRetry
        }
        // Future service dispositions are deliberately non-retryable until
        // this host policy has an explicit decision for them.
        _ => AuthorizedBillingCommandRetry::DoNotRetry,
    }
}

/// Enrolls a subject that the host has already authenticated and authorized.
///
/// Construct `payment` directly from that authorized request. Its payment
/// token remains request-scoped; the service persists only the permitted
/// billing-contact snapshot and canonical attempt/economic facts.
pub async fn enroll_authorized_subscriber(
    service: &SubscriptionBillingService,
    payment: SubscriptionPaymentContext,
    expected_terms: SubscriptionEnrollmentExpectedTerms,
) -> Result<syrup_rail::PaymentDecision<EnrollmentDecision>, SubscriptionBillingServiceError> {
    let result = service
        .enroll(EnrollSubscription::new(payment, expected_terms))
        .await?;
    Ok(classify_enrollment_result(&result))
}

/// Cancels an exact subscription that the host has already authorized for its
/// scope, subscriber, and plan.
///
/// A changed cancellation writes its typed event through `HostBillingBoundary`
/// in the same host-prepared transaction as the canonical mutation. The
/// service never resolves a gateway for this operation.
pub async fn cancel_authorized_subscription(
    service: &SubscriptionBillingService,
    command: CancelSubscription,
) -> Result<CancelSubscriptionOutcome, SubscriptionBillingServiceError> {
    service.cancel(command).await
}

/// Claims an authorized subscriber's exact-plan discount code.
///
/// This uses the host offer lock supplied through `SubscriptionOfferStore` but
/// does not resolve a gateway or emit a billing event.
pub async fn claim_authorized_subscription_discount(
    service: &SubscriptionBillingService,
    command: SubscriptionDiscountClaim,
) -> Result<SubscriptionDiscountClaimOutcome, SubscriptionBillingServiceError> {
    service.claim_discount(command).await
}

/// Clears the authorized subscriber's saved exact-plan discount claim.
///
/// This performs no gateway resolution or provider I/O.
pub async fn clear_authorized_subscription_discount(
    service: &SubscriptionBillingService,
    command: ClearSubscriptionDiscount,
) -> Result<SubscriptionDiscountClearOutcome, SubscriptionBillingServiceError> {
    service.clear_discount(command).await
}

/// Reads the current billing portal for a subject the host has already
/// authenticated and authorized for this exact query identity.
///
/// The result is intentionally provider-neutral: it includes canonical
/// entitlement state and an optional masked-card display, but no provider
/// payment-method reference, transaction identifier, billing contact, or raw
/// provider diagnostic.
pub async fn read_authorized_subscription_billing_portal(
    pool: &PgPool,
    query: &SubscriptionBillingPortalQuery,
) -> Result<SubscriptionBillingPortalSnapshot, SubscriptionBillingPortalQueryError> {
    subscription_billing_portal(pool, query).await
}

/// Reads one bounded, exact-plan subscription payment-history page for an
/// already authorized portal identity.
pub async fn read_authorized_subscription_payment_history(
    pool: &PgPool,
    query: &SubscriptionBillingPortalQuery,
    cursor: Option<&SubscriptionPaymentHistoryCursor>,
    limit: SubscriptionPaymentHistoryPageLimit,
) -> Result<SubscriptionPaymentHistoryPage, SubscriptionBillingPortalQueryError> {
    subscription_payment_history_page(pool, query, cursor, limit).await
}

/// Admits a reserved recovery after the host's own same-transaction checks.
///
/// The host opens `transaction`, takes its user-row lock, rechecks its own
/// target, accepted terms, and cancellation fence, and then passes the owned
/// transaction here. Syrup Rail repeats final admission on that transaction
/// and commits it before returning one-shot authority; any error or failed
/// commit rolls the whole transaction back and yields none. Release every
/// other transaction before submitting the returned authority.
pub async fn admit_authorized_recovery_after_host_checks(
    transaction: Transaction<'static, Postgres>,
    reservation: &SubscriptionRecoveryReservation,
) -> Result<SubscriptionRecoveryAdmissionOutcome, SubscriptionEnrollmentApplicationError> {
    admit_subscription_recovery_submission_with_transaction(
        transaction,
        reservation,
        SubscriptionPeriodExpiryPolicy::RejectExpiredPeriods,
    )
    .await
}

/// Retires an obsolete due period once its payment outcomes are resolved.
///
/// The retirement appends its event through `HostBillingBoundary` and is safe
/// to replay; unresolved money returns `UnresolvedPayment` without a change.
pub async fn retire_expired_subscription_period(
    service: &SubscriptionBillingService,
    command: RetireExpiredSubscriptionPeriod,
) -> Result<SubscriptionPeriodRetirementOutcome, SubscriptionBillingServiceError> {
    service.retire_expired_period(command).await
}

/// Moves one existing subscription to a different past-due access policy on
/// the host's transaction, after the host's own row locks.
pub async fn change_existing_subscription_past_due_access(
    transaction: &mut Transaction<'static, Postgres>,
    command: &ChangeSubscriptionPastDueAccess,
) -> Result<SubscriptionPastDueAccessChangeOutcome, SubscriptionPeriodExpiryError> {
    change_subscription_past_due_access_in_transaction(transaction, command).await
}

/// Reads one stable page of automatic renewal dispatch candidates.
///
/// The host uses the same trusted deployment mode for the entire cursor chain,
/// then writes each selected dispatch to its own queue/outbox for a service
/// configured with that mode. The cursor records its mode and rejects accidental
/// cross-mode reuse. This page is deliberately not a
/// lease, claim, or cross-page snapshot: concurrent candidates behind the key
/// can wait for a fresh scan, and eventual renewal submission still revalidates
/// current canonical state. Persist/reconstruct a cursor only from trusted
/// host state returned by a prior page, never from end-user input.
pub async fn read_renewal_dispatch_page(
    pool: &PgPool,
    required_gateway_account_mode: GatewayAccountMode,
    cursor: Option<&RenewalDispatchPageCursor>,
) -> Result<RenewalDispatchPage, RenewalStoreError> {
    due_renewals_page_for_mode(pool, required_gateway_account_mode, cursor).await
}

fn main() {}

#[cfg(test)]
mod decision_tests {
    use chrono::{TimeZone, Utc};
    use syrup_rail::{
        BillingContactSnapshot, BillingPeriod, BillingScopeId, ChargeAmount, CurrencyCode,
        DunningExhaustion, DunningSchedule, GatewayAccountId, GatewayConfigurationId,
        GatewayDiagnostic, GatewayOrderId, GatewayPaymentDescriptor, GatewayPaymentOutcome,
        GatewayPaymentStatus, GatewayTransactionId, IdempotencyKey, Money, PastDueAccessPolicy,
        PaymentAttempt, PaymentAttemptFingerprint, PaymentAttemptIdentity, PaymentAttemptLifecycle,
        PaymentAttemptRequest, PaymentAttemptState, PaymentAttemptTarget, PaymentAttemptTimestamps,
        PaymentMethodId, PaymentResolutionCode, PlanKey, ProcessorEvidence,
        RecurringSubscriptionTerms, RenewalFailurePolicy, SubscriberId, Subscription,
        SubscriptionEnrollmentTermsVersion, SubscriptionInitialApplication, SubscriptionOffer,
        SubscriptionPeriodRule, SubscriptionPhase, SubscriptionStart, SubscriptionStatus,
    };
    use uuid::Uuid;

    use super::*;

    fn test_attempt(
        status: PaymentAttemptStatus,
        submitted_at: Option<chrono::DateTime<Utc>>,
        resolution_code: Option<PaymentResolutionCode>,
    ) -> PaymentAttempt {
        let t0 = Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 2).unwrap();
        let application = (status == PaymentAttemptStatus::Approved).then(|| {
            SubscriptionInitialApplication::new(
                Some(SubscriptionId::new(Uuid::from_u128(6))),
                PaymentMethodId::new(Uuid::from_u128(7)),
            )
        });
        let offer = SubscriptionOffer::new(
            PlanKey::new("pro").unwrap(),
            RecurringSubscriptionTerms::new(
                ChargeAmount::new(1_000, CurrencyCode::new("USD").unwrap()).unwrap(),
                SubscriptionPeriodRule::calendar_months(1).unwrap(),
            ),
            SubscriptionStart::RecurringImmediately,
            RenewalFailurePolicy::new(
                DunningSchedule::default(),
                DunningExhaustion::RemainPastDue,
                PastDueAccessPolicy::SuspendImmediately,
            ),
        )
        .unwrap();
        PaymentAttempt::new(
            PaymentAttemptIdentity::new(
                PaymentAttemptId::new(Uuid::from_u128(1)),
                BillingScopeId::new(Uuid::from_u128(2)),
                SubscriberId::new(Uuid::from_u128(3)),
                GatewayAccountId::new(Uuid::from_u128(4)),
                GatewayConfigurationId::new(Uuid::from_u128(5)),
                GatewayAccountMode::Live,
            ),
            PaymentAttemptRequest::new(
                PaymentAttemptTarget::SubscriptionInitial {
                    terms_version: SubscriptionEnrollmentTermsVersion::V2,
                    offer,
                    discount: None,
                    application,
                },
                IdempotencyKey::new("host-example-idempotency").unwrap(),
                PaymentAttemptFingerprint::new("host-example-fingerprint").unwrap(),
                Money::new(1_000, CurrencyCode::new("USD").unwrap()).unwrap(),
                GatewayOrderId::from_correlation("host-example-order").unwrap(),
                BillingContactSnapshot::new(None, None),
            ),
            PaymentAttemptState::new(
                status,
                resolution_code,
                ProcessorEvidence::default(),
                PaymentAttemptLifecycle::default(),
                PaymentAttemptTimestamps::new(
                    submitted_at,
                    status.is_terminal().then_some(t2),
                    (status == PaymentAttemptStatus::ReviewRequired).then_some(t2),
                    t0,
                    t2,
                ),
            ),
        )
        .unwrap()
    }

    #[test]
    fn classify_enrollment_result_routes_pending_parked_and_terminal_states() {
        let attempt_id = PaymentAttemptId::new(Uuid::from_u128(1));
        let subscription_id = SubscriptionId::new(Uuid::from_u128(6));
        let starts_at = Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 0).unwrap();
        let renews_at = Utc.with_ymd_and_hms(2026, 9, 1, 0, 0, 0).unwrap();
        let submitted_at = Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 1).unwrap();

        let subscription = Subscription::new(
            subscription_id,
            PlanKey::new("pro").unwrap(),
            SubscriptionStatus::Active,
            SubscriptionPhase::Recurring,
            GatewayAccountMode::Live,
            PaymentMethodId::new(Uuid::from_u128(7)),
            ChargeAmount::new(1_000, CurrencyCode::new("USD").unwrap()).unwrap(),
            SubscriptionPeriodRule::calendar_months(1).unwrap(),
            RenewalFailurePolicy::new(
                DunningSchedule::default(),
                DunningExhaustion::RemainPastDue,
                PastDueAccessPolicy::SuspendImmediately,
            ),
            BillingPeriod::new(starts_at, renews_at).unwrap(),
            renews_at,
            Some(renews_at),
        );
        let applied = SubscriptionEnrollmentPaymentResult::applied(
            test_attempt(PaymentAttemptStatus::Approved, Some(submitted_at), None),
            subscription,
        )
        .unwrap();
        assert_eq!(
            classify_enrollment_result(&applied).outcome,
            EnrollmentDecision::PaymentApplied {
                attempt_id,
                subscription_id,
            }
        );

        let fallback_evidence = GatewayPaymentOutcome::new(
            GatewayPaymentStatus::Approved,
            ProcessorEvidence::new(
                Some(GatewayTransactionId::new("txn-fallback").unwrap()),
                None,
                None,
                Some(GatewayDiagnostic::new("100")),
                None,
                None,
                GatewayPaymentDescriptor::default(),
            ),
        )
        .approved_evidence()
        .unwrap();
        let unattached = SubscriptionEnrollmentPaymentResult::confirmation_pending(
            test_attempt(PaymentAttemptStatus::Pending, Some(submitted_at), None),
            fallback_evidence,
        )
        .unwrap();
        assert_eq!(
            classify_enrollment_result(&unattached).outcome,
            EnrollmentDecision::ConfirmationPending { attempt_id }
        );

        for (status, sub_at) in [
            (PaymentAttemptStatus::Pending, Some(submitted_at)),
            (PaymentAttemptStatus::Unknown, Some(submitted_at)),
            (PaymentAttemptStatus::ReviewRequired, Some(submitted_at)),
            (PaymentAttemptStatus::ReviewRequired, None),
        ] {
            let open = SubscriptionEnrollmentPaymentResult::not_applied(test_attempt(
                status, sub_at, None,
            ))
            .unwrap();
            assert_eq!(
                classify_enrollment_result(&open).outcome,
                EnrollmentDecision::ConfirmationPending { attempt_id }
            );
        }

        for code in [
            PaymentResolutionCode::SubscriptionInitialCurrentSubscriptionConflict,
            PaymentResolutionCode::SubscriptionInitialCurrentGrantConflict,
            PaymentResolutionCode::SubscriptionApprovedPeriodExpired,
        ] {
            let parked = SubscriptionEnrollmentPaymentResult::not_applied(test_attempt(
                PaymentAttemptStatus::ReviewRequired,
                Some(submitted_at),
                Some(code),
            ))
            .unwrap();
            let reason = if code == PaymentResolutionCode::SubscriptionApprovedPeriodExpired {
                ApprovalPark::ExpiredPeriod
            } else {
                ApprovalPark::StateConflict(code)
            };
            assert_eq!(
                classify_enrollment_result(&parked).outcome,
                EnrollmentDecision::ParkedApproval { attempt_id, reason }
            );
        }

        for (status, sub_at, code) in [
            (PaymentAttemptStatus::Pending, None, None),
            (PaymentAttemptStatus::Declined, Some(submitted_at), None),
            (
                PaymentAttemptStatus::Failed,
                None,
                Some(PaymentResolutionCode::SubscriptionInitialPreparedAttemptExpired),
            ),
        ] {
            let not_activated = SubscriptionEnrollmentPaymentResult::not_applied(test_attempt(
                status, sub_at, code,
            ))
            .unwrap();
            assert_eq!(
                classify_enrollment_result(&not_activated).outcome,
                EnrollmentDecision::NotActivated { attempt_id, status }
            );
        }
    }
}
