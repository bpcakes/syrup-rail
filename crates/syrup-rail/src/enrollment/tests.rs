use chrono::{DateTime, TimeZone, Utc};
use uuid::Uuid;

use super::*;
use crate::{
    ApprovedProcessorEvidence, BillingPeriod, CurrencyCode, DunningExhaustion, DunningSchedule,
    GatewayAccountId, GatewayDiagnostic, GatewayPaymentDescriptor, GatewayPaymentDiagnostic,
    GatewayPaymentOutcome, GatewayPaymentStatus, GatewayTransactionId, HostChargePaymentResult,
    HostChargePaymentResultBuildError, HostChargeTargetId, LimitedDiscountMonths, Money,
    PaidTrialTerms, PastDueAccessPolicy, PaymentAttemptFingerprint, PaymentAttemptLifecycle,
    PaymentAttemptRequest, PaymentAttemptState, PaymentAttemptStatus, PaymentAttemptTimestamps,
    PaymentMethodId, PercentOffBasisPoints, ProcessorEvidence, RecurringSubscriptionTerms,
    RenewalFailurePolicy, Subscription, SubscriptionDiscountCode, SubscriptionDiscountDuration,
    SubscriptionDiscountKind, SubscriptionId, SubscriptionPaymentStateSnapshot,
    SubscriptionPeriodRule, SubscriptionPhase, SubscriptionStart, SubscriptionStatus,
};

fn result_test_instant(second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, second).unwrap()
}

fn result_test_attempt(status: PaymentAttemptStatus) -> PaymentAttempt {
    let period = BillingPeriod::new(result_test_instant(0), result_test_instant(10)).unwrap();
    let payment_method_id = PaymentMethodId::new(Uuid::from_u128(7));
    let expected_state = SubscriptionPaymentStateSnapshot::new(
        SubscriptionId::new(Uuid::from_u128(6)),
        payment_method_id,
        GatewayTransactionId::new("original-transaction").unwrap(),
        SubscriptionStatus::Active,
    )
    .unwrap();
    result_test_attempt_with_target(
        status,
        PaymentAttemptTarget::SubscriptionRenewal {
            plan_key: plan("result-plan"),
            payment_method_id,
            period,
            expected_state,
        },
    )
}

fn result_test_attempt_with_target(
    status: PaymentAttemptStatus,
    target: PaymentAttemptTarget,
) -> PaymentAttempt {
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
            target,
            IdempotencyKey::new("result-idempotency").unwrap(),
            PaymentAttemptFingerprint::new("result-fingerprint").unwrap(),
            Money::new(1_000, CurrencyCode::new("USD").unwrap()).unwrap(),
            GatewayOrderId::from_correlation("result-order").unwrap(),
            BillingContactSnapshot::new(None, None),
        ),
        PaymentAttemptState::new(
            status,
            None,
            if status == PaymentAttemptStatus::Approved {
                approved_result_evidence("result-approved")
            } else {
                ProcessorEvidence::default()
            },
            PaymentAttemptLifecycle::default(),
            PaymentAttemptTimestamps::new(
                None,
                (status == PaymentAttemptStatus::Approved).then(|| result_test_instant(2)),
                None,
                result_test_instant(0),
                result_test_instant(2),
            ),
        ),
    )
    .unwrap()
}

fn result_test_subscription() -> Subscription {
    result_test_subscription_with(SubscriptionId::new(Uuid::from_u128(6)), "result-plan")
}

fn result_test_subscription_with(subscription_id: SubscriptionId, plan_key: &str) -> Subscription {
    let starts_at = result_test_instant(0);
    let renews_at = result_test_instant(10);
    Subscription::new(
        subscription_id,
        plan(plan_key),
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
    )
}

fn approved_result_evidence(transaction_id: &str) -> ProcessorEvidence {
    ProcessorEvidence::new(
        Some(GatewayTransactionId::new(transaction_id).unwrap()),
        None,
        None,
        Some(GatewayDiagnostic::new("100")),
        None,
        None,
        GatewayPaymentDescriptor::default(),
    )
}

fn approved_result_confirmation(transaction_id: &str) -> ApprovedProcessorEvidence {
    GatewayPaymentOutcome::new(
        GatewayPaymentStatus::Approved,
        approved_result_evidence(transaction_id),
    )
    .approved_evidence()
    .unwrap()
}

#[test]
#[allow(deprecated)]
fn payment_result_constructors_reject_crossed_state_invariants() {
    let approved = result_test_attempt(PaymentAttemptStatus::Approved);
    let pending = result_test_attempt(PaymentAttemptStatus::Pending);
    let subscription = result_test_subscription();
    let confirmation_evidence = approved_result_confirmation("pending-confirmation");
    let host_attempt = result_test_attempt_with_target(
        PaymentAttemptStatus::Pending,
        PaymentAttemptTarget::HostCharge {
            target_id: HostChargeTargetId::new(Uuid::from_u128(8)),
        },
    );
    let approved_host_attempt = result_test_attempt_with_target(
        PaymentAttemptStatus::Approved,
        PaymentAttemptTarget::HostCharge {
            target_id: HostChargeTargetId::new(Uuid::from_u128(8)),
        },
    );

    let durable_host_result = HostChargePaymentResult::new(host_attempt.clone()).unwrap();
    let host_result = durable_host_result
        .clone()
        .with_observation_diagnostics(vec![
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
            GatewayPaymentDiagnostic::IndeterminatePaymentOutcome,
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
        ]);
    assert_eq!(host_result, durable_host_result);
    assert_eq!(
        host_result.observation_diagnostics(),
        &[
            GatewayPaymentDiagnostic::IndeterminatePaymentOutcome,
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
        ]
    );
    let legacy_host_result = durable_host_result
        .with_gateway_diagnostics(vec![GatewayPaymentDiagnostic::ProcessorReportedDuplicate]);
    assert_eq!(
        legacy_host_result.gateway_diagnostics(),
        &[GatewayPaymentDiagnostic::ProcessorReportedDuplicate]
    );
    assert_eq!(
        HostChargePaymentResult::new(pending.clone()).unwrap_err(),
        HostChargePaymentResultBuildError::AttemptNotHostCharge,
    );
    assert!(
        HostChargePaymentResult::confirmation_pending(
            host_attempt.clone(),
            confirmation_evidence.clone(),
        )
        .is_ok()
    );
    assert_eq!(
        HostChargePaymentResult::confirmation_pending(
            approved_host_attempt,
            confirmation_evidence.clone(),
        )
        .unwrap_err(),
        HostChargePaymentResultBuildError::ConfirmationPendingAttemptApproved,
    );

    assert_eq!(
        SubscriptionEnrollmentPaymentResult::applied(host_attempt.clone(), subscription.clone())
            .unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::AttemptNotSubscription,
    );
    assert_eq!(
        SubscriptionEnrollmentPaymentResult::not_applied(host_attempt.clone()).unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::AttemptNotSubscription,
    );
    assert_eq!(
        SubscriptionEnrollmentPaymentResult::confirmation_pending(
            host_attempt,
            confirmation_evidence.clone(),
        )
        .unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::AttemptNotSubscription,
    );

    assert_eq!(
        SubscriptionEnrollmentPaymentResult::applied(pending.clone(), subscription.clone())
            .unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::AppliedAttemptNotApproved,
    );
    assert_eq!(
        SubscriptionEnrollmentPaymentResult::not_applied(approved.clone()).unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::NotAppliedAttemptApproved,
    );
    assert_eq!(
        SubscriptionEnrollmentPaymentResult::confirmation_pending(
            approved.clone(),
            confirmation_evidence.clone(),
        )
        .unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::ConfirmationPendingAttemptApproved,
    );
    assert!(
        GatewayPaymentOutcome::new(
            GatewayPaymentStatus::Declined,
            approved_result_evidence("declined-confirmation"),
        )
        .approved_evidence()
        .is_none()
    );
    assert_eq!(
        SubscriptionEnrollmentPaymentResult::applied(
            approved.clone(),
            result_test_subscription_with(SubscriptionId::new(Uuid::from_u128(9)), "result-plan",),
        )
        .unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::AppliedSubscriptionIdMismatch,
    );
    assert_eq!(
        SubscriptionEnrollmentPaymentResult::applied(
            approved.clone(),
            result_test_subscription_with(SubscriptionId::new(Uuid::from_u128(6)), "other-plan",),
        )
        .unwrap_err(),
        SubscriptionEnrollmentPaymentResultBuildError::AppliedSubscriptionPlanMismatch,
    );

    let applied =
        SubscriptionEnrollmentPaymentResult::applied(approved, subscription.clone()).unwrap();
    assert_eq!(applied.status(), PaymentAttemptStatus::Approved);
    assert_eq!(applied.subscription(), Some(&subscription));
    assert!(!applied.is_confirmation_pending());
    let (_, applied_subscription, applied_confirmation, applied_diagnostics) =
        applied.into_parts_with_observation_diagnostics();
    assert_eq!(applied_subscription, Some(subscription));
    assert_eq!(applied_confirmation, None);
    assert!(applied_diagnostics.is_empty());

    let durable_not_applied =
        SubscriptionEnrollmentPaymentResult::not_applied(pending.clone()).unwrap();
    let not_applied = durable_not_applied
        .clone()
        .with_observation_diagnostics(vec![
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
            GatewayPaymentDiagnostic::IndeterminatePaymentOutcome,
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
        ]);
    assert_eq!(not_applied, durable_not_applied);
    assert_eq!(not_applied.status(), PaymentAttemptStatus::Pending);
    assert_eq!(not_applied.subscription(), None);
    assert!(!not_applied.is_confirmation_pending());
    assert_eq!(
        not_applied.observation_diagnostics(),
        &[
            GatewayPaymentDiagnostic::IndeterminatePaymentOutcome,
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
        ]
    );
    let (_, _, _, diagnostics) = not_applied.into_parts_with_observation_diagnostics();
    assert_eq!(
        diagnostics,
        vec![
            GatewayPaymentDiagnostic::IndeterminatePaymentOutcome,
            GatewayPaymentDiagnostic::ProcessorReportedDuplicate,
        ]
    );
    let legacy_not_applied = durable_not_applied
        .with_gateway_diagnostics(vec![GatewayPaymentDiagnostic::IndeterminatePaymentOutcome]);
    assert_eq!(
        legacy_not_applied.gateway_diagnostics(),
        &[GatewayPaymentDiagnostic::IndeterminatePaymentOutcome]
    );
    let (_, _, _, legacy_diagnostics) = legacy_not_applied.into_parts_with_gateway_diagnostics();
    assert_eq!(
        legacy_diagnostics,
        vec![GatewayPaymentDiagnostic::IndeterminatePaymentOutcome]
    );

    let confirmation_pending = SubscriptionEnrollmentPaymentResult::confirmation_pending(
        pending,
        confirmation_evidence.clone(),
    )
    .unwrap();
    assert_eq!(confirmation_pending.status(), PaymentAttemptStatus::Unknown);
    assert_eq!(confirmation_pending.subscription(), None);
    assert_eq!(
        confirmation_pending.processor_evidence(),
        confirmation_evidence.evidence()
    );
    assert!(confirmation_pending.is_confirmation_pending());
    assert!(confirmation_pending.has_unattached_approved_evidence());
    assert_eq!(
        confirmation_pending.decision(),
        SubscriptionPaymentDecision::ConfirmationPending
    );
}

#[test]
fn payment_decisions_distinguish_confirmation_pending_parked_and_terminal_outcomes() {
    let build_attempt =
        |target: PaymentAttemptTarget,
         status: PaymentAttemptStatus,
         submitted_at: Option<DateTime<Utc>>,
         resolution_code: Option<crate::PaymentResolutionCode>| {
            let cents =
                if target.kind() == crate::PaymentAttemptKind::SubscriptionPaymentMethodUpdate {
                    0
                } else {
                    1_000
                };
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
                    target,
                    IdempotencyKey::new("decision-idempotency").unwrap(),
                    PaymentAttemptFingerprint::new("decision-fingerprint").unwrap(),
                    Money::new(cents, CurrencyCode::new("USD").unwrap()).unwrap(),
                    GatewayOrderId::from_correlation("decision-order").unwrap(),
                    BillingContactSnapshot::new(None, None),
                ),
                PaymentAttemptState::new(
                    status,
                    resolution_code,
                    if status == PaymentAttemptStatus::Approved {
                        approved_result_evidence("decision-approved")
                    } else {
                        ProcessorEvidence::default()
                    },
                    PaymentAttemptLifecycle::default(),
                    PaymentAttemptTimestamps::new(
                        submitted_at,
                        status.is_terminal().then(|| result_test_instant(3)),
                        (status == PaymentAttemptStatus::ReviewRequired)
                            .then(|| result_test_instant(2)),
                        result_test_instant(0),
                        result_test_instant(3),
                    ),
                ),
            )
            .unwrap()
        };

    let renewal_target = || {
        let period = BillingPeriod::new(result_test_instant(0), result_test_instant(10)).unwrap();
        let payment_method_id = PaymentMethodId::new(Uuid::from_u128(7));
        PaymentAttemptTarget::SubscriptionRenewal {
            plan_key: plan("result-plan"),
            payment_method_id,
            period,
            expected_state: SubscriptionPaymentStateSnapshot::new(
                SubscriptionId::new(Uuid::from_u128(6)),
                payment_method_id,
                GatewayTransactionId::new("original-transaction").unwrap(),
                SubscriptionStatus::Active,
            )
            .unwrap(),
        }
    };
    let host_target = || PaymentAttemptTarget::HostCharge {
        target_id: HostChargeTargetId::new(Uuid::from_u128(8)),
    };

    for (status, submitted_at) in [
        (PaymentAttemptStatus::Pending, Some(result_test_instant(1))),
        (PaymentAttemptStatus::Unknown, Some(result_test_instant(1))),
        (PaymentAttemptStatus::ReviewRequired, None),
        (
            PaymentAttemptStatus::ReviewRequired,
            Some(result_test_instant(1)),
        ),
    ] {
        let sub_result = SubscriptionEnrollmentPaymentResult::not_applied(build_attempt(
            renewal_target(),
            status,
            submitted_at,
            None,
        ))
        .unwrap();
        assert_eq!(
            sub_result.decision(),
            SubscriptionPaymentDecision::ConfirmationPending
        );
        assert!(sub_result.is_confirmation_pending());
        assert!(!sub_result.has_unattached_approved_evidence());

        let host_result =
            HostChargePaymentResult::new(build_attempt(host_target(), status, submitted_at, None))
                .unwrap();
        assert_eq!(
            host_result.decision(),
            crate::HostChargePaymentDecision::ConfirmationPending
        );
        assert!(host_result.is_confirmation_pending());
        assert!(!host_result.has_unattached_approved_evidence());
    }

    for code in [
        crate::PaymentResolutionCode::SubscriptionApprovedPaymentMethodUpdateSubscriptionIneligible,
        crate::PaymentResolutionCode::SubscriptionApprovedPaymentMethodUpdateStaleState,
        crate::PaymentResolutionCode::SubscriptionApprovedPaymentMethodUpdateInactiveReplacementMethod,
    ] {
        let method = PaymentMethodId::new(Uuid::from_u128(7));
        let target = PaymentAttemptTarget::SubscriptionPaymentMethodUpdate {
            plan_key: plan("result-plan"),
            payment_method_id: method,
            expected_state: crate::PaymentMethodUpdateSnapshot::new(
                SubscriptionId::new(Uuid::from_u128(6)), method,
                GatewayTransactionId::new("original-transaction").unwrap(),
            ),
        };
        let result = SubscriptionEnrollmentPaymentResult::not_applied(build_attempt(
            target, PaymentAttemptStatus::ReviewRequired, Some(result_test_instant(1)), Some(code),
        )).unwrap();
        assert_eq!(result.decision(), SubscriptionPaymentDecision::ConfirmationPending);
        assert!(result.is_confirmation_pending());
    }

    let parked_sub = SubscriptionEnrollmentPaymentResult::not_applied(build_attempt(
        renewal_target(),
        PaymentAttemptStatus::ReviewRequired,
        Some(result_test_instant(1)),
        Some(crate::PaymentResolutionCode::SubscriptionApprovedPeriodExpired),
    ))
    .unwrap();
    assert_eq!(
        parked_sub.decision(),
        SubscriptionPaymentDecision::ParkedApproval(crate::ApprovalPark::ExpiredPeriod)
    );
    assert!(!parked_sub.is_confirmation_pending());

    let parked_host = HostChargePaymentResult::new(build_attempt(
        host_target(),
        PaymentAttemptStatus::ReviewRequired,
        Some(result_test_instant(1)),
        Some(crate::PaymentResolutionCode::HostChargeApprovedStaleState),
    ))
    .unwrap();
    assert_eq!(
        parked_host.decision(),
        crate::HostChargePaymentDecision::ParkedApproval(crate::ApprovalPark::StateConflict(
            crate::PaymentResolutionCode::HostChargeApprovedStaleState
        ))
    );
    assert!(!parked_host.is_confirmation_pending());

    let paid_host = HostChargePaymentResult::new(build_attempt(
        host_target(),
        PaymentAttemptStatus::Approved,
        Some(result_test_instant(1)),
        None,
    ))
    .unwrap();
    assert_eq!(paid_host.decision(), crate::HostChargePaymentDecision::Paid);
    assert!(!paid_host.is_confirmation_pending());
}

fn plan(value: &str) -> PlanKey {
    PlanKey::new(value).unwrap()
}

fn offer(plan_key: PlanKey, cents: i32) -> SubscriptionOffer {
    offer_with(
        plan_key,
        cents,
        SubscriptionPeriodRule::calendar_months(1).unwrap(),
        SubscriptionStart::RecurringImmediately,
    )
}

fn offer_with(
    plan_key: PlanKey,
    cents: i32,
    recurring_period: SubscriptionPeriodRule,
    start: SubscriptionStart,
) -> SubscriptionOffer {
    SubscriptionOffer::new(
        plan_key,
        RecurringSubscriptionTerms::new(
            ChargeAmount::new(cents, CurrencyCode::new("USD").unwrap()).unwrap(),
            recurring_period,
        ),
        start,
        RenewalFailurePolicy::new(
            DunningSchedule::from_seconds([86_400]).unwrap(),
            DunningExhaustion::RemainPastDue,
            PastDueAccessPolicy::SuspendImmediately,
        ),
    )
    .unwrap()
}

fn discount(base_cents: i32, discounted_cents: i32) -> SubscriptionDiscountSnapshot {
    discount_with_duration(
        base_cents,
        discounted_cents,
        SubscriptionDiscountDuration::LimitedMonths(LimitedDiscountMonths::new(3).unwrap()),
    )
}

fn discount_with_duration(
    base_cents: i32,
    discounted_cents: i32,
    duration: SubscriptionDiscountDuration,
) -> SubscriptionDiscountSnapshot {
    let currency = CurrencyCode::new("USD").unwrap();
    SubscriptionDiscountSnapshot::new(
        SubscriptionDiscountCode::new("SAVE20").unwrap(),
        Some("Launch offer".to_owned()),
        SubscriptionDiscountKind::PercentOffBasisPoints(PercentOffBasisPoints::new(2000).unwrap()),
        duration,
        ChargeAmount::new(base_cents, currency).unwrap(),
        ChargeAmount::new(discounted_cents, currency).unwrap(),
    )
    .unwrap()
}

#[test]
fn full_price_requires_the_exact_plan_offer_and_no_saved_claim() {
    let expected = SubscriptionEnrollmentExpectedTerms::full_price(offer(plan("basic"), 1000));
    assert!(expected.matches_locked_terms(&offer(plan("basic"), 1000), None));
    assert!(!expected.matches_locked_terms(&offer(plan("premium"), 1000), None));
    assert!(!expected.matches_locked_terms(&offer(plan("basic"), 1200), None));
    let saved = discount(1000, 800);
    assert!(!expected.matches_locked_terms(&offer(plan("basic"), 1000), Some(&saved)));
}

#[test]
fn saved_discount_keeps_its_snapshot_while_the_plan_must_still_exist() {
    let saved = discount(1000, 800);
    let expected =
        SubscriptionEnrollmentExpectedTerms::discounted(offer(plan("basic"), 1000), saved.clone())
            .unwrap();
    assert!(expected.matches_locked_terms(&offer(plan("basic"), 1400), Some(&saved)));
    let labeled = SubscriptionDiscountSnapshot::new(
        saved.code().clone(),
        Some("Internal campaign label".to_owned()),
        saved.kind(),
        saved.duration(),
        saved.base_charge(),
        saved.discounted_charge(),
    )
    .unwrap();
    assert!(expected.matches_locked_terms(&offer(plan("basic"), 1400), Some(&labeled)));
    assert!(!expected.matches_locked_terms(&offer(plan("premium"), 1400), Some(&saved)));
    assert!(
        !expected.matches_locked_terms(&offer(plan("basic"), 1400), Some(&discount(1000, 750)),)
    );
    assert!(!expected.matches_locked_terms(&offer(plan("basic"), 1400), None));
}

#[test]
fn initial_charge_uses_trial_but_discount_applies_to_recurring() {
    let usd = CurrencyCode::new("USD").unwrap();
    let trial = PaidTrialTerms::new(
        ChargeAmount::new(100, usd).unwrap(),
        SubscriptionPeriodRule::fixed_days(7).unwrap(),
    );
    let accepted_offer = offer_with(
        plan("basic"),
        1_000,
        SubscriptionPeriodRule::calendar_months(1).unwrap(),
        SubscriptionStart::PaidTrial(trial),
    );
    let expected =
        SubscriptionEnrollmentExpectedTerms::discounted(accepted_offer, discount(1_000, 800))
            .unwrap();
    assert_eq!(expected.initial_charge().cents(), 100);
    assert_eq!(
        expected
            .activation_projection()
            .recurring_charge_after_initial()
            .cents(),
        800
    );
    assert_eq!(
        SubscriptionEnrollmentExpectedTerms::full_price(offer(plan("basic"), 1_000))
            .initial_charge()
            .cents(),
        1_000
    );
}

#[test]
fn activation_projection_consumes_the_immediate_recurring_discount_period() {
    let offer = offer(plan("basic"), 1_000);
    let one_month = discount_with_duration(
        1_000,
        800,
        SubscriptionDiscountDuration::LimitedMonths(LimitedDiscountMonths::new(1).unwrap()),
    );
    let projection = SubscriptionEnrollmentExpectedTerms::discounted(offer.clone(), one_month)
        .unwrap()
        .activation_projection();

    assert_eq!(projection.phase(), SubscriptionPhase::Recurring);
    assert_eq!(projection.initial_charge().cents(), 800);
    assert_eq!(
        projection.initial_period_rule(),
        SubscriptionPeriodRule::calendar_months(1).unwrap()
    );
    assert_eq!(projection.recurring_charge_after_initial().cents(), 1_000);
    assert_eq!(projection.discount_periods_applied(), 1);

    let three_months = discount(1_000, 800);
    let continuing = SubscriptionEnrollmentExpectedTerms::discounted(offer, three_months)
        .unwrap()
        .activation_projection();
    assert_eq!(continuing.recurring_charge_after_initial().cents(), 800);
    assert_eq!(continuing.discount_periods_applied(), 1);
}

#[test]
fn activation_projection_defers_limited_discount_consumption_for_a_paid_trial() {
    let usd = CurrencyCode::new("USD").unwrap();
    let trial = PaidTrialTerms::new(
        ChargeAmount::new(100, usd).unwrap(),
        SubscriptionPeriodRule::fixed_days(7).unwrap(),
    );
    let expected = SubscriptionEnrollmentExpectedTerms::discounted(
        offer_with(
            plan("basic"),
            1_000,
            SubscriptionPeriodRule::calendar_months(1).unwrap(),
            SubscriptionStart::PaidTrial(trial),
        ),
        discount_with_duration(
            1_000,
            800,
            SubscriptionDiscountDuration::LimitedMonths(LimitedDiscountMonths::new(1).unwrap()),
        ),
    )
    .unwrap();

    let projection = expected.activation_projection();
    assert_eq!(projection.phase(), SubscriptionPhase::PaidTrial);
    assert_eq!(projection.initial_charge().cents(), 100);
    assert_eq!(expected.initial_charge(), projection.initial_charge());
    assert_eq!(
        projection.initial_period_rule(),
        SubscriptionPeriodRule::fixed_days(7).unwrap()
    );
    assert_eq!(projection.recurring_charge_after_initial().cents(), 800);
    assert_eq!(projection.discount_periods_applied(), 0);
}

#[test]
fn limited_month_discount_requires_monthly_cadence_but_indefinite_does_not() {
    let fixed_offer = offer_with(
        plan("basic"),
        1_000,
        SubscriptionPeriodRule::fixed_days(30).unwrap(),
        SubscriptionStart::RecurringImmediately,
    );
    assert_eq!(
        SubscriptionEnrollmentExpectedTerms::discounted(fixed_offer.clone(), discount(1_000, 800),),
        Err(SubscriptionEnrollmentTermsError::LimitedDiscountCadence)
    );
    let multi_month_offer = offer_with(
        plan("basic"),
        1_000,
        SubscriptionPeriodRule::calendar_months(2).unwrap(),
        SubscriptionStart::RecurringImmediately,
    );
    assert_eq!(
        SubscriptionEnrollmentExpectedTerms::discounted(multi_month_offer, discount(1_000, 800),),
        Err(SubscriptionEnrollmentTermsError::LimitedDiscountCadence)
    );

    let saved = discount(1_000, 800);
    let indefinite = SubscriptionDiscountSnapshot::new(
        saved.code().clone(),
        None,
        saved.kind(),
        SubscriptionDiscountDuration::Indefinite,
        saved.base_charge(),
        saved.discounted_charge(),
    )
    .unwrap();
    assert!(SubscriptionEnrollmentExpectedTerms::discounted(fixed_offer, indefinite).is_ok());
}

#[test]
fn discounted_terms_reject_a_currency_mismatch() {
    let eur = CurrencyCode::new("EUR").unwrap();
    let eur_discount = SubscriptionDiscountSnapshot::new(
        SubscriptionDiscountCode::new("SAVE20EUR").unwrap(),
        None,
        SubscriptionDiscountKind::PercentOffBasisPoints(PercentOffBasisPoints::new(2000).unwrap()),
        SubscriptionDiscountDuration::LimitedMonths(LimitedDiscountMonths::new(3).unwrap()),
        ChargeAmount::new(1_000, eur).unwrap(),
        ChargeAmount::new(800, eur).unwrap(),
    )
    .unwrap();

    assert_eq!(
        SubscriptionEnrollmentExpectedTerms::discounted(offer(plan("basic"), 1_000), eur_discount,),
        Err(SubscriptionEnrollmentTermsError::CurrencyMismatch)
    );
}

#[test]
fn enrollment_debug_omits_token_key_and_contact_values() {
    let command = EnrollSubscription::new(
        SubscriptionPaymentContext::new(
            PaymentAttemptId::new(Uuid::from_u128(1)),
            BillingScopeId::new(Uuid::from_u128(2)),
            SubscriberId::new(Uuid::from_u128(3)),
            GatewayConfigurationId::new(Uuid::from_u128(4)),
            IdempotencyKey::new("secret-key").unwrap(),
            PaymentToken::new("secret-token").unwrap(),
            BillingContact::new(
                None,
                Some("Secret Name".to_owned()),
                Some("secret@example.test".to_owned()),
            )
            .unwrap(),
        )
        .with_cardholder_ip(Some(std::net::IpAddr::from([203, 0, 113, 7]).into())),
        SubscriptionEnrollmentExpectedTerms::full_price(offer(plan("basic"), 1000)),
    );
    let recovery = crate::RecoverSubscriptionPayment::new(
        command.context().clone(),
        command.plan_key().clone(),
    );
    let replacement = crate::ReplaceSubscriptionPaymentMethod::new(
        command.context().clone(),
        command.plan_key().clone(),
    );
    let debug = format!("{command:?} {recovery:?} {replacement:?}");
    for secret in [
        "secret-key",
        "secret-token",
        "Secret Name",
        "secret@example.test",
        "203.0.113.7",
    ] {
        assert!(!debug.contains(secret));
    }
    assert!(debug.contains("has_payment_token"));
    assert_eq!(debug.matches("has_cardholder_ip: true").count(), 3);
}

#[test]
fn durable_discount_debug_omits_code_and_label_values() {
    let expected = SubscriptionEnrollmentExpectedTerms::discounted(
        offer(plan("basic"), 1_000),
        SubscriptionDiscountSnapshot::new(
            SubscriptionDiscountCode::new("SECRET20").unwrap(),
            Some("Sensitive campaign label".to_owned()),
            SubscriptionDiscountKind::PercentOffBasisPoints(
                PercentOffBasisPoints::new(2_000).unwrap(),
            ),
            SubscriptionDiscountDuration::LimitedMonths(LimitedDiscountMonths::new(3).unwrap()),
            ChargeAmount::new(1_000, CurrencyCode::new("USD").unwrap()).unwrap(),
            ChargeAmount::new(800, CurrencyCode::new("USD").unwrap()).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let expected_debug = format!("{expected:?}");
    assert!(!expected_debug.contains("SECRET20"));
    assert!(!expected_debug.contains("Sensitive campaign label"));
    assert!(expected_debug.contains("has_code"));
    assert!(expected_debug.contains("has_label"));

    let snapshot = SubscriptionEnrollmentDiscountSnapshot::new(
        DiscountClaimId::new(Uuid::from_u128(10)),
        DiscountCodeId::new(Uuid::from_u128(11)),
        expected
            .discount_snapshot()
            .expect("discounted expectation should retain snapshot")
            .clone(),
    );
    let debug = format!("{snapshot:?}");
    assert!(!debug.contains("SECRET20"));
    assert!(!debug.contains("Sensitive campaign label"));
    assert!(debug.contains("has_code"));
    assert!(debug.contains("has_label"));
}
