use chrono::TimeZone;
use uuid::Uuid;

use super::*;
use crate::{
    ChargeAmount, CumulativeRefundCents, CurrencyCode, DunningExhaustion, DunningSchedule,
    GatewayPaymentDescriptor, GatewayPaymentMethodReference, PastDueAccessPolicy,
    RecurringSubscriptionTerms, RenewalFailurePolicy, SubscriptionPeriodRule, SubscriptionStart,
};

fn subscription(value: u128) -> SubscriptionId {
    SubscriptionId::new(Uuid::from_u128(value))
}

fn method(value: u128) -> PaymentMethodId {
    PaymentMethodId::new(Uuid::from_u128(value))
}

fn target(value: u128) -> HostChargeTargetId {
    HostChargeTargetId::new(Uuid::from_u128(value))
}

fn identity() -> PaymentAttemptIdentity {
    PaymentAttemptIdentity::new(
        PaymentAttemptId::new(Uuid::from_u128(10)),
        BillingScopeId::new(Uuid::from_u128(11)),
        SubscriberId::new(Uuid::from_u128(12)),
        GatewayAccountId::new(Uuid::from_u128(13)),
        GatewayConfigurationId::new(Uuid::from_u128(14)),
        GatewayAccountMode::Live,
    )
}

fn request(target: PaymentAttemptTarget, cents: i32) -> PaymentAttemptRequest {
    PaymentAttemptRequest::new(
        target,
        IdempotencyKey::new("idempotency-secret").unwrap(),
        PaymentAttemptFingerprint::new("fingerprint-secret").unwrap(),
        Money::new(cents, CurrencyCode::new("USD").unwrap()).unwrap(),
        GatewayOrderId::from_correlation("order-secret").unwrap(),
        BillingContactSnapshot::new(
            Some("Sensitive Name".to_owned()),
            Some("secret@example.test".to_owned()),
        ),
    )
}

fn instant(second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, second).unwrap()
}

fn state(
    status: PaymentAttemptStatus,
    resolved_at: Option<DateTime<Utc>>,
    review_required_at: Option<DateTime<Utc>>,
) -> PaymentAttemptState {
    PaymentAttemptState::new(
        status,
        None,
        ProcessorEvidence::default(),
        PaymentAttemptLifecycle::default(),
        PaymentAttemptTimestamps::new(
            None,
            resolved_at,
            review_required_at,
            instant(0),
            instant(1),
        ),
    )
}

fn initial_target(application: Option<SubscriptionInitialApplication>) -> PaymentAttemptTarget {
    PaymentAttemptTarget::SubscriptionInitial {
        terms_version: SubscriptionEnrollmentTermsVersion::V2,
        offer: SubscriptionOffer::new(
            PlanKey::new("basic").unwrap(),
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
        .unwrap(),
        discount: None,
        application,
    }
}

#[test]
fn fingerprints_are_nonempty_and_value_safe_to_format() {
    assert_eq!(
        PaymentAttemptFingerprint::new(" "),
        Err(PaymentAttemptFingerprintError::Empty),
    );
    let fingerprint = PaymentAttemptFingerprint::new("secret:economics").unwrap();
    assert_eq!(fingerprint.expose(), "secret:economics");
    assert!(!format!("{fingerprint:?}").contains("secret:economics"));
    assert_eq!(fingerprint.to_string(), "[redacted]");
}

#[test]
fn billing_contact_snapshot_preserves_structure_while_deriving_display_name() {
    let first = BillingContact::new(
        Some("Mary Ann".to_owned()),
        Some("Smith".to_owned()),
        Some("mary@example.test".to_owned()),
    )
    .unwrap();
    let second = BillingContact::new(
        Some("Mary".to_owned()),
        Some("Ann Smith".to_owned()),
        Some("mary@example.test".to_owned()),
    )
    .unwrap();

    let first = BillingContactSnapshot::from_billing_contact(&first);
    let second = BillingContactSnapshot::from_billing_contact(&second);

    assert_eq!(first.name(), Some("Mary Ann Smith"));
    assert_eq!(second.name(), Some("Mary Ann Smith"));
    assert_eq!(first.first_name(), Some("Mary Ann"));
    assert_eq!(first.last_name(), Some("Smith"));
    assert_eq!(second.first_name(), Some("Mary"));
    assert_eq!(second.last_name(), Some("Ann Smith"));
    assert_ne!(first, second);
    assert!(!format!("{first:?}").contains("Mary"));
}

#[test]
fn billing_contact_snapshot_carries_address_structurally_and_value_free() {
    let address = BillingAddress::new("1 Secret St".to_owned(), "us".to_owned())
        .unwrap()
        .with_postal_code(Some("02110".to_owned()))
        .unwrap();
    let historical = BillingContactSnapshot::new(None, None);
    assert!(historical.is_empty());
    assert_eq!(historical.address(), None);

    let address_only = BillingContactSnapshot::from_billing_contact(&BillingContact::from_address(
        address.clone(),
    ));
    assert!(!address_only.is_empty());
    assert_eq!(address_only.name(), None);
    assert_eq!(address_only.address(), Some(&address));
    assert_eq!(
        address_only,
        BillingContactSnapshot::from_parts(None, None, None).with_address(address.clone())
    );
    assert_ne!(address_only, historical);

    let named = BillingContact::new(Some("Ada".to_owned()), None, None).unwrap();
    let with_address =
        BillingContactSnapshot::from_billing_contact(&named.clone().with_address(address.clone()));
    let without_address = BillingContactSnapshot::from_billing_contact(&named);
    assert_eq!(with_address.first_name(), Some("Ada"));
    assert_eq!(
        with_address.address().map(BillingAddress::country),
        Some("US")
    );
    assert_ne!(with_address, without_address);

    let debug = format!("{with_address:?}");
    assert!(debug.contains("has_address: true"));
    for value in ["Secret", "02110", "Ada"] {
        assert!(!debug.contains(value), "{value} leaked into {debug}");
    }
}

#[test]
fn payment_state_snapshots_are_typed_and_redact_transaction_identity() {
    let transaction = GatewayTransactionId::new("txn-secret").unwrap();
    let update = PaymentMethodUpdateSnapshot::new(subscription(1), method(2), transaction.clone());
    let state = SubscriptionPaymentStateSnapshot::new(
        subscription(1),
        method(2),
        transaction,
        SubscriptionStatus::PastDue,
    )
    .unwrap();
    assert_eq!(state.status(), SubscriptionStatus::PastDue);
    assert!(!format!("{update:?}").contains("txn-secret"));
    assert!(!format!("{state:?}").contains("txn-secret"));
    assert_eq!(
        SubscriptionPaymentStateSnapshot::new(
            subscription(1),
            method(2),
            GatewayTransactionId::new("txn").unwrap(),
            SubscriptionStatus::Canceled,
        ),
        Err(PaymentAttemptSnapshotError::TerminalSubscription),
    );
    assert_eq!(
        SubscriptionPaymentStateSnapshot::new(
            subscription(1),
            method(2),
            GatewayTransactionId::new("txn").unwrap(),
            SubscriptionStatus::Unpaid,
        ),
        Err(PaymentAttemptSnapshotError::TerminalSubscription),
    );
}

#[test]
fn attempt_timestamps_choose_submission_as_the_economic_boundary() {
    let created = Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 0).unwrap();
    let submitted = Utc.with_ymd_and_hms(2026, 8, 1, 0, 1, 0).unwrap();
    assert_eq!(
        PaymentAttemptTimestamps::new(Some(submitted), None, None, created, submitted,)
            .submitted_or_created_at(),
        submitted,
    );
    assert_eq!(
        PaymentAttemptTimestamps::new(None, None, None, created, created).submitted_or_created_at(),
        created,
    );
}

#[test]
fn amount_shape_follows_attempt_kind() {
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(
                PaymentAttemptTarget::HostCharge {
                    target_id: target(20),
                },
                0,
            ),
            state(PaymentAttemptStatus::Pending, None, None),
        ),
        Err(PaymentAttemptError::ZeroAmountRequiresPaymentMethodUpdate),
    );

    let update = PaymentAttemptTarget::SubscriptionPaymentMethodUpdate {
        plan_key: PlanKey::new("basic").unwrap(),
        payment_method_id: method(22),
        expected_state: PaymentMethodUpdateSnapshot::new(
            subscription(21),
            method(22),
            GatewayTransactionId::new("txn-initial").unwrap(),
        ),
    };
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(update.clone(), 1),
            state(PaymentAttemptStatus::Pending, None, None),
        ),
        Err(PaymentAttemptError::PaymentMethodUpdateRequiresZeroAmount),
    );
    let accepted = PaymentAttempt::new(
        identity(),
        request(update, 0),
        state(PaymentAttemptStatus::Pending, None, None),
    )
    .unwrap();
    assert_eq!(
        accepted.kind(),
        PaymentAttemptKind::SubscriptionPaymentMethodUpdate
    );
}

#[test]
fn initial_application_identity_follows_resolution_state() {
    let application = SubscriptionInitialApplication::new(Some(subscription(30)), method(31));
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(initial_target(Some(application)), 1_000),
            state(PaymentAttemptStatus::Pending, None, None),
        ),
        Err(PaymentAttemptError::InitialApplicationBeforeResolution),
    );
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(initial_target(None), 1_000),
            state(PaymentAttemptStatus::Approved, Some(instant(2)), None),
        ),
        Err(PaymentAttemptError::ApprovedInitialMissingApplication),
    );
    let approved = PaymentAttempt::new(
        identity(),
        request(initial_target(Some(application)), 1_000),
        state(PaymentAttemptStatus::Approved, Some(instant(2)), None),
    )
    .unwrap();
    assert_eq!(
        approved.request().target().subscription_id(),
        Some(subscription(30))
    );
    assert_eq!(
        approved.request().target().payment_method_id(),
        Some(method(31))
    );
}

#[test]
fn terminal_and_review_states_require_their_durable_boundaries() {
    let host = || PaymentAttemptTarget::HostCharge {
        target_id: target(40),
    };
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(host(), 1_000),
            state(PaymentAttemptStatus::Failed, None, None),
        ),
        Err(PaymentAttemptError::TerminalAttemptMissingResolvedAt),
    );
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(host(), 1_000),
            state(PaymentAttemptStatus::ReviewRequired, None, None),
        ),
        Err(PaymentAttemptError::ReviewAttemptMissingReviewRequiredAt),
    );
    assert!(
        PaymentAttempt::new(
            identity(),
            request(host(), 1_000),
            state(PaymentAttemptStatus::ReviewRequired, None, Some(instant(2)),),
        )
        .is_ok()
    );
}

#[test]
fn lifecycle_refund_amount_must_match_the_attempt_amount() {
    let lifecycle = PaymentAttemptLifecycle::new(
        GatewayLifecycleState::Refunded {
            cumulative_refunded_cents: CumulativeRefundCents::new(999).unwrap(),
        },
        None,
        None,
        None,
    );
    let invalid_state = PaymentAttemptState::new(
        PaymentAttemptStatus::Pending,
        None,
        ProcessorEvidence::default(),
        lifecycle,
        PaymentAttemptTimestamps::new(None, None, None, instant(0), instant(1)),
    );
    assert_eq!(
        PaymentAttempt::new(
            identity(),
            request(
                PaymentAttemptTarget::HostCharge {
                    target_id: target(50),
                },
                1_000,
            ),
            invalid_state,
        ),
        Err(PaymentAttemptError::InvalidLifecycleAmount),
    );
}

#[test]
fn typed_targets_preserve_exact_relationships() {
    let period = BillingPeriod::new(instant(0), instant(2)).unwrap();
    let expected_state = SubscriptionPaymentStateSnapshot::new(
        subscription(60),
        method(61),
        GatewayTransactionId::new("txn-original").unwrap(),
        SubscriptionStatus::PastDue,
    )
    .unwrap();
    let renewal = PaymentAttemptTarget::SubscriptionRenewal {
        plan_key: PlanKey::new("premium").unwrap(),
        payment_method_id: method(62),
        period: period.clone(),
        expected_state: expected_state.clone(),
    };
    assert_eq!(renewal.kind(), PaymentAttemptKind::SubscriptionRenewal);
    assert_eq!(renewal.plan_key().unwrap().as_str(), "premium");
    assert_eq!(renewal.subscription_id(), Some(subscription(60)));
    assert_eq!(renewal.payment_method_id(), Some(method(62)));
    assert_eq!(
        renewal
            .subscription_payment_state_snapshot()
            .unwrap()
            .payment_method_id(),
        method(61)
    );
    assert_eq!(renewal.period(), Some(&period));
    assert_eq!(
        renewal.subscription_payment_state_snapshot(),
        Some(&expected_state)
    );
    assert_eq!(renewal.host_charge_target_id(), None);
}

#[test]
fn durable_attempt_debug_is_value_free() {
    let evidence = ProcessorEvidence::new(
        Some(GatewayTransactionId::new("transaction-secret").unwrap()),
        Some(GatewayPaymentMethodReference::new("method-secret").unwrap()),
        Some(GatewayDiagnostic::new("response-secret")),
        Some(GatewayDiagnostic::new("code-secret")),
        Some(GatewayDiagnostic::new("text-secret")),
        Some(GatewayDiagnostic::new("condition-secret")),
        GatewayPaymentDescriptor::default(),
    );
    let state = PaymentAttemptState::new(
        PaymentAttemptStatus::Pending,
        None,
        evidence,
        PaymentAttemptLifecycle::new(
            GatewayLifecycleState::Unknown,
            Some(GatewayDiagnostic::new("action-secret")),
            None,
            None,
        ),
        PaymentAttemptTimestamps::new(None, None, None, instant(0), instant(1)),
    );
    let attempt = PaymentAttempt::new(
        identity(),
        request(
            PaymentAttemptTarget::HostCharge {
                target_id: target(70),
            },
            1_000,
        ),
        state,
    )
    .unwrap();
    let debug = format!("{attempt:?}");
    for secret in [
        "idempotency-secret",
        "fingerprint-secret",
        "order-secret",
        "Sensitive Name",
        "secret@example.test",
        "transaction-secret",
        "method-secret",
        "response-secret",
        "code-secret",
        "text-secret",
        "condition-secret",
        "action-secret",
    ] {
        assert!(!debug.contains(secret), "debug leaked {secret}");
    }
    assert!(debug.contains("has_idempotency_key"));
    assert!(debug.contains("has_transaction_id"));
}

#[test]
fn attempt_phases_and_replay_dispositions_classify_all_states_deterministically() {
    let build = |status: PaymentAttemptStatus,
                 submitted_at: Option<DateTime<Utc>>,
                 resolution_code: Option<PaymentResolutionCode>| {
        let resolved_at = status.is_terminal().then(|| instant(3));
        let review_required_at =
            (status == PaymentAttemptStatus::ReviewRequired).then(|| instant(2));
        PaymentAttempt::new(
            identity(),
            request(
                PaymentAttemptTarget::HostCharge {
                    target_id: target(80),
                },
                1_000,
            ),
            PaymentAttemptState::new(
                status,
                resolution_code,
                ProcessorEvidence::default(),
                PaymentAttemptLifecycle::default(),
                PaymentAttemptTimestamps::new(
                    submitted_at,
                    resolved_at,
                    review_required_at,
                    instant(0),
                    instant(3),
                ),
            ),
        )
        .unwrap()
    };

    let prepared = build(PaymentAttemptStatus::Pending, None, None);
    assert_eq!(prepared.phase(), PaymentAttemptPhase::Prepared);
    assert!(!prepared.phase().is_confirmation_pending());
    assert!(!prepared.phase().is_terminal());
    assert_eq!(
        prepared.replay_disposition(),
        PaymentAttemptReplayDisposition::ResumePrepared
    );
    assert!(prepared.replay_disposition().may_reach_provider());
    assert!(prepared.is_locally_expirable());

    let submitted_pending = build(PaymentAttemptStatus::Pending, Some(instant(1)), None);
    assert_eq!(
        submitted_pending.phase(),
        PaymentAttemptPhase::SubmittedPending
    );
    assert!(submitted_pending.phase().is_confirmation_pending());
    assert_eq!(
        submitted_pending.replay_disposition(),
        PaymentAttemptReplayDisposition::ReturnCanonical
    );

    for (attempt, expirable) in [(&prepared, true), (&submitted_pending, false)] {
        let observed =
            attempt
                .clone()
                .with_charge_disposition(crate::AttemptChargeDisposition::Unresolved {
                    reversal_review: None,
                });
        assert_eq!(observed.phase(), PaymentAttemptPhase::OutcomeUnknown);
        assert_eq!(
            observed.replay_disposition(),
            if expirable {
                PaymentAttemptReplayDisposition::CheckLocalExpiry
            } else {
                PaymentAttemptReplayDisposition::ReturnCanonical
            }
        );
        assert_eq!(observed.is_locally_expirable(), expirable);
        let parked = attempt.clone().with_charge_disposition(
            crate::AttemptChargeDisposition::ReversalRequired(
                crate::ChargeReversalReview::Primary(crate::ApprovalPark::ExpiredPeriod),
            ),
        );
        assert!(!parked.is_locally_expirable());
    }

    let unknown = build(PaymentAttemptStatus::Unknown, Some(instant(1)), None);
    assert_eq!(unknown.phase(), PaymentAttemptPhase::OutcomeUnknown);
    assert!(unknown.phase().is_confirmation_pending());
    assert_eq!(
        unknown.replay_disposition(),
        PaymentAttemptReplayDisposition::ReturnCanonical
    );

    let stale =
        crate::ApprovalPark::StateConflict(PaymentResolutionCode::HostChargeApprovedStaleState);
    for status in [
        PaymentAttemptStatus::Pending,
        PaymentAttemptStatus::Unknown,
        PaymentAttemptStatus::ReviewRequired,
    ] {
        let open = build(status, Some(instant(1)), None);
        let parked =
            open.with_charge_disposition(crate::AttemptChargeDisposition::ReversalRequired(
                crate::ChargeReversalReview::Primary(stale),
            ));
        assert_eq!(parked.phase(), PaymentAttemptPhase::ParkedApproval(stale));
        assert_eq!(
            parked.replay_disposition(),
            PaymentAttemptReplayDisposition::ReturnCanonical
        );
    }
    let separately_reversed =
        unknown
            .clone()
            .with_charge_disposition(crate::AttemptChargeDisposition::ReversalRequired(
                crate::ChargeReversalReview::Additional,
            ));
    assert_eq!(
        separately_reversed.phase(),
        PaymentAttemptPhase::OutcomeUnknown
    );

    let unsubmitted_review = build(PaymentAttemptStatus::ReviewRequired, None, None);
    assert_eq!(
        unsubmitted_review.phase(),
        PaymentAttemptPhase::UnsubmittedReview
    );
    assert!(unsubmitted_review.phase().is_confirmation_pending());
    assert_eq!(
        unsubmitted_review.replay_disposition(),
        PaymentAttemptReplayDisposition::CheckLocalExpiry
    );
    assert!(!unsubmitted_review.replay_disposition().may_reach_provider());
    assert!(unsubmitted_review.is_locally_expirable());

    let submitted_review = build(PaymentAttemptStatus::ReviewRequired, Some(instant(1)), None);
    assert_eq!(
        submitted_review.phase(),
        PaymentAttemptPhase::SubmittedReviewRequired
    );
    assert!(submitted_review.phase().is_confirmation_pending());
    assert_eq!(
        submitted_review.replay_disposition(),
        PaymentAttemptReplayDisposition::ReturnCanonical
    );

    let additional = submitted_review.clone().with_charge_disposition(
        crate::AttemptChargeDisposition::ReversalRequired(crate::ChargeReversalReview::Additional),
    );
    assert!(additional.same_attempt_row(&submitted_review));
    assert_eq!(
        additional.phase(),
        PaymentAttemptPhase::SubmittedReviewRequired
    );
    let primary = submitted_review.clone().with_charge_disposition(
        crate::AttemptChargeDisposition::ReversalRequired(crate::ChargeReversalReview::Primary(
            crate::ApprovalPark::ChargeReversalRequired,
        )),
    );
    assert!(primary.same_attempt_row(&additional));
    assert_eq!(
        primary.phase(),
        PaymentAttemptPhase::ParkedApproval(crate::ApprovalPark::ChargeReversalRequired)
    );

    let parked = build(
        PaymentAttemptStatus::ReviewRequired,
        Some(instant(1)),
        Some(PaymentResolutionCode::HostChargeApprovedStaleState),
    );
    assert_eq!(
        parked.phase(),
        PaymentAttemptPhase::ParkedApproval(crate::ApprovalPark::StateConflict(
            PaymentResolutionCode::HostChargeApprovedStaleState
        ))
    );
    assert!(!parked.phase().is_confirmation_pending());
    assert!(!parked.phase().is_terminal());

    let approved = build(PaymentAttemptStatus::Approved, Some(instant(1)), None);
    assert_eq!(approved.phase(), PaymentAttemptPhase::Approved);
    assert!(approved.phase().is_terminal());

    let declined = build(PaymentAttemptStatus::Declined, Some(instant(1)), None);
    assert_eq!(declined.phase(), PaymentAttemptPhase::Declined);
    assert!(declined.phase().is_terminal());

    let stopped = build(
        PaymentAttemptStatus::Failed,
        None,
        Some(PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission),
    );
    assert_eq!(
        stopped.phase(),
        PaymentAttemptPhase::StoppedBeforeSubmission {
            code: PaymentResolutionCode::GatewayProviderRateLimitedBeforeSubmission
        }
    );
    assert!(stopped.phase().is_terminal());

    let reversed = build(
        PaymentAttemptStatus::Failed,
        Some(instant(1)),
        Some(PaymentResolutionCode::ProcessorChargeExternallyRefunded),
    );
    assert_eq!(
        reversed.phase(),
        PaymentAttemptPhase::ExternallyReversed {
            code: PaymentResolutionCode::ProcessorChargeExternallyRefunded
        }
    );
    assert!(reversed.phase().is_terminal());

    let uncoded_stop = build(PaymentAttemptStatus::Failed, None, None);
    assert_eq!(
        uncoded_stop.phase(),
        PaymentAttemptPhase::Failed {
            submission_recorded: false
        }
    );

    let failed = build(PaymentAttemptStatus::Failed, Some(instant(1)), None);
    assert_eq!(
        failed.phase(),
        PaymentAttemptPhase::Failed {
            submission_recorded: true
        }
    );
    assert!(failed.phase().is_terminal());
}
