-- Run as a standalone statement after the upgraded writers are serving.
-- Use a dedicated maintenance session with statement_timeout = 0 for the full scan.
-- Requeue historical approvals for the ordinary, account-scoped classifier.
-- The primary-key cursor bounds both the range inspected and each transaction.
DO $repair$
DECLARE
    after_id uuid;
    last_id uuid;
    page uuid[];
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
        after_id := page[cardinality(page)];
        COMMIT;
    END LOOP;
END
$repair$;
