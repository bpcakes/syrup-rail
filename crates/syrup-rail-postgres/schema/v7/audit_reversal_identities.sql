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
    -- The attempt's own sale has a verified attestation whose final code or time was not projected onto the failed row.
    a.status = 'failed'
    AND a.resolution_code IN (
        'processor_charge_externally_refunded',
        'processor_charge_externally_voided',
        'subscription_initial_externally_refunded',
        'subscription_initial_externally_voided'
    )
    AND coalesce(
        public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id) = r.gateway_transaction_id,
        c.charge_role = 'primary'
    )
    AND c.billing_scope_id = a.billing_scope_id
    AND c.attempt_kind = a.attempt_kind
    AND r.final_resolution_code = CASE WHEN a.attempt_kind = 'subscription_initial'
        THEN CASE r.reversal_kind WHEN 'refund' THEN 'subscription_initial_externally_refunded'
            WHEN 'void' THEN 'subscription_initial_externally_voided' END
        ELSE CASE r.reversal_kind WHEN 'refund' THEN 'processor_charge_externally_refunded'
            WHEN 'void' THEN 'processor_charge_externally_voided' END END
    AND (a.gateway_account_id, a.gateway_configuration_id, a.gateway_order_id, a.amount_cents, a.currency)
        = (r.gateway_account_id, r.gateway_configuration_id, r.gateway_order_id, r.amount_cents, r.currency)
    AND (c.gateway_account_id, c.gateway_order_id, c.amount_cents, c.currency,
         c.gateway_transaction_id, c.gateway_payment_method_reference, c.gateway_response,
         c.gateway_response_code, c.gateway_response_text, c.gateway_condition,
         c.payment_type, c.card_brand, c.card_last4, c.card_exp_month, c.card_exp_year)
        IS NOT DISTINCT FROM
        (r.gateway_account_id, r.gateway_order_id, r.amount_cents, r.currency,
         r.gateway_transaction_id, r.gateway_payment_method_reference, r.gateway_response,
         r.gateway_response_code, r.gateway_response_text, r.gateway_condition,
         r.payment_type, r.card_brand, r.card_last4, r.card_exp_month, r.card_exp_year)
    AND (a.resolution_code IS DISTINCT FROM r.final_resolution_code
         OR a.resolved_at IS DISTINCT FROM r.attested_at)
) OR (
    -- No verified own-sale attestation exists for this failed reversal closure
    -- (either the attestation identifies another sale, or its stored evidence
    -- does not match the charge and attempt).
    a.status = 'failed'
    AND a.resolution_code IN (
        'processor_charge_externally_refunded',
        'processor_charge_externally_voided',
        'subscription_initial_externally_refunded',
        'subscription_initial_externally_voided'
    )
    AND NOT EXISTS (
        SELECT 1 FROM public.billing_external_reversal_attestations own
        JOIN public.billing_processor_charges own_c
            ON own_c.id = own.processor_charge_id AND own_c.attempt_id = a.id
        WHERE own.attempt_id = a.id
            AND coalesce(
                public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id) = own.gateway_transaction_id,
                own_c.charge_role = 'primary'
            )
            AND own_c.billing_scope_id = a.billing_scope_id
            AND own_c.attempt_kind = a.attempt_kind
            AND own.final_resolution_code = CASE WHEN a.attempt_kind = 'subscription_initial'
                THEN CASE own.reversal_kind WHEN 'refund' THEN 'subscription_initial_externally_refunded'
                    WHEN 'void' THEN 'subscription_initial_externally_voided' END
                ELSE CASE own.reversal_kind WHEN 'refund' THEN 'processor_charge_externally_refunded'
                    WHEN 'void' THEN 'processor_charge_externally_voided' END END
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
