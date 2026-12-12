-- Run as a standalone statement after the upgraded writers are serving.
-- Use a dedicated maintenance session with statement_timeout = 0 for the full scan.
-- Requeue historical approvals for the ordinary, account-scoped classifier.
-- The primary-key cursor bounds both the range inspected and each transaction.
DO $repair$
DECLARE
    after_id uuid;
    last_id uuid;
    page uuid[];
    parked_attempt uuid;
BEGIN
    SELECT id INTO last_id FROM public.billing_processor_charges ORDER BY id DESC LIMIT 1;
    LOOP
        SELECT array_agg(id ORDER BY id) INTO page
        FROM (
            SELECT id FROM public.billing_processor_charges
            WHERE id >= coalesce(after_id, '00000000-0000-0000-0000-000000000000'::uuid)
                AND (after_id IS NULL OR id <> after_id) AND id <= last_id
            ORDER BY id LIMIT 250
        ) batch;
        EXIT WHEN page IS NULL;
        PERFORM set_config('lock_timeout', '250ms', true);
        -- Older subscription sale compensation could copy the first charge's
        -- expiry reason to an open attempt carrying a different transaction.
        -- Lock that attempt, then check its own sale in a fresh statement.
        FOR parked_attempt IN
            SELECT a.id
            FROM public.billing_processor_charges c
            JOIN public.billing_payment_attempts a ON a.id = c.attempt_id
            LEFT JOIN public.billing_external_reversal_attestations r ON r.processor_charge_id = c.id
            WHERE c.id = ANY(page) AND c.charge_role = 'primary'
                AND a.attempt_kind IN ('subscription_initial', 'subscription_renewal', 'subscription_recovery')
                AND a.status = 'review_required'
                AND a.resolved_at IS NULL AND a.resolution_code = 'subscription_approved_period_expired'
                AND public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
                    <> public.billing_canonical_gateway_transaction_id(c.gateway_transaction_id)
                AND (c.progression_state IN ('external_reversal_required', 'externally_reversed') OR r.processor_charge_id IS NOT NULL)
                AND (c.state_code = 'subscription_approved_period_expired'
                     OR r.prior_resolution_code = 'subscription_approved_period_expired')
            ORDER BY a.id FOR UPDATE OF a
        LOOP
            UPDATE public.billing_payment_attempts a
            SET resolution_code = NULL, updated_at = clock_timestamp()
            WHERE a.id = parked_attempt AND NOT EXISTS (
                SELECT 1 FROM public.billing_processor_charges own
                WHERE own.gateway_account_id = a.gateway_account_id AND own.attempt_id = a.id
                    AND public.billing_canonical_gateway_transaction_id(own.gateway_transaction_id)
                        = public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
            );
        END LOOP;
        UPDATE public.billing_processor_charges c
        SET progression_state = 'pending', state_code = NULL,
            reconciliation_required_at = NULL, updated_at = clock_timestamp()
        FROM public.billing_payment_attempts a
        WHERE c.id = ANY(page) AND a.id = c.attempt_id
            AND (a.status IN ('declined', 'failed') OR c.charge_role = 'additional'
                 OR public.billing_canonical_gateway_transaction_id(a.gateway_transaction_id)
                    <> public.billing_canonical_gateway_transaction_id(c.gateway_transaction_id)
                 OR a.resolution_code = 'subscription_initial_current_grant_conflict')
            AND c.progression_state = 'reconciliation_required' AND c.amount_cents > 0
            AND public.billing_canonical_gateway_transaction_id(c.gateway_transaction_id) IS NOT NULL;
        -- Restore the disposition, prior reason and recorded time of already attested sales.
        UPDATE public.billing_processor_charges c
        SET progression_state = 'externally_reversed', state_code = r.prior_resolution_code,
            externally_reversed_at = r.attested_at, updated_at = clock_timestamp()
        FROM public.billing_external_reversal_attestations r
        JOIN public.billing_payment_attempts a ON a.id = r.attempt_id
        WHERE c.id = ANY(page) AND c.id = r.processor_charge_id AND c.attempt_id = a.id
            AND (c.progression_state <> 'externally_reversed'
                 OR c.state_code IS DISTINCT FROM r.prior_resolution_code
                 OR c.externally_reversed_at IS DISTINCT FROM r.attested_at)
            AND c.attempt_kind = a.attempt_kind AND c.billing_scope_id = a.billing_scope_id
            AND c.attempt_kind IN ('host_charge', 'subscription_initial', 'subscription_renewal', 'subscription_recovery')
            AND r.final_resolution_code = CASE WHEN a.attempt_kind = 'subscription_initial'
                THEN CASE r.reversal_kind WHEN 'refund' THEN 'subscription_initial_externally_refunded'
                         WHEN 'void' THEN 'subscription_initial_externally_voided' END
                ELSE CASE r.reversal_kind WHEN 'refund' THEN 'processor_charge_externally_refunded'
                          WHEN 'void' THEN 'processor_charge_externally_voided' END END
            AND (a.gateway_account_id, a.gateway_configuration_id, a.gateway_order_id, a.amount_cents, a.currency)
                = (r.gateway_account_id, r.gateway_configuration_id, r.gateway_order_id, r.amount_cents, r.currency)
            AND (c.gateway_account_id, c.gateway_order_id, c.amount_cents, c.currency, c.gateway_transaction_id,
                 c.gateway_payment_method_reference, c.gateway_response, c.gateway_response_code, c.gateway_response_text,
                 c.gateway_condition, c.payment_type, c.card_brand, c.card_last4, c.card_exp_month, c.card_exp_year)
                IS NOT DISTINCT FROM
                (r.gateway_account_id, r.gateway_order_id, r.amount_cents, r.currency, r.gateway_transaction_id,
                 r.gateway_payment_method_reference, r.gateway_response, r.gateway_response_code, r.gateway_response_text,
                 r.gateway_condition, r.payment_type, r.card_brand, r.card_last4, r.card_exp_month, r.card_exp_year);
        after_id := page[cardinality(page)];
        COMMIT;
    END LOOP;
END
$repair$;
