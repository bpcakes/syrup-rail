-- A permanent expiry park or verified reversal can reach the charge ledger before the attempt.
-- Callers alias the attempt as a.
a.resolution_code IS DISTINCT FROM 'subscription_approved_period_expired'
AND NOT EXISTS (
    SELECT 1 FROM billing_processor_charges parked
    LEFT JOIN billing_external_reversal_attestations r
        ON r.processor_charge_id = parked.id
        AND r.attempt_id = a.id
        AND parked.billing_scope_id = a.billing_scope_id
        AND parked.attempt_kind = a.attempt_kind
        AND parked.attempt_kind IN (
            'host_charge',
            'subscription_initial',
            'subscription_renewal',
            'subscription_recovery'
        )
        AND r.final_resolution_code = CASE
            WHEN a.attempt_kind = 'subscription_initial'
            THEN CASE r.reversal_kind
                WHEN 'refund' THEN 'subscription_initial_externally_refunded'
                WHEN 'void' THEN 'subscription_initial_externally_voided'
            END
            ELSE CASE r.reversal_kind
                WHEN 'refund' THEN 'processor_charge_externally_refunded'
                WHEN 'void' THEN 'processor_charge_externally_voided'
            END
        END
        AND (
            a.gateway_account_id,
            a.gateway_configuration_id,
            a.gateway_order_id,
            a.amount_cents,
            a.currency
        ) = (
            r.gateway_account_id,
            r.gateway_configuration_id,
            r.gateway_order_id,
            r.amount_cents,
            r.currency
        )
        AND (
            parked.gateway_account_id,
            parked.gateway_order_id,
            parked.amount_cents,
            parked.currency,
            parked.gateway_transaction_id,
            parked.gateway_payment_method_reference,
            parked.gateway_response,
            parked.gateway_response_code,
            parked.gateway_response_text,
            parked.gateway_condition,
            parked.payment_type,
            parked.card_brand,
            parked.card_last4,
            parked.card_exp_month,
            parked.card_exp_year
        ) IS NOT DISTINCT FROM (
            r.gateway_account_id,
            r.gateway_order_id,
            r.amount_cents,
            r.currency,
            r.gateway_transaction_id,
            r.gateway_payment_method_reference,
            r.gateway_response,
            r.gateway_response_code,
            r.gateway_response_text,
            r.gateway_condition,
            r.payment_type,
            r.card_brand,
            r.card_last4,
            r.card_exp_month,
            r.card_exp_year
        )
    WHERE parked.attempt_id = a.id
        AND public.billing_canonical_gateway_transaction_id(parked.gateway_transaction_id) IS NOT NULL
        AND (
            (
                COALESCE(
                    public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
                        = COALESCE(
                            r.gateway_transaction_id,
                            public.billing_canonical_gateway_transaction_id(parked.gateway_transaction_id)
                        ),
                    parked.charge_role = 'primary'
                )
                AND (
                    r.processor_charge_id IS NOT NULL
                    OR (
                        parked.state_code = 'subscription_approved_period_expired'
                        AND parked.progression_state = 'external_reversal_required'
                    )
                )
            )
            OR (
                r.processor_charge_id IS NOT NULL
                AND a.attempt_kind = 'subscription_initial'
                AND a.status = 'review_required'
                AND a.resolved_at IS NOT NULL
                AND parked.charge_role = 'primary'
                AND (
                    a.resolution_code IS NULL
                    OR a.resolution_code = 'subscription_approved_period_expired'
                )
            )
        )
)
