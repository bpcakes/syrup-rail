# Syrup Rail PostgreSQL Crate Guide

## Purpose

Own the canonical provider-neutral PostgreSQL schema contract, SQLx queries,
and transaction orchestration.

## Key entrypoints

- `src/lib.rs` — the public PostgreSQL operation facade and crate-private
  module ownership map.
- `schema/v7/install.sql` — current authoritative fresh-install DDL;
  `schema/v7/upgrade_from_v6.sql` is the one-transaction, online forward-only
  v6 upgrade that appends the nullable `varchar(1)`
  `billing_payment_attempts.gateway_avs_response` column and replaces
  `billing_host_charge_ledger_admission` to require it empty before `submit`.
- `schema/v6/**` — immutable shipped version-6 distribution artifacts,
  including the one-transaction, stopped-writer v5 cutover
  (`upgrade_from_v5.sql`) that widens the attempt resolution-code and
  external-reversal prior-resolution CHECK lists for billing-period expiry.
- `schema/v5/**` — immutable shipped version-5 distribution artifacts,
  including the one-transaction v4 cutover (`upgrade_from_v4.sql`) that
  appends the billing-address columns.
- `schema/v4/**` — immutable shipped version-4 distribution artifacts,
  including the staged v3 cutover (`prepare_from_v3.sql`,
  `validate_from_v3.sql`, the non-transactional `index_from_v3.sql`, and
  `upgrade_from_v3.sql`).
- `schema/v3/**` — immutable shipped version-3 distribution artifacts.
- `schema/v2/preflight_from_v1.sql`,
  `schema/v2/audit_retry_reclassification_from_v1.sql`, and
  `schema/v2/upgrade_from_v1.sql` — checked-in read-only preflight,
  informational retry-reclassification audit, and forward-only v1 cutover
  artifact. All `schema/v2/**` files are immutable shipped artifacts.
- `schema/v1/**` — immutable shipped version-1 distribution artifacts.
- `src/schema_contract.rs` — production read-only v7 runtime compatibility
  assertion, the exact v6, v5, and v4 pre-cutover assertions, feature-gated v3
  and v6-or-v7 assertions, and canonical catalog conformance;
  `src/schema_contract/fingerprint.rs` owns snapshot-consistent catalog
  fingerprinting. Version-specific, upgrade, and shared fixture tests live
  under `src/schema_contract/tests/`; checked-in install/upgrade SQL constants
  remain behind tests or the explicit `schema-contract-test-support` feature.
  `src/schema_contract/tests/upgrade/retry_reclassification.rs` owns the
  executable contract for the read-only cutover audit.
- `src/gateway_accounts.rs` — transaction-local gateway account registration
  and exact configuration activation.
- `src/attempts.rs` — stable payment-attempt persistence facade and shared
  error contract. `src/attempts/{initial,renewal,recovery,payment_method_replacement}.rs`
  own the four reservation and final-admission workflows;
  `src/attempts/{shared,persistence}.rs` own common lock/replay primitives and
  the fixed-column row codec/loaders. Initial-enrollment query and replay
  support lives in `src/attempts/initial/support.rs`.
- `src/enrollment_application.rs` — stable facade plus shared outcome,
  application, locking, and persistence support for subscription payment
  workflows.
- `src/enrollment_application/{initial,recovery,renewal,payment_method_replacement}.rs`
  — workflow-owned provider submission, foreground/reconciled outcome
  application, and compensation paths. Initial, renewal, and payment-method replacement
  approval mutations live in their nested `approval.rs` modules.
- `src/enrollment_application/outcome_support.rs` owns recurring approval
  evidence retries. The fallback uses the canonical charge writer and verifies
  an exact replay against the required disposition without locking the attempt.
- `src/enrollment_application/evidence_identity.rs` — which processor
  identifiers non-approved evidence keeps, replaces, or reports as conflicting
  across separate observations of one attempt.
- `src/renewal_failure.rs` — the single qualifying automatic-failure history
  predicate and atomic retry, exhausted, or terminal-unpaid projection.
- `src/period_expiry.rs` — the database-clock billing-period expiry check,
  canonical retirement of an obsolete due period as `unpaid`, and the
  existing-subscription past-due access policy change. The service wrapper and
  `renew` integration live in `src/subscription_billing_service/period_expiry.rs`
  and `renewal.rs`.
- `src/renewal.rs` — deterministic due-renewal selection and stable
  cursor-paginated dispatch pages. The scan timestamp is observed by
  PostgreSQL; host queue/outbox persistence and eventual renewal submission
  remain outside this crate.
- `src/paid_trial_dunning_tests.rs` — cross-module acceptance scenarios for
  paid-trial enrollment, dunning, recovery, reconciliation, entitlement, and
  cancellation.
- `src/subscription_billing_service.rs` — stable service type, shared closed
  readiness facts, conservative non-exhaustive service-error dispositions, and
  facade. Its `subscription_billing_service/{enrollment,
  error_disposition,recovery,renewal,payment_method_replacement,host_charge,
  reconciliation,subscriber,subscriber_mutation}.rs` modules own the
  corresponding classification, orchestration, and shared
  subscriber-admission boundary. The
  `subscriber_mutation.rs` owner runs cancellation through the host-prepared
  event transaction and keeps discount claim/clear gateway-free.
- `src/host_charge_application.rs` — host-charge final admission, one-shot
  provider submission, atomic host target/attempt/charge/event application,
  exact reconciliation, and approved-failure compensation.
- `src/host_charge_reconciliation.rs` — bounded stale-unsubmitted host-charge
  claiming, host-target release, and atomic local attempt failure without
  gateway I/O.
- `src/transactions.rs` — host-prepared billing transaction and typed event
  projection capability; the host recipient authorization lock comes first.
- `src/entitlement.rs` — exact scope/subscriber/plan entitlement projection and
  top-level, phase-typed protected-write guard.
- `src/billing_portal.rs` — read-only, provider-neutral customer billing
  portal and exact-plan payment-history projections. It reuses entitlement
  semantics inside one repeatable-read snapshot and selects only masked card
  display and safe attempt facts.
- `src/payment_method_metadata.rs` — independent bounded exact-query refresh of
  missing current saved-card display; `payment_method_metadata/storage.rs`
  revalidates ownership and identity under the approval and scrub domains.
- `src/payment_attempt_diagnostics.rs` — DB-only diagnostic eligibility and
  the deadline-bounded, read-only provider diagnostic query for owned
  subscription attempts; `payment_attempt_diagnostics/storage.rs` owns its
  target, eligibility, and revalidation SQL.
- `src/grants.rs` — caller-transaction grant admission, creation, and
  revocation.
- `src/discounts.rs` — exact-plan durable discount operations and the host
  offer-store port; `src/discounts/persistence.rs` owns shared locks, row
  reconstruction, and quote persistence support.
- `src/cancellation.rs` — caller-transaction exact-plan cancellation,
  attempt fences, stale update cleanup, and canonical event production.
- `src/deletion.rs` — transaction-local mutable billing-data scrubbing;
  `src/deletion/blockers.rs` owns the canonical account-deletion blocker query,
  and `src/deletion/tests.rs` classifies scrubbed and retained columns.
- `src/reconciliation.rs` — deterministic registered-account reconciliation
  candidate selection and bounded local account phases;
  `src/reconciliation/classification.rs` owns pending-charge locking and state
  classification.
- `src/lifecycle_reconciliation.rs` and `src/lifecycle_quarantine.rs` — report
  lifecycle application, pending evidence, quarantine alert cadence, and
  operator incident review/resolution.
  `src/lifecycle_reconciliation/transitions.rs` owns the exhaustive evidence
  transition table and monotonic refund-economics policy.
- `src/operator_review.rs` — stable privileged-review facade and shared error
  contract. `src/operator_review/{pages,manual_failure,external_reversal}.rs`
  own pagination and the two operator workflows; `src/processor_charge_persistence.rs`
  is their neutral shared processor-charge and immutable-attestation codec.
- `src/processor_charges.rs` — canonical charge observation and transition
  facade; `src/processor_charges/storage.rs` owns exact replay,
  transactionless identification, progression derivation, and bounded
  compensating persistence support.
- `src/host_charges.rs` — host target extension port, canonical attempt
  reservation/final admission, and typed caller-transaction access to the
  host-charge `Reserve`, `Submit`, and `Release` ledger modes.

## Edit here for X

- Change canonical tables, constraints, functions, triggers, or views in the
  current versioned schema artifact and supply a forward-only upgrade for any
  materialized version. Never edit shipped `schema/v1/**` through
  `schema/v6/**`.
- Change host conformance or schema behavior tests in the matching
  `src/schema_contract/tests/{v1,v2,v3,v4,v5,v6,v7,upgrade}` module, keep shared setup in the
  fixture modules, and update the catalog fingerprint intentionally.
- Change reusable gateway account/configuration metadata transitions in
  `src/gateway_accounts.rs`; keep host credentials outside this crate.
- Change canonical attempt row parsing/loaders in `src/attempts/persistence.rs`,
  common lock/replay primitives in `src/attempts/shared.rs`, and one operation's
  reservation/final admission in its owning `src/attempts/*.rs` workflow.
  Keep the `src/attempts.rs` facade stable and keep payment tokens and provider
  credentials outside the transaction and durable model.
- Change one subscription payment workflow's provider submission,
  attempt/charge resolution, subscription or payment-method mutation,
  discount progression, or approved-failure parking in its owning
  `src/enrollment_application/{initial,recovery,renewal,payment_method_replacement}.rs`
  module. Put initial and payment-method-replacement approval mutations in the
  corresponding nested `approval.rs`; keep only genuinely shared outcome,
  locking, codec, and transaction support in the root facade. Reconciliation
  must rebuild authority from the exact durable attempt and must not submit
  another provider mutation. Keep the complete application write set on the
  host-prepared transaction.
- Change one foreground workflow in its matching
  `src/subscription_billing_service/*.rs` owner. Enrollment and recovery build
  their sale with `SubscriptionPaymentContext::token_sale_request`, so both
  forward the request-scoped cardholder network address. Put shared subscriber
  admission, resolver identity, cooldown, and readiness behavior in
  `subscriber.rs`, and exhaustive operational error classification in
  `error_disposition.rs`; keep the root as the stable service/fact facade and
  do not introduce another subscription payment path in a host adapter.
- Change high-level cancellation or subscriber discount orchestration in
  `src/subscription_billing_service/subscriber_mutation.rs`. Admission must
  precede database work; a changed cancellation, its host event, and commit
  share the coordinator transaction, while discount claim/clear do not resolve
  a gateway or perform provider I/O.
- Change the host transaction/event boundary in `src/transactions.rs`; do not
  add arbitrary SQL callbacks or a production no-op event implementation.
- Change reusable subscription access projection or protected-write admission
  in `src/entitlement.rs`; keep host authentication and gateway availability
  outside the query/guard.
- Change customer billing portal or history SQL in `src/billing_portal.rs`.
  Preserve the exact entitlement projection and one-snapshot transaction;
  never use broad payment-attempt loaders or select provider references,
  transaction IDs, contacts, response text, or diagnostics for this surface.
  Pass selected presentation fields to the core conversion before deciding
  presence; normalized absence must remain `None`. Keep the exact-plan
  identity prefix plus descending `(created_at, id)` keyset aligned with
  `billing_payment_attempts_subscription_history_idx` in the current schema-v7
  artifacts and the runtime schema contract. Keep first-page and continuation
  SQL as separate physical statements, with the continuation keyset as an
  unconditional index condition; the PostgreSQL generic-plan regression must
  explain the exact production statements.
- Change saved-card display repair in `src/payment_method_metadata.rs` and its
  storage module. Keep initial candidate/cooldown reads in a short transaction
  with the existing billing database timeouts; end it before gateway resolution
  or provider I/O. Revalidate the exact latest
  approved attempt, account, subscriber, and current method before filling
  absent display. Preserve charge/attempt evidence and reject stale responses
  after replacement or scrubbing. Keep host scheduling and retries outside.
  Preserve the approval writer's provider brand format; canonical display
  labels are not a storage codec. Compare recognized brands on both sides,
  and keep unknown stored text without blocking unrelated absent fields.
  Honor durable account/provider cooldowns and persist query throttling through
  the existing provider-cooldown owner; keep financial evidence unchanged.
  Methods can span plans: latest approval provenance is global per method,
  while any same-account/same-subscriber subscription may prove current use.
  Stabilize that reference check under the shared method domain; never weaken
  global supersession to admit an older plan's card evidence.
  Find current references through the method-linked attempt index and subscription
  ID probes; retain generic-plan regressions for both exact production statements.
  Ignore lifecycle-only attempt timestamp changes, while preserving the method
  and subscription timestamp fences. The gateway-account share lock must span
  revalidation through commit and can briefly delay configuration/cooldown writes.
- Change payment diagnostics in `src/payment_attempt_diagnostics.rs` and its
  storage module. Keep target and cooldown reads in a short timed transaction
  that ends before resolution or provider I/O, resolve the account's current
  canonical configuration, bound the single query by 10 seconds and by the
  caller's deadline less the bookkeeping reserve, and revalidate ownership,
  configuration, transaction ID, and status after every completed provider
  response, errors included. Post-query transactions must finish within the
  caller's deadline through bounded connection waits and statement timeouts,
  never by cancelling a write midway. Never write attempts,
  charges, subscriptions, methods, or contacts; a rate limit may only extend
  the shared provider cooldown through `record_provider_cooldown`.
- Change due-renewal pagination in `src/renewal.rs`. Preserve every current
  eligibility gate, bind the first page's database-observed timestamp into all
  time-dependent gates on every continuation, retain strict ascending
  `(next_payment_attempt_at, subscription_id)` keyset order, and keep
  `due_renewals` as the fixed-limit first-page compatibility wrapper. Keep the
  first-page and continuation SQL phases separate, force the candidate CTE to
  fold so it is not unconditionally materialized before the outer page limit,
  and keep that keyset aligned with `billing_subscriptions_due_idx` for all-mode
  scans and `billing_subscriptions_due_mode_idx` for mode-specific scans in
  the current schema-v7 install artifact and the complete runtime index contract. Folding and
  aligned indexes make early stopping available; PostgreSQL still chooses plans
  by cost, so representative host data belongs in migration rehearsal. Do not
  introduce a canonical lease or queue writer; host outbox/queue transactions
  remain host-owned. This freezes eligibility time rather than holding a
  cross-page MVCC snapshot, so concurrent candidates behind a cursor can wait
  for a fresh scan.
- Change billing-period expiry checks, retirement, or the past-due access
  policy change in `src/period_expiry.rs`; change where the policy applies in
  the owning attempt admission and `enrollment_application` workflow modules.
- Change grant mutation policy in `src/grants.rs`; keep host user existence,
  actor authorization, and actor presentation in the host transaction.
- Change reusable discount operations or the offer-store port in
  `src/discounts.rs`, and shared row/lock support in
  `src/discounts/persistence.rs`; keep host acquisition metadata in the host
  transaction and host plan pricing behind `SubscriptionOfferStore`.
- Change exact-plan cancellation in `src/cancellation.rs`; the host must lock
  the live or retained event recipient first, append the returned event in the
  same transaction, and leave stored payment methods unchanged.
- Change canonical deletion admission in `src/deletion/blockers.rs` and billing
  attempt/payment-method scrub policy in `src/deletion.rs`; keep host identity,
  order, fulfillment, and retained-subject work in the host transaction. Classify every new attempt or
  method column as retained, cleared, or rewritten in the scrub tests.
- Change registered-account reconciliation selection, local stale-attempt
  phases, or exact-query claiming/negative observation transitions in
  `src/reconciliation.rs`, and pending-charge classification in
  `src/reconciliation/classification.rs`; preserve persisted
  plan-key identity and aggregate locks, keep the fixed per-account envelopes,
  and keep host configuration filtering and queue encoding outside the shared
  operations.
- Change report lifecycle persistence or operator quarantine review in
  `src/lifecycle_reconciliation.rs` and `src/lifecycle_quarantine.rs`; keep host
  alert transport, authorization, cursor encoding, and admin presentation out.
- Change processor-charge external-reversal attestation in
  `src/operator_review/external_reversal.rs`, manual failure in
  `src/operator_review/manual_failure.rs`, pagination in
  `src/operator_review/pages.rs`, and shared charge/attestation reconstruction
  in `src/processor_charge_persistence.rs`. Preserve exact plan-bearing
  revalidation, immutable evidence, replay/conflict semantics, and
  same-transaction host release. A reversal settles the attempt identified by its
  recorded transaction ID, falling back to the primary charge when that ID is absent.
  When a later observation identifies an attested sale on an open attempt, use
  the attestation’s final code and time before deciding target release or dunning.
  Earlier initial-enrollment writers could reopen an already resolved attempt for
  its first approved charge. Attestation closes that historical review using
  the retained resolution timestamp. Keep the prior reason on the reversed charge
  and accept the final code stored by earlier pending-charge classifiers on replay.
- Change processor-charge observation/transition entrypoints in
  `src/processor_charges.rs` and exact replay, progression, or compensating
  storage support in `src/processor_charges/storage.rs`; keep one canonical
  writer, preserve immutable evidence and transaction ownership, and retry only
  explicitly transient database failures outside a caller-owned transaction.
- Change host-charge shared-ledger safety in `src/host_charges.rs`; the host
  target must already be locked on the supplied connection, and ordinary
  unsafe or same-key contender outcomes remain typed rather than errors.
- Change host-charge outcome application or exact reconciliation in
  `src/host_charge_application.rs`; target transition, attempt resolution,
  processor evidence, and event append must share the host transaction.
- Change stale unsubmitted host-charge cleanup in
  `src/host_charge_reconciliation.rs`; preserve the bounded durable claim,
  transition the host target before canonical attempt failure, commit both
  changes atomically, and never perform gateway I/O.

## Invariants

- No runtime migrator in production service construction.
- `assert_runtime_schema_v7_compatible`, the feature-gated
  `assert_runtime_schema_v6_or_v7_compatible`, and
  `assert_runtime_schema_v6_compatible` must reuse the complete canonical
  catalog/fingerprint check in one read-only snapshot, reject any PostgreSQL
  major other than 18, and run no DDL; the v6-or-v7 check differs only in
  accepting either exact fingerprint and stays behind
  `schema-contract-test-support` in 0.7.0 so upgrading hosts switch to the v7
  check at compile time. Hosts apply versioned install and
  forward-only upgrade artifacts through their own migrations. The retained
  `assert_runtime_schema_v5_compatible` and `assert_runtime_schema_v4_compatible`
  check only their pre-cutover states.
- Committed SQLx metadata lives in `crates/syrup-rail-postgres/.sqlx`.
- Use SQLx and SQLx CLI 0.9.1 with Rust 1.94 or later. Regenerate metadata
  with `scripts/check-sqlx.sh --prepare` against the current schema v7.
- Recovery admission relies on the exactly pinned `sqlx-core` transaction-depth
  API to reject nested transactions. Keep this guard and its database tests
  when upgrading SQLx; `Connection::is_in_transaction` alone is insufficient.
- Provider wire strings belong in `syrup-rail-nmi`, not here. Schema v7
  bounds `gateway_avs_response` to `varchar(1)` but does not restrict its
  vocabulary, and `scrub_subscriber_billing_data` retains it. Attempt writers
  store only `ProcessorEvidence::avs_response` (`GatewayAvsResponse`, one ASCII
  letter or digit); never persist raw provider text or address fragments there.
- The feature-gated `assert_v1_conforms`, `assert_v2_conforms`,
  `assert_v3_conforms`, `assert_v4_conforms`, `assert_v5_conforms`,
  `assert_v6_conforms`, and `assert_v7_conforms` wrappers are also read-only;
  mutation and locking
  behavior belongs in package fixtures and host-seeded integration tests.
- Host objects attached to canonical relations use explicit host prefixes;
  `billing_*` constraint and index names are reserved for canonical objects.
  Separately named host tables, constraints, indexes, functions, and triggers
  are supported extensions. Canonical table and view columns are closed, so
  host-specific columns on them are unsupported regardless of prefix.
- Host code composes transaction-local operations on its existing connection;
  shared operations never persist or receive plaintext provider credentials.
- Hosts classify high-level service failures through
  `SubscriptionBillingServiceError::disposition()` with a conservative wildcard
  branch. A retryable disposition permits only the same idempotent command and
  key; it never guarantees success. Do not fabricate a cooldown delay when
  `retry_after()` is absent, and do not retry conflicts as-is.
- Offer-dependent discount operations lock the exact host plan row through the
  caller's connection; implementations must not open a second connection.
- Enrollment offer locks receive one stable reservation context at both
  reservation and submission-admission stages. Host attempt-history
  eligibility queries exclude the supplied in-flight attempt ID so a prepared
  enrollment cannot disqualify itself. Submission admission acquires the
  subscriber/plan advisory lock, then locks and validates the attempt before
  invoking `lock_enrollment_offer`; reservation uses the same advisory lock but
  may invoke the offer callback before inserting or locking the attempt. Keep
  offer callbacks on the supplied connection and do not acquire attempt-ledger
  locks from them. Already-admitted replay and wrong-mode rejection return
  before the submission-admission offer callback.
- Initial enrollment reserves a token-free attempt before provider I/O, then
  revalidates plan, claim, billing blockers, attempt fingerprint, and exact
  gateway configuration under locks immediately before submission admission.
- Final admission must commit before it yields the non-cloneable one-shot sale
  capability. Final admission requires fresh PostgreSQL statement snapshots
  (normally READ COMMITTED) to revalidate independently retained charges.
  No transaction or lock spans provider I/O, and an already
  admitted attempt never yields another sale capability.
- Matching submitted/terminal/stale replay and same-key conflict resolve before
  host admission. A matching prepared retry rebinds to the durable attempt ID;
  a newly generated candidate ID is never exposed to the provider.
- Initial enrollment checks the durable account/provider cooldown before
  reservation, after reservation before readiness, and after committed final
  admission. A post-reservation stop resolves the exact attempt, and provider
  throttle evidence extends its matching cooldown in that same transaction.
- Host charges use the same replay, cooldown, readiness, committed-admission,
  one-shot submission, and durable evidence rules. Host target policy stays
  behind `HostChargeTargetStore`, whose operations use only the supplied
  connection and lock the target before entering the canonical ledger.
  Preflight snapshots without changing host business state; reservation may
  perform the host's retryable-target transition before the attempt insert.
- Initial approval begins with the host recipient lock, then the shared
  payment-method domain and exact plan aggregate. Method, subscription,
  discount/claim, attempt, processor charge, and `SubscriptionStarted` event
  commit together. Pending confirmation requires a durable review attempt or
  immutable processor-charge observation.
- Recovery derives its due period, amount, subscription identity, and expected
  payment state from the locked canonical subscription. Approval replaces the
  method, advances the period and discount, applies the immutable charge, and
  appends `SubscriptionRenewed` in the same host-prepared transaction.
- New recovery reservations require `past_due`. Final admission and application
  separately honor the exact `active` or `past_due` state snapshotted by an
  already-durable attempt, so preserved v1 authority can complete without
  reopening recovery for active subscriptions.
- Renewal final admission reads the subscription phase under the aggregate
  lock and sets `first_charge_after_paid_trial` while it is still
  `paid_trial`. Only applied renewal or recovery approval moves the phase to
  `recurring`, so the flag covers the first post-trial charge and every dunning
  retry of it. The statement descriptor itself is chosen by the core
  `ResolvedGateway::sale` policy, not by this crate.
- `next_renewal_at` remains the economic period anchor;
  `next_payment_attempt_at` alone controls automatic dispatch. Foreground,
  exact reconciliation, and operator review apply qualifying automatic
  customer failures through `renewal_failure.rs` and append every returned
  event before commit.
- Every path that applies a qualifying automatic failure passes the
  coordinator's `renewal_decline_retry_advice` for that attempt's gateway
  provider key and durable processor evidence; only the latest failure's
  advice shapes its disposition. Earlier failures of the period remain
  admitted by the schedule alone, so history written before a host enabled
  advice, or under an older provider interpretation, stays valid.
- Renewal dispatch applies subscription, provider, account, update, and cursor
  gates before a lateral probe of the exact `(subscription_id,
  next_renewal_at)` attempt history. Do not restore a global attempt-history
  aggregate or broaden the period predicate.
- A qualifying automatic-renewal failure is terminal attempt history. Late
  approved evidence is retained through processor-charge reversal review
  without rewriting that terminal attempt. Runtime v2 transitions require
  qualifying automatic-renewal history. The v1 cutover additionally accepts a
  submitted, operator-reviewed recovery manually transitioned to `failed` with
  an exact `active` optimistic snapshot as legacy `past_due` provenance: its
  earliest resolution timestamp owns the suspension boundary, it consumes no
  dunning step, and the scheduler resumes at the economic period anchor. Rows
  with neither causal form remain invalid; readers never synthesize payment
  evidence or access timestamps to repair them. Load both forms through the
  causal-history boundary in `renewal_failure.rs`; it owns admission of the
  first v2 automatic result and access timing for cancellation and terminal
  events.
- `SubscriptionPaymentFailed.access` is the canonical post-failure access
  projection. Build it only from the locked subscription's snapshotted policy
  and causal failure history, and reuse the same projection for any matching
  terminal event boundary.
- Discount-code list and disable operations administer durable records without
  consulting the current offer. Only active create/update, validation, and
  claim paths lock the host offer and construct current pricing.
- Billing-period expiry is host-selected through
  `BillingTransactionCoordinator::subscription_period_expiry_policy` and
  defaults to `Disabled`; with it disabled, admission and approval
  application keep their historical behavior.
  Compare a period end with the database clock (`end <= clock_timestamp()` is
  expired) under the workflow's locks, never with application time. An
  approval for an expired period moves its primary charge to
  `external_reversal_required` and its attempt to `review_required`, both with
  `subscription_approved_period_expired`, without changing the subscription,
  method, discount, or events; the storage-failure compensation path, the
  attempt-locked evidence-only fallback, and the reopening of a terminal
  initial attempt for review apply the same disposition. A different sale on a
  closed attempt parks only the charge and preserves the terminal result. The evidence-only
  fallback never reopens a terminal attempt; it moves that attempt's primary
  charge to external-reversal review with the expiry code instead, as do the
  terminal-attempt branches of renewal and recovery application. An attempt parked with that code is never applied,
  resolved by a later non-approved observation, or re-parked generically,
  regardless of the current policy. Exact reconciliation checks both ledgers for
  the permanent park, including while the attempt row still awaits its update.
  Negative subscription outcomes lock the attempt against charge inserts and lock
  its primary charge before re-reading the expiry disposition and deciding dunning.
  Foreground compensation follows the durable charge ID even if reconciliation
  identifies a transactionless observation before the result is loaded.
  The lock-free last-resort evidence write cannot lock the attempt: it leaves
  the attempt untouched, but under the policy a new identified primary charge
  for an expired period starts in external-reversal review with the expiry
  code, and a nonterminal attempt's next reconciled application parks it. Hosts keep the policy enabled once they enable
  it; disabling it returns approvals that were not yet parked to historical
  application. The transaction-consuming recovery admission accepts only a
  top-level transaction so its commit cannot be a savepoint release. Final admission rejects an expired period with
  `subscription_period_expired_before_charge`, which is not qualifying dunning
  history.
- Retirement of an obsolete due period is the only expiry transition to
  `unpaid`. It requires the exact owner, plan, subscription, `active` or
  `past_due` status, unchanged `next_renewal_at`, and an expired period (the
  service's `renew` retires only lifecycles in its own gateway account mode), and it
  refuses while any submitted, unknown, review-required, or same-period
  approved renewal/recovery attempt or any pending, reconciliation-required,
  or external-reversal-required charge remains. It rejects the period's
  unsubmitted authority in the same transaction, preserves every date, amount,
  identifier, and payment record, never touches a canceled lifecycle, and
  emits `SubscriptionPeriodExpired`.
- A verified external reversal is terminal financial history. Reconciliation
  excludes reversed renewal/recovery attempts, and an observation of the
  original approval for a terminal attempt whose charge is externally reversed
  returns the terminal result without transitioning the charge or reopening
  the attempt.
- The past-due access policy change touches only an `active` or `past_due`
  row's persisted `past_due_access` under the aggregate and row locks; access
  is always derived from that policy and durable failure history, never stored.
- `unpaid` is terminal financial history: it grants no entitlement, permits no
  renewal or recovery, and cannot keep a payment method enabled as collection
  authority. It is not rewritten to canceled during deletion cleanup.
- Subscriber scrubbing enters every affected gateway-account scrub domain and
  then the approval payment-method domain in ascending account order before
  mutating attempts or methods, clears contacts and billing addresses, and
  never changes immutable processor-charge observations. Global lock order is
  scrub domain, approval domain, subscription aggregate, then rows; no path
  takes a payment-method domain after the aggregate.
- Stored methods and all five attempt kinds persist the optional billing
  address as one all-or-nothing value. A same-reference approval without an
  address keeps the whole stored address; never merge fields per column.
  Renewal reservation enters the approval domain before the aggregate and
  copies the selected active method's address into the attempt; admission and
  submission use only that snapshot.
- Exact-query claiming returns canonical `PaymentAttempt` values after one
  deterministic, account-scoped durable requery claim. Negative observations
  re-lock and revalidate the immutable shared request before changing status;
  provider I/O never occurs inside that transaction.
- Protected-write admission accepts only a pool-created top-level
  `EntitlementWriteTransaction`; its pending phase has no commit operation.
  Return an `AdmittedEntitlementWriteTransaction` only on success, with
  accepted paid/grant locks held through the host mutation. Await rollback for
  every completed denial or SQL error. A canceled future must retain ownership
  so dropping it queues a full rollback and cannot expose an unguarded
  continuation. Restore the temporary `lock_timeout` before returning the
  admitted value.
- Only provider-free subscriber mutations may promote pool acquisition
  timeouts or PostgreSQL's explicit retry conditions (serialization, deadlock,
  lock timeout, or statement timeout) to `StorageTemporarilyUnavailable`.
  Generic SQL and any path that may have crossed provider I/O remain `Internal`
  unless an owning workflow proves a stronger outcome.
- Host callback error wrappers keep arbitrary source values out of ordinary
  formatting and terminate `Error::source()` at the wrapper. Recover the
  original value only through the explicit consuming `into_source()` boundary.
- Preserve exact provider card-brand evidence for replay and reconciliation,
  but project it through `PaymentCardBrand` before a billing portal display or
  host event. Never copy unknown provider brand text into those projections.
- Treat each host outbox wire version as its own closed vocabulary. Do not
  delegate durable enum labels to core `as_str()` methods. On semantic-key
  conflict, compare every untouched split durable column and the structural
  JSONB payload on the same transaction connection before typed decoding.
  Decoding must reject any payload that cannot round-trip exactly.
- Keep `src/lib.rs` exports explicit. The high-level service and host
  transaction/event boundary enable the missing-rustdoc warning, and
  `scripts/check-public-api.sh` elevates that warning to an error and enforces
  the facade and all-feature workspace documentation gates.

## Common commands

- `python3 scripts/with-test-postgres.py cargo test -p syrup-rail-postgres`
- Raw `cargo test` requires `POSTGRES_TEST_ADMIN_URL` for a disposable PostgreSQL
  18 server. The external-mode harness owns isolated database leases; the
  launcher owns only the independent server it creates.
- Every fixture shares the launcher's one server, so the launcher defaults
  `RUST_TEST_THREADS` to the available CPUs, at most 32, when it is unset. Keep
  explicit thread settings within that server's 1 GiB storage and 300
  connections.
