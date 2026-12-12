use super::*;

fn build_attempt(
    target: PaymentAttemptTarget,
    status: PaymentAttemptStatus,
    submitted_at: Option<DateTime<Utc>>,
    resolution_code: Option<crate::PaymentResolutionCode>,
) -> PaymentAttempt {
    let cents = if target.kind() == crate::PaymentAttemptKind::SubscriptionPaymentMethodUpdate {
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
                (status == PaymentAttemptStatus::ReviewRequired).then(|| result_test_instant(2)),
                result_test_instant(0),
                result_test_instant(3),
            ),
        ),
    )
    .unwrap()
}

fn host_target() -> PaymentAttemptTarget {
    PaymentAttemptTarget::HostCharge {
        target_id: HostChargeTargetId::new(Uuid::from_u128(8)),
    }
}

#[test]
fn payment_decisions_distinguish_confirmation_pending_parked_and_terminal_outcomes() {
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

    let renewal = build_attempt(renewal_target(), PaymentAttemptStatus::Pending, None, None);
    assert_eq!(
        renewal.replay_disposition(),
        crate::PaymentAttemptReplayDisposition::AwaitPreparedRenewal
    );
    assert!(!renewal.replay_disposition().may_reach_provider());
    assert!(renewal.is_locally_expirable());

    let reversal =
        crate::ApprovalObservation::AwaitingReversal(approved_result_confirmation("separate-sale"));
    let subscription = SubscriptionEnrollmentPaymentResult::not_applied_with_observation(
        renewal,
        Some(reversal.clone()),
    )
    .unwrap();
    let host = HostChargePaymentResult::with_approval_observation(
        build_attempt(host_target(), PaymentAttemptStatus::Pending, None, None),
        Some(reversal),
    )
    .unwrap();
    assert_eq!(
        subscription.decision().outcome,
        SubscriptionPaymentOutcome::ConfirmationPending
    );
    assert_eq!(
        host.decision().outcome,
        crate::HostChargePaymentOutcome::ConfirmationPending
    );
    assert!(subscription.decision().has_charge_awaiting_reversal);
    assert!(host.decision().has_charge_awaiting_reversal);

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
            sub_result.decision().outcome,
            SubscriptionPaymentOutcome::ConfirmationPending
        );
        assert!(sub_result.is_confirmation_pending());
        assert!(!sub_result.has_unattached_approved_evidence());

        let host_result =
            HostChargePaymentResult::new(build_attempt(host_target(), status, submitted_at, None))
                .unwrap();
        assert_eq!(
            host_result.decision().outcome,
            crate::HostChargePaymentOutcome::ConfirmationPending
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
        assert_eq!(result.decision().outcome, SubscriptionPaymentOutcome::ConfirmationPending);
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
        parked_sub.decision().outcome,
        SubscriptionPaymentOutcome::ParkedApproval(crate::ApprovalPark::ExpiredPeriod)
    );
    assert!(!parked_sub.is_confirmation_pending());

    let additional = SubscriptionEnrollmentPaymentResult::confirmation_pending(
        parked_sub.attempt().clone(),
        approved_result_confirmation("separate-approval"),
    )
    .unwrap();
    assert!(additional.has_unattached_approved_evidence());
    assert_eq!(additional.decision(), parked_sub.decision());

    let parked_host = HostChargePaymentResult::new(build_attempt(
        host_target(),
        PaymentAttemptStatus::ReviewRequired,
        Some(result_test_instant(1)),
        Some(crate::PaymentResolutionCode::HostChargeApprovedStaleState),
    ))
    .unwrap();
    assert_eq!(
        parked_host.decision().outcome,
        crate::HostChargePaymentOutcome::ParkedApproval(crate::ApprovalPark::StateConflict(
            crate::PaymentResolutionCode::HostChargeApprovedStaleState
        ))
    );
    assert!(!parked_host.is_confirmation_pending());

    let refund = crate::PaymentResolutionCode::SubscriptionInitialExternallyRefunded;
    let reversed = build_attempt(
        PaymentAttemptTarget::SubscriptionInitial {
            terms_version: crate::SubscriptionEnrollmentTermsVersion::V2,
            offer: offer(plan("result-plan"), 1000),
            discount: None,
            application: None,
        },
        PaymentAttemptStatus::Failed,
        Some(result_test_instant(1)),
        Some(refund),
    )
    .with_charge_disposition(crate::AttemptChargeDisposition::Unresolved {
        reversal_review: None,
    });
    for observation in [
        None,
        Some(crate::ApprovalObservation::AwaitingConfirmation(
            approved_result_confirmation("separate-approval"),
        )),
    ] {
        let payment = SubscriptionEnrollmentPaymentResult::not_applied_with_observation(
            reversed.clone(),
            observation,
        )
        .unwrap();
        assert_eq!(
            payment.decision().outcome,
            SubscriptionPaymentOutcome::ExternallyReversed { code: refund }
        );
        assert!(!payment.is_confirmation_pending());
    }

    let approved = build_attempt(
        host_target(),
        PaymentAttemptStatus::Approved,
        Some(result_test_instant(1)),
        None,
    );
    use crate::{
        CumulativeRefundCents, GatewayLifecycleState, HostChargePaymentOutcome, PaymentReversalKind,
    };
    for (state, expected) in [
        (
            GatewayLifecycleState::Unknown,
            HostChargePaymentOutcome::Paid,
        ),
        (
            GatewayLifecycleState::Settled {
                cumulative_refunded_cents: Some(CumulativeRefundCents::new(500).unwrap()),
            },
            HostChargePaymentOutcome::Paid,
        ),
        (
            GatewayLifecycleState::Voided,
            HostChargePaymentOutcome::Reversed(PaymentReversalKind::Voided),
        ),
        (
            GatewayLifecycleState::Refunded {
                cumulative_refunded_cents: CumulativeRefundCents::new(1000).unwrap(),
            },
            HostChargePaymentOutcome::Reversed(PaymentReversalKind::Refunded),
        ),
        (
            GatewayLifecycleState::Chargeback {
                cumulative_refunded_cents: None,
            },
            HostChargePaymentOutcome::Reversed(PaymentReversalKind::Chargeback),
        ),
    ] {
        let attempt = PaymentAttempt::new(
            approved.identity(),
            approved.request().clone(),
            PaymentAttemptState::new(
                approved.status(),
                None,
                approved.state().processor_evidence().clone(),
                PaymentAttemptLifecycle::new(state, None, None, None),
                approved.state().timestamps(),
            ),
        )
        .unwrap();
        let payment = HostChargePaymentResult::new(attempt).unwrap();
        assert_eq!(payment.decision().outcome, expected);
        assert!(!payment.is_confirmation_pending());
    }
}

#[test]
fn late_approval_preserves_observation_and_terminal_product_outcome() {
    let observation = approved_result_confirmation("late-renewal-approval");
    let result = SubscriptionEnrollmentPaymentResult::not_applied_with_observation(
        result_test_attempt(PaymentAttemptStatus::Declined),
        Some(crate::ApprovalObservation::AwaitingReversal(
            observation.clone(),
        )),
    )
    .unwrap();
    assert_eq!(result.status(), PaymentAttemptStatus::Unknown);
    assert_eq!(result.processor_evidence(), observation.evidence());
    assert_eq!(
        result.decision().outcome,
        SubscriptionPaymentOutcome::Declined
    );
    assert!(result.decision().has_charge_awaiting_reversal);
    assert!(!result.is_confirmation_pending());
    assert!(result.has_unattached_approved_evidence());
    assert_eq!(
        result.into_parts_with_observation_diagnostics().2,
        Some(observation.into_evidence())
    );
}

#[test]
fn unverified_external_reversal_requires_confirmation_and_verified_sale_blocks_local_expiry() {
    let refund = crate::PaymentResolutionCode::ProcessorChargeExternallyRefunded;
    for (submitted_at, expected_phase) in [
        (
            Some(result_test_instant(1)),
            crate::PaymentAttemptPhase::SubmittedReviewRequired,
        ),
        (None, crate::PaymentAttemptPhase::UnsubmittedReview),
    ] {
        let subscription_attempt = build_attempt(
            PaymentAttemptTarget::SubscriptionInitial {
                terms_version: crate::SubscriptionEnrollmentTermsVersion::V2,
                offer: offer(plan("mismatched-reversal"), 1000),
                discount: None,
                application: None,
            },
            PaymentAttemptStatus::Failed,
            submitted_at,
            Some(crate::PaymentResolutionCode::SubscriptionInitialExternallyRefunded),
        )
        .with_charge_disposition(crate::AttemptChargeDisposition::Settled)
        .with_sale_attestation(crate::AttemptSaleAttestation::Unverified);
        assert_eq!(subscription_attempt.phase(), expected_phase);
        assert_eq!(
            subscription_attempt.replay_disposition(),
            crate::PaymentAttemptReplayDisposition::ReturnCanonical
        );
        let sub_result =
            SubscriptionEnrollmentPaymentResult::not_applied(subscription_attempt).unwrap();
        assert_eq!(
            sub_result.decision().outcome,
            SubscriptionPaymentOutcome::ConfirmationPending
        );
        assert!(sub_result.is_confirmation_pending());

        let host_attempt = build_attempt(
            host_target(),
            PaymentAttemptStatus::Failed,
            submitted_at,
            Some(refund),
        )
        .with_charge_disposition(crate::AttemptChargeDisposition::Settled)
        .with_sale_attestation(crate::AttemptSaleAttestation::Unverified);
        assert_eq!(host_attempt.phase(), expected_phase);
        let host_result = HostChargePaymentResult::new(host_attempt).unwrap();
        assert_eq!(
            host_result.decision().outcome,
            crate::HostChargePaymentOutcome::ConfirmationPending
        );
        assert!(host_result.is_confirmation_pending());
    }

    let attested_unsubmitted_host = build_attempt(
        host_target(),
        PaymentAttemptStatus::ReviewRequired,
        None,
        None,
    )
    .with_charge_disposition(crate::AttemptChargeDisposition::Settled)
    .with_sale_attestation(crate::AttemptSaleAttestation::Verified);
    assert!(!attested_unsubmitted_host.is_locally_expirable());
    assert_eq!(
        attested_unsubmitted_host.replay_disposition(),
        crate::PaymentAttemptReplayDisposition::ReturnCanonical
    );
    assert!(!crate::review_required_attempt_can_be_manually_failed(
        &attested_unsubmitted_host
    ));
}
