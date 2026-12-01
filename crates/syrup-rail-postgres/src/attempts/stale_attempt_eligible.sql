-- A permanent expiry park can reach either ledger first. Callers alias the attempt as a.
a.resolution_code IS DISTINCT FROM 'subscription_approved_period_expired'
AND NOT EXISTS (
    SELECT 1 FROM billing_processor_charges parked
    WHERE parked.attempt_id = a.id
        AND public.billing_canonical_gateway_transaction_id(parked.gateway_transaction_id) IS NOT NULL
        AND COALESCE(
            public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
                = public.billing_canonical_gateway_transaction_id(parked.gateway_transaction_id),
            parked.charge_role = 'primary'
        )
        AND parked.state_code = 'subscription_approved_period_expired'
        AND parked.progression_state = 'external_reversal_required'
)
