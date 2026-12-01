-- Every schema-v7 column of billing_payment_attempts, named explicitly.
-- A cached `*` projection fails once a later schema appends a column, so
-- runtime reads use this list and keep working across that upgrade.
-- Comments here are part of the SQL text: keep them line comments.
id, billing_scope_id, subscriber_id, plan_key,
        host_charge_target_id, subscription_id, payment_method_id,
        attempt_kind, status, idempotency_key, request_fingerprint,
        amount_cents, currency, billing_period_start_at,
        billing_period_end_at, gateway_account_id,
        gateway_configuration_id, required_gateway_account_mode,
        gateway_order_id,
        gateway_transaction_id, gateway_payment_method_reference,
        gateway_response, gateway_response_code, gateway_response_text,
        gateway_condition, payment_type, card_brand, card_last4,
        card_exp_month, card_exp_year, submitted_at, resolved_at,
        created_at, updated_at, gateway_lifecycle_status,
        gateway_lifecycle_action, gateway_lifecycle_at,
        gateway_lifecycle_reconciled_at, refunded_amount_cents,
        billing_first_name, billing_email, resolution_code, review_required_at,
        payment_method_update_expected_payment_method_id,
        payment_method_update_expected_initial_transaction_id,
        subscription_expected_payment_method_id,
        subscription_expected_initial_transaction_id,
        subscription_expected_status,
        subscription_initial_discount_claim_id,
        subscription_initial_discount_code_id,
        subscription_initial_discount_code_snapshot,
        subscription_initial_discount_label_snapshot,
        subscription_initial_discount_kind,
        subscription_initial_discount_amount_off_cents,
        subscription_initial_discount_percent_off_bps,
        subscription_initial_discount_currency,
        subscription_initial_discount_duration,
        subscription_initial_discount_duration_months,
        subscription_initial_discount_base_amount_cents,
        subscription_initial_discount_discounted_amount_cents,
        subscription_initial_terms_version,
        subscription_initial_start_kind,
        subscription_initial_trial_amount_cents,
        subscription_initial_trial_period_kind,
        subscription_initial_trial_period_count,
        subscription_initial_recurring_base_amount_cents,
        subscription_initial_recurring_period_kind,
        subscription_initial_recurring_period_count,
        subscription_initial_dunning_retry_delays_seconds,
        subscription_initial_dunning_exhaustion,
        subscription_initial_past_due_access, billing_last_name,
        billing_address_line1, billing_address_line2, billing_address_city,
        billing_address_region, billing_address_postal_code,
        billing_address_country, gateway_avs_response,
        (
            -- The two disjoint branches use the attempt-keyed identified and unidentified indexes.
            SELECT ARRAY[c.progression_state, CASE WHEN sale.is_attempt_sale THEN 'primary' ELSE 'additional' END, c.state_code,
                CASE WHEN bool_or(c.progression_state IN ('pending', 'reconciliation_required')) OVER () THEN 'unresolved' END]
            FROM (
                SELECT progression_state, charge_role, gateway_transaction_id, state_code
                FROM billing_processor_charges WHERE attempt_id = billing_payment_attempts.id
                    AND public.billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NOT NULL
                UNION ALL
                SELECT progression_state, charge_role, gateway_transaction_id, state_code
                FROM billing_processor_charges WHERE attempt_id = billing_payment_attempts.id
                    AND public.billing_canonical_gateway_transaction_id(gateway_transaction_id) IS NULL
            ) c
            CROSS JOIN LATERAL (SELECT COALESCE(
                public.billing_canonical_gateway_transaction_id(billing_payment_attempts.gateway_transaction_id)
                    = c.gateway_transaction_id, c.charge_role = 'primary'
            ) AS is_attempt_sale) sale
            ORDER BY (c.progression_state = 'external_reversal_required') DESC,
                (c.progression_state IN ('pending', 'reconciliation_required')) DESC, sale.is_attempt_sale DESC
            LIMIT 1
        ) AS charge_disposition
