-- Internal locators for exact attestation replay or investigation of a different sale.
SELECT a.billing_scope_id, a.id AS attempt_id, r.processor_charge_id
FROM public.billing_external_reversal_attestations r
JOIN public.billing_payment_attempts a ON a.id = r.attempt_id
JOIN public.billing_processor_charges c ON c.id = r.processor_charge_id AND c.attempt_id = a.id
WHERE (
    -- An older writer recorded the reversal but left its own attempt open.
    a.status IN ('pending', 'unknown', 'review_required')
    AND (coalesce(public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id) = r.gateway_transaction_id,
                 c.charge_role = 'primary')
         OR (a.attempt_kind = 'subscription_initial' AND a.status = 'review_required'
             AND a.resolved_at IS NOT NULL AND c.charge_role = 'primary'
             AND (a.resolution_code IS NULL OR a.resolution_code = 'subscription_approved_period_expired')))
) OR (
    -- A different sale's attestation cannot prove the original transaction's outcome.
    a.status = 'failed' AND a.resolution_code = r.final_resolution_code
    AND public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id) <> r.gateway_transaction_id
    AND NOT EXISTS (
        SELECT 1 FROM public.billing_external_reversal_attestations own
        JOIN public.billing_processor_charges own_c
            ON own_c.id = own.processor_charge_id AND own_c.attempt_id = a.id
        WHERE own.attempt_id = a.id AND own.gateway_transaction_id =
            public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
            AND own.final_resolution_code = a.resolution_code
            AND a.resolved_at IS NOT DISTINCT FROM own.attested_at
            AND own_c.billing_scope_id = a.billing_scope_id
            AND own_c.attempt_kind = a.attempt_kind
            AND (a.gateway_account_id, a.gateway_configuration_id, a.gateway_order_id, a.amount_cents, a.currency)
                = (own.gateway_account_id, own.gateway_configuration_id, own.gateway_order_id, own.amount_cents, own.currency)
            AND (own_c.gateway_account_id, own_c.gateway_order_id, own_c.amount_cents, own_c.currency,
                 own_c.gateway_transaction_id, own_c.gateway_payment_method_reference, own_c.gateway_response,
                 own_c.gateway_response_code, own_c.gateway_response_text, own_c.gateway_condition,
                 own_c.payment_type, own_c.card_brand, own_c.card_last4, own_c.card_exp_month, own_c.card_exp_year)
                IS NOT DISTINCT FROM
                (own.gateway_account_id, own.gateway_order_id, own.amount_cents, own.currency,
                 own.gateway_transaction_id, own.gateway_payment_method_reference, own.gateway_response,
                 own.gateway_response_code, own.gateway_response_text, own.gateway_condition,
                 own.payment_type, own.card_brand, own.card_last4, own.card_exp_month, own.card_exp_year)
    )
)
ORDER BY a.billing_scope_id, a.id, r.processor_charge_id;
