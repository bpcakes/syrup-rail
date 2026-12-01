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
        WHERE own.attempt_id = a.id AND own.gateway_transaction_id =
            public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
            AND own.final_resolution_code = a.resolution_code
    )
)
ORDER BY a.billing_scope_id, a.id, r.processor_charge_id;
