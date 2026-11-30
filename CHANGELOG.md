# Changelog

All notable changes to the Syrup Rail crates are documented in this file.

## [0.7.0] - Unreleased

Records each payment response's address-verification (AVS) result on its
attempt, in the schema-v7 `gateway_avs_response` column. This runtime requires
schema v7. Billing decisions, replay, and processor-charge matching are
unchanged.

### Action required for hosts

- Replace any low-level call to `admit_subscription_enrollment_submission_in_transaction`,
  `admit_subscription_payment_method_replacement_in_transaction`,
  `admit_subscription_recovery_submission_in_transaction`,
  `admit_subscription_renewal_submission_in_transaction`, or
  `admit_host_charge_submission_in_transaction` (and `HostChargeSubmissionOutcome`)
  with the committing `admit_*` or top-level transaction-consuming
  `admit_*_with_transaction` functions that mint `#[must_use]` `Admitted*`
  capabilities. Do not silently drop an `Admitted*` capability if a pre-I/O
  check fails: pass it to `restore_admitted_*_before_submission`,
  `abort_admitted_subscription_renewal_before_submission`, or
  `abort_admitted_*_for_cooldown`. Also migrate calls to the deprecated
  implicit-`Disabled` wrappers (`reserve_subscription_renewal_in_transaction`,
  `admit_subscription_renewal_submission`, and
  `admit_subscription_recovery_submission`) to their explicit
  `SubscriptionPeriodExpiryPolicy` counterparts
  (`reserve_subscription_renewal_with_policy_in_transaction`,
  `admit_subscription_renewal_submission_with_policy` /
  `admit_subscription_renewal_submission_with_transaction`, and
  `admit_subscription_recovery_submission_with_policy` /
  `admit_subscription_recovery_submission_with_transaction`).
- Audit `HostChargeTargetStore::apply_transition` for
  `HostChargeTargetTransitionKind::PaymentFailed` during operator manual
  failure: `review_required_attempt_can_be_manually_failed` and
  `fail_review_required_attempt` now accept a `submitted_at IS NOT NULL`
  `HostCharge` attempt in `ReviewRequired` when it carries no gateway reference,
  no approval evidence, and no blocking `billing_processor_charges` row,
  transitioning the attempt to `Failed` (preserving `submitted_at`, so
  `host_charge_ledger_admission` continues to refuse `Release` / `Reserve` on
  that target ID) and invoking `PaymentFailed` rather than
  `ReleasedBeforeSubmission`.
- Unify operator-review host-target callbacks onto `HostChargeTargetStore`:
  `ExternalReversalHostStore`, `ExternalReversalHostStoreError`,
  `ExternalReversalHostTransitionOutcome`, `ExternalReversalHostChargeRelease`,
  `ManualAttemptFailureHostStore`, `ManualAttemptFailureHostStoreError`,
  `ManualAttemptFailureHostTransitionOutcome`, and `ManualFailureHostCharge` are
  removed. Implement `HostChargeTargetStore::lock_target` (acquiring the host
  target row lock on the supplied connection without mutating business state)
  and handle `HostChargeTargetTransitionKind::ReleasedAfterExternalReversal { kind }`
  in `HostChargeTargetStore::apply_transition`. Pass `&dyn HostChargeTargetStore`
  to `attest_external_reversal` and `fail_review_required_attempt` (or
  `&UnconfiguredHostChargeTargetStore` on subscription-only deployments), and
  handle `ExternalReversalAttestationOutcome::HostTargetTransitionSkipped` and
  `OperatorReviewError::HostChargeTarget`.
- Audit any caller of `SubscriptionEnrollmentPaymentResult::is_confirmation_pending`
  or `HostChargePaymentResult::is_confirmation_pending` that intended to detect
  only lock-free unattached approved evidence rather than all open
  confirmation-pending attempts: `is_confirmation_pending()` now matches
  `SubscriptionPaymentDecision::ConfirmationPending` /
  `HostChargePaymentDecision::ConfirmationPending` (including durable `Unknown`,
  submitted-pending, and non-parked `ReviewRequired` rows, while keeping
  unsubmitted `Prepared` reservations and `ParkedApproval` rows `false`). Use
  `has_unattached_approved_evidence()` for the narrower fallback check, and
  prefer matching `result.decision()` exhaustively.
- Deploy 0.6.0, whose startup assertion accepts v6 or v7, as the bridge to
  every serving and rollback-target host, then commit the online
  `schema/v7/upgrade_from_v6.sql` following `schema/v7/README.md` before
  0.7.0 serves billing traffic. A 0.6.0 build may run on the v7 catalog and
  remains a valid rollback target: it reads only v6 columns and neither reads
  nor updates `gateway_avs_response`.
- Replace the startup call to `assert_runtime_schema_v6_or_v7_compatible`
  with `assert_runtime_schema_v7_compatible`. In 0.7.0,
  `assert_runtime_schema_v6_or_v7_compatible` is moved behind the
  `schema-contract-test-support` feature (matching
  `assert_runtime_schema_v3_compatible`) so upgrading hosts fail at compile
  time rather than starting a 0.7.0 process against a v6 catalog.
- `syrup_rail_nmi_client::PaymentOutcomeParts` gains a public `avs_response`
  field; code that constructs the struct must set it.
- `GatewaySaleRequestParts` gains `cardholder_ip: Option<CardholderIpAddress>`
  and the raw `syrup_rail_nmi_client::SaleRequest` struct gains
  `cardholder_ip: Option<IpAddr>`. Add `cardholder_ip: None` to existing
  `SaleRequest` literals. A gateway decorator that rebuilds a sale with
  `GatewaySaleRequest::new` must carry the address across with
  `with_cardholder_ip`, or the provider receives the sale without it;
  `GatewaySaleRequest::from(parts)` keeps it. One that builds a
  `GatewaySaleRequestParts` literal must copy the incoming `cardholder_ip`, not
  `None`.

### Added

- Explicit low-level submission-authority, readiness, and cooldown primitives in
  `syrup-rail-postgres`: `#[must_use]` on all five `Admitted*` capabilities and
  `*AdmissionOutcome` enums (`reservation()` accessors added); top-level
  transaction-consuming `admit_subscription_enrollment_submission_with_transaction`,
  `admit_subscription_payment_method_replacement_with_transaction`,
  `admit_subscription_renewal_submission_with_transaction`, and
  `admit_host_charge_submission_with_transaction`; explicit expiry-policy
  `reserve_subscription_renewal_with_policy_in_transaction`,
  `admit_subscription_renewal_submission_with_policy`, and
  `admit_subscription_recovery_submission_with_policy`; pre-I/O capability
  restoration/abort functions
  (`restore_admitted_subscription_enrollment_before_submission`,
  `restore_admitted_subscription_recovery_before_submission`,
  `restore_admitted_subscription_payment_method_replacement_before_submission`,
  `restore_admitted_host_charge_before_submission`, and
  `abort_admitted_subscription_renewal_before_submission`); and unified
  cooldown/readiness helpers (`GatewayCooldownError`,
  `PreparedAttemptReadinessResolution`, `SubscriptionReadinessResolution`,
  `HostChargeReadinessResolution`, `check_gateway_mutation_cooldown`,
  `record_gateway_provider_rate_limit_cooldown`,
  `resolve_subscription_enrollment_readiness_failure`,
  `resolve_subscription_payment_method_replacement_readiness_failure`,
  `resolve_subscription_renewal_readiness_failure`,
  `resolve_host_charge_readiness_failure`,
  `resolve_*_cooldown_before_submission`, and `abort_admitted_*_for_cooldown`).
- `HostChargeTargetLock`, `HostChargeTargetStore::lock_target`,
  `UnconfiguredHostChargeTargetStore`, `ExternalReversalKind::payment_reversal_kind`,
  and `ExternalReversalAttestationOutcome::HostTargetTransitionSkipped`.
  `attest_external_reversal`, `fail_review_required_attempt`, and gateway
  lifecycle full-reversal reconciliation now acquire `lock_target` before
  canonical attempt/charge locks (preserving the `target -> attempt -> charge`
  lock order), pass `attempt_id`-fenced `HostChargeTargetTransition` values
  (`ReleasedAfterExternalReversal`, `ReleasedBeforeSubmission`, `PaymentFailed`),
  and roll back canonical ledger mutations when a target refuses the transition.
- Explicit payment-outcome and attempt-lifecycle state enums in `syrup-rail`:
  `PaymentResolutionCategory` (`PaymentResolutionCode::category`),
  `PaymentAttemptPhase` (`PaymentAttemptState::phase` / `PaymentAttempt::phase`),
  `PaymentAttemptReplayDisposition` (`PaymentAttemptState::replay_disposition` /
  `PaymentAttempt::replay_disposition`), `SubscriptionPaymentDecision`
  (`SubscriptionEnrollmentPaymentResult::decision`),
  `HostChargePaymentDecision` (`HostChargePaymentResult::decision`), and
  `has_unattached_approved_evidence` on both payment-result types.
- `GatewayAvsResponse`, a provider AVS result code: exactly one ASCII letter or
  digit, case preserved. Any other value parses to `None` and is never
  shortened into a code. Ordinary `Debug` and `Display` formatting are
  value-free; read the validated code explicitly via `as_char()` or `as_str()`.
- `ProcessorEvidence::with_avs_response`, `ProcessorEvidence::avs_response`,
  and `GatewayPaymentOutcome::avs_response`.
  The value is a diagnostic: the stored exact-replay and processor-charge
  checks compare named columns that exclude it, and processor charges do not
  store it, so evidence recorded by 0.6.0 without an AVS result still matches
  the same response replayed by 0.7.0.
- The NMI client carries the AVS result of classic transaction API responses
  (`avsresponse` / `avs_response`, including sales and payment-method
  validation), v5 JSON sale responses (`avs_response` / `avsresponse`), and
  exact query API responses (`avs_response`) as
  `PaymentOutcomeParts::avs_response`, unvalidated. The NMI adapter attaches it
  to the outcome's evidence through `GatewayAvsResponse::parse`, so an
  unrecognized value records no result and never changes the payment status.
- Add the opt-in cardholder network address. `CardholderIpAddress` wraps an
  `IpAddr` (an IPv4-mapped IPv6 address is stored as IPv4) and never prints
  it. A host sets it with `SubscriptionPaymentContext::with_cardholder_ip`.
  `SubscriptionPaymentContext::token_sale_request` builds the token sale the
  customer submits, and the PostgreSQL enrollment and recovery workflows now
  use it, so both forward the address through
  `GatewaySaleRequest::with_cardholder_ip`.
  It is request-scoped like the payment token: never persisted, absent from the
  reservation and from replay equality (a retry may carry another address or
  none; one that resumes a prepared attempt sends its own address, and one of a
  submitted sale returns the recorded result and sends nothing; provider text
  that repeats it is stored as provider text, though card-number redaction may
  remove some or all of it), and never an input to a payment or entitlement
  decision by Syrup Rail, though a merchant account's own IP rules may act on
  it. Renewals, payment-method replacement and host charges do not send one. No
  schema changes.
- The NMI adapter forwards the address only for customer-initiated intents,
  dropping it from a `RecurringStoredCredential` sale whatever the request
  holds. The raw client sends it as the Classic `ipaddress` field ("IP address
  of cardholder", documented format `xxx.xxx.xxx.xxx`), in dotted IPv4 or
  compressed IPv6 form, and keeps it off the `Debug` allowlist. NMI's Classic
  reference documents no IPv6 form, but its sandbox approved sales with IPv6
  and recorded it as sent. The gateway does not validate the field, what a
  processor does with it is unverified, and for a sale without the field the
  sandbox recorded the submitting server's address. The v5 sale sends none. The
  host remains responsible for whose address it is and for disclosing that it
  is shared with the processor.

### Changed

- `EnrollSubscription`, `RecoverSubscriptionPayment`, and
  `ReplaceSubscriptionPaymentMethod` print their shared context as a nested
  `context` in `Debug` output, which shows whether a cardholder address is
  attached and never the address.
- Every attempt transition that records provider evidence writes
  `gateway_avs_response` with the rest of that response's evidence, and attempt
  reads return it. Reconciled approved and non-approved transitions keep the
  stored AVS result when the reconciling observation has none, and a manual
  failure keeps the attempt's result. A stored value that is not an AVS code
  reads as no result rather than failing the attempt. Attempt reads name every
  schema-v7 column.
- Administrator transaction diagnostics share `GatewayAvsResponse`'s rule.
- Update the locked `url` to 2.5.9 (and `form_urlencoded` to 1.2.3) for
  RUSTSEC-2026-0592, a stack overflow in `Url::origin()` on nested `blob:` URLs.
  Endpoint validation admits only HTTP(S) URLs, so this crate set never reached
  it.

## [0.6.0] - Unreleased

Breaking SQLx upgrade from the IdentityPro-consumed 0.5.5 revision
`3a7756d1bcb6f7e1c8812b4ea0c46a210ebb413a`. Existing billing behavior and every
schema-v6 artifact are preserved; schema v7 adds an unwritten attempt AVS
result column, and dynamic statement descriptors are opt-in.
This release does not include the separate unfinished features on the
historically named `dev/0.6.0` branch.

### Action required for hosts

- Upgrade all four Syrup Rail crates together to 0.6.0 and use Rust 1.94 or
  later. Public PostgreSQL pools, connections, transactions, errors, and host
  trait implementations now use SQLx 0.9.0 types; SQLx 0.8 types are incompatible.
- Upgrade host SQLx dependencies and SQLx CLI to 0.9.0, adapt host queries to
  its query-string API, and regenerate host query metadata with that CLI.
- Replace the startup call to `assert_runtime_schema_v6_compatible` with
  `assert_runtime_schema_v6_or_v7_compatible` and deploy that build before any
  build applies the online v7 upgrade, so it remains a valid rollback target.
  No database migration is required for a host already consuming 0.5.5 on
  schema v6 to deploy 0.6.0; the exact v6 assertion rejects a v7 catalog.
- `GatewaySaleRequest::into_parts` now returns `GatewaySaleRequestParts`
  instead of a tuple. A gateway decorator that rebuilds the request it
  forwards must carry `descriptor` across with `with_descriptor`, or the
  provider prints the account's static descriptor for that sale.
- `GatewaySaleIntent::RecurringStoredCredential` gains
  `first_charge_after_paid_trial: bool`. Code that constructs or exhaustively
  destructures the variant must name it; the NMI adapter ignores it on the
  wire because the descriptor policy has already consumed it.
- The raw `syrup_rail_nmi_client::SaleRequest` struct gains
  `descriptor: Option<StatementDescriptor>`; add `descriptor: None` to
  existing literals.
- `classify_past_due_access` now takes `Option<DateTime<Utc>>` for the next
  payment attempt instead of a boolean. Pass the scheduled timestamp directly
  (use `.copied()` for `Subscription::next_payment_attempt_at()`).
- `BillingDeletionBlockers::new` now accepts an iterator of
  `BillingDeletionBlocker::{ActiveSubscription, UnresolvedPayment}` instead
  of two booleans. Pass `[]` for no blockers; construction is no longer `const`.

### Changed

- `GatewayTransactionDiagnosticsObservation::with_avs_response` retains only a
  single ASCII letter or digit, matching schema v7's `varchar(1)` AVS column.
  Any other value, which the generic 64-byte diagnostic code bound used to
  admit, is omitted and marks the observation partial.

- Replace boolean function parameters with named policies, existing evidence,
  and fixture builders throughout the workspace. Enforce zero boolean function
  parameters through workspace Clippy settings; defer function-length and
  cognitive-complexity limits until existing workflows meet them.
- Pin SQLx and SQLx CLI to 0.9.0, declare the shared Rust 1.94 minimum, and
  update CI and release checks to exercise that toolchain.
- Adapt assembled queries to SQLx's explicit SQL-safety boundary while
  retaining bound values, SQL statements, and transaction behavior.
- Preserve recovery's top-level transaction requirement through the exactly
  pinned SQLx core transaction-depth API.
- Regenerate PostgreSQL query metadata against schema v7.
- Name schema-v6 attempt columns explicitly in `claim_exact_reconciliation_attempts`
  instead of returning `attempts.*`, so statements cached on pooled connections
  keep working across the online schema-v7 column addition.
- Fingerprint canonical PostgreSQL functions from their MVCC-visible `pg_proc`
  tuples rather than `pg_get_functiondef(oid)` so a `REPEATABLE READ` startup
  snapshot spanning an online function replacement stays consistent; every
  pinned catalog fingerprint constant updates from that calculation change.
- Update locked `ctutils`, `quinn-proto`, `rustls`, `rustls-webpki`, `tokio`, and
  `webpki-roots` to compatible patched versions required by the release audit.
  SQLx 0.9 also removes the previously excepted optional `rsa` dependency.
- Ignore only the informational `RUSTSEC-2026-0543` notice that `chrono` is
  unmaintained. `chrono` is reachable and part of the public API, so replacing
  it needs its own breaking release; every other `chrono` advisory stays
  denied. See `docs/security/dependency-advisories.md`.
- Require roxmltree 0.21.2 or later within the compatible 0.21 line. Its
  iterative XML parser prevents deeply nested, byte-bounded responses from
  exhausting the stack before structural validation.
- Use the test harness's external-server mode, removing Testcontainers,
  `astral-tokio-tar`, and `rustix` from the dependency graph and lockfile.
- Guard the `RUSTSEC-2026-0459` exception: `libsqlite3-sys` must have exactly
  one locked version, 0.30.1, and be absent from the complete workspace,
  all-feature, all-target dependency graph. Changed or mixed locked versions,
  reachability, and graph-resolution failures stop the check before audit.
- Run local and CI test/SQLx gates through the Python 3
  `scripts/with-test-postgres.py` launcher. It creates a disposable PostgreSQL
  18 Docker container unless `POSTGRES_TEST_ADMIN_URL` supplies an external
  test server; cleanup removes only the container the launcher owns. Raw
  database tests require this launcher or an explicit external test URL. An
  uncached image is pulled first under a separate 10 minute budget, so a cold
  Docker cache does not consume the 60 second server startup budget. Because
  every fixture shares the owned server, an unset `RUST_TEST_THREADS` defaults
  to the available CPUs, at most 32; explicit thread settings take precedence.

- `Client::query_transaction` now keeps a failed transaction's decline reason.
  NMI's Query API reports `response_code` and `response_text` on the original
  sale `<action>`, not on the transaction, so a renewal decline that was first
  resolved by reconciliation (after a lost sale response) had no response code
  and `nmi_renewal_decline_retry_advice` followed the schedule on codes such as
  261 and 264. The exact query now attaches the code and text of the
  transaction's single failed `sale` action when the transaction-level fields
  already prove a decline or determinate failure and carry no response
  evidence of their own. An order-ID-bound failure keeps the reason even when
  its transaction or vault ID is missing or contradictory; that identity stays
  quarantined. The action never decides the payment status; approved and
  indeterminate outcomes, and their stored evidence, are unchanged. A missing,
  repeated, nested, non-sale, successful, or conflicting action, one with more
  than one `response_code` or with disagreeing `response_text` values, or one
  whose code is not itself a determinate decline or failure, attaches nothing.
  A single empty or malformed action `response_text` is dropped without losing
  the code.

### Added

- Add schema v7 (`schema/v7/install.sql`, online `schema/v7/upgrade_from_v6.sql`),
  appending the nullable `varchar(1)`
  `billing_payment_attempts.gateway_avs_response` column and replacing
  `billing_host_charge_ledger_admission` so `submit` admission also requires a
  pending host-charge attempt to have no AVS result. No row,
  constraint, index, trigger, or view changes; this release does not write the
  column yet.
- Add `assert_runtime_schema_v6_or_v7_compatible`, accepting exactly the v6 or
  v7 catalog, and `assert_runtime_schema_v7_compatible`, accepting exactly v7.
- Add provider retry advice for automatic-renewal failures.
  `RenewalDeclineRetryAdvice` (`FollowSchedule`, `StopAutomaticRetries`,
  `RetryNoEarlierThan`) and `advised_renewal_failure_disposition` apply it to
  the snapshotted dunning schedule: advice can end automatic dunning at the
  current failure under the snapshotted exhaustion policy, or postpone a
  scheduled retry, but never adds an attempt, moves one earlier, or changes
  access policy. `renewal_failure_disposition` is unchanged.
- Add `BillingTransactionCoordinator::renewal_decline_retry_advice`. The
  PostgreSQL foreground, reconciled, and operator-reviewed renewal-failure
  paths pass it the gateway account's provider key and the attempt's durable
  processor evidence. The default follows the schedule, so hosts that do not
  override it keep the historical behavior. Earlier failures of the period
  are still admitted by the schedule alone, so history written before a host
  enabled advice remains valid. `fail_review_required_renewal_for_retry`
  makes a retry due immediately only when the advice follows the schedule;
  stop advice ends dunning, and any `RetryNoEarlierThan` advice keeps its
  advised retry time (the floor or a later scheduled step). No schema change.
- Add `syrup_rail_nmi::nmi_renewal_decline_retry_advice` and
  `NMI_RETRY_IN_A_FEW_DAYS_DELAY`. NMI codes 220-224 (invalid or expired card
  data), 250-252 (pick up, lost, stolen), 261-262 (stop recurring), and 263
  (updated cardholder data available) stop automatic retries; 264 ("retry in a
  few days", no published delay) waits at least three days. Every other or
  missing code follows the schedule, including 253 ("fraudulent card", which
  NMI also returns for the issuer's retryable "suspected fraud" response) and
  461 ("unsupported card type", a processor rejection for the merchant
  account).
- Add `StatementDescriptor` (merchant name of at most 25 printable-ASCII
  bytes, optional phone of at most 20 bytes of digits, spaces, `+`, `-`, `(`,
  `)` or `.`, optional URL of at most 40 bytes without whitespace) and
  `StatementDescriptorError`, with the `MAX_STATEMENT_DESCRIPTOR_*_BYTES`
  constants. These are transport bounds; the card networks print the name in
  a 25- or 22-character field that the acquirer's fixed prefix shares and the
  phone or URL in a 13-character field, so hosts take the exact strings from
  their acquirer. Local validation never proves the provider, acquirer or
  processor honors a dynamic descriptor.
- Add `StatementDescriptorPolicy`: a default descriptor plus an optional
  override for the first recurring charge after a paid trial, selected by
  `descriptor_for(&GatewaySaleIntent)`.
- Add `ResolvedGateway::with_statement_descriptors` and
  `statement_descriptors`. `ResolvedGateway::sale` fills a sale's descriptor
  from the policy by intent when the request carries none, so every
  enrollment, recovery, renewal and host-charge submission through
  `syrup-rail-postgres` is covered without changing their commands.
- Add `GatewaySaleRequest::with_descriptor`, `descriptor`, and
  `GatewaySaleRequestParts` (also convertible back with `From`).
- The PostgreSQL renewal workflow reads the subscription's phase under the
  final-admission lock and sets `first_charge_after_paid_trial` when it is
  still `paid_trial`, which covers the first post-trial charge and every
  dunning retry of it; `AdmittedSubscriptionRenewal::first_charge_after_paid_trial`
  exposes the value. Immediate-recurring subscriptions never set it.
- The NMI adapter maps the descriptor onto the Classic `descriptor`,
  `descriptor_phone` and `descriptor_url` sale fields. The raw client trims
  them, omits blank optional fields, applies the same local bounds before
  network I/O, keeps them on the `Debug` allowlist as merchant configuration,
  and never sends them on the v5 one-time sale. NMI forwards the fields only
  on supported processors and an accepted sale does not prove the descriptor
  printed; confirm acquirer support against a real statement before relying on
  it.
- Add `Client::query_transaction_receipt` and the opt-in
  `Client::query_transaction_receipt_evidence`, with `TransactionReceiptQuery`,
  `TransactionReceipt`, `TransactionReceiptParts`, `TransactionReceiptLookup`,
  and `ReceiptConflictField`. Both selectors must bind exactly one transaction.
  The evidence API distinguishes `Found`, `NotFound`, `BoundConflict` for valid
  normalized contradictions, and `Incomplete` for individually trustworthy
  partial facts. Hosts may compare incomplete facts with recorded payment
  evidence but must never use them to complete a receipt. Evidence action
  types are validated by shape after gateway spelling normalization, not
  against a list of known actions: an unrecognized type is returned normalized
  and never blocks the original payment, so hosts must select the action types
  they recognize and ignore the rest. Equivalent spellings of the transaction
  `condition` agree; a real `condition` disagreement yields `Incomplete`, never
  a conflict. The strict receipt
  method retains its duplicate/error behavior; financial and report parsing
  remain unchanged. Hosts still validate the original successful action,
  amount, currency, and date before issuing a receipt.

## [0.5.5] - Unreleased

Schema-v6 release on the 0.5.x line. Like 0.5.4 it is not a drop-in patch:
hosts must complete a stopped-writer schema cutover and adapt to the source
breaks below. Every new behavior is opt-in, so existing code paths behave as
in 0.5.4 until a host enables the billing-period expiry policy or calls a new
operation. The release manager dates this heading when the release is tagged.

### Action required for hosts

- Apply the schema-v6 cutover before starting 0.5.5. Existing schema-v5 hosts
  stop every billing writer, commit `schema/v6/upgrade_from_v5.sql` in one
  transaction, and start 0.5.5 only after the new
  `assert_runtime_schema_v6_compatible` passes; new hosts install
  `schema/v6/install.sql`. Rehearse the constraint-validation scans of
  `billing_payment_attempts` and `billing_external_reversal_attestations` on a
  production-sized copy first. 0.5.4 binaries fail their v5 startup assertion
  after the upgrade commits, and recovery after commit is roll-forward only.
  See `crates/syrup-rail-postgres/schema/v6/README.md`.
- `BillingEvent` gains `SubscriptionPeriodExpired` and `BillingEventKey` gains
  its key. Exhaustive host event mappers must choose a durable representation.
- `PaymentResolutionCode` gains `SubscriptionPeriodExpiredBeforeCharge` and
  `SubscriptionApprovedPeriodExpired`; `SubscriptionRenewalReservationRejection`,
  `SubscriptionRenewalSubmissionRejection`, and
  `SubscriptionRecoverySubmissionRejection` gain `BillingPeriodExpired`.
  Exhaustive matches must handle them.

### Added

- Add schema v6 (`schema/v6/install.sql`, `schema/v6/upgrade_from_v5.sql`),
  which only widens the attempt resolution-code list and the external-reversal
  prior-resolution list, plus `assert_runtime_schema_v6_compatible`.
  `assert_runtime_schema_v5_compatible` remains for confirming the pre-cutover
  state.
- Add `SubscriptionPeriodExpiryPolicy`, selected by the host through the new
  defaulted `BillingTransactionCoordinator::subscription_period_expiry_policy`.
  Under `RejectExpiredPeriods`, every initial, renewal, and recovery approval,
  foreground or reconciled, parks an approval whose period ended at or before
  the database clock for external reversal with the typed
  `subscription_approved_period_expired` code instead of applying it; the
  service's renewal and recovery final admission reject an expired period
  before provider I/O; and `renew` retires an expired due period instead of
  selling it. A parked attempt is never applied afterwards, whatever the
  policy, a later non-approved observation never resolves it, and exact
  reconciliation no longer claims it. The storage-failure compensation path,
  the attempt-locked evidence-only fallback, and a late approval of a terminal
  initial attempt apply the same typed disposition.
- Add `admit_subscription_recovery_submission_with_transaction`, which runs
  recovery final admission on a caller-owned top-level transaction, commits
  it, and only then returns one-shot submission authority; a nested
  transaction is rejected. The pool wrapper delegates to it with the policy
  disabled.
- Add `resolve_subscription_recovery_readiness_failure` and
  `SubscriptionRecoveryReadinessResolution` so a host that reserves and admits
  a recovery itself records a failed `verify_gateway_account_mode` with the
  same policy as `SubscriptionBillingService::recover`: a transient outage
  keeps the prepared attempt, a rate limit records the provider cooldown and
  resolves the attempt, and any other failure resolves it terminally.
- Add `retire_expired_subscription_period_in_transaction`,
  `SubscriptionBillingService::retire_expired_period`,
  `RetireExpiredSubscriptionPeriod`, and `SubscriptionPeriodRetirementOutcome`
  to retire one exact obsolete due period as terminal `unpaid` once no payment
  outcome or charge for the subscription is unresolved, rejecting the period's
  remaining unsubmitted authority and emitting `SubscriptionPeriodExpired`.
- Add `change_subscription_past_due_access_in_transaction`,
  `ChangeSubscriptionPastDueAccess`, and
  `SubscriptionPastDueAccessChangeOutcome` to move an existing active or
  past-due subscription to another persisted past-due access policy.
- Add `SubscriptionPeriodExpiryError` and the non-exhaustive
  `SubscriptionBillingServiceError::PeriodExpiry` variant.
- `attest_external_reversal` records `subscription_approved_period_expired` as
  the prior resolution for a charge parked by the expiry policy.

### Fixed

- Treat a verified external reversal of a renewal or recovery charge as stable
  terminal history. Exact reconciliation no longer reclaims the reversed
  attempt as a recent terminal attempt, and a later observation of the
  original approval no longer fails while trying to move the reversed charge
  back to review or reopens a terminal initial attempt.

## [0.5.4] - Unreleased

Schema-v5 release on the 0.5.x line. It is not a drop-in patch: hosts must
complete a stopped-writer schema cutover and adapt to the source breaks below.
The release manager dates this heading when the release is tagged.

### Action required for hosts

- Apply the schema-v5 cutover before starting 0.5.4. Existing schema-v4 hosts
  stop every billing writer, commit `schema/v5/upgrade_from_v4.sql` in one
  transaction, and start 0.5.4 only after the new
  `assert_runtime_schema_v5_compatible` passes; new hosts install
  `schema/v5/install.sql`. Rehearse the constraint-validation scan on a
  production-sized copy first. Old v4 binaries must not restart after the
  upgrade commits, and recovery after commit is roll-forward only. See
  `crates/syrup-rail-postgres/schema/v5/README.md`.
- `BillingContact::into_parts` returns the new `BillingContactParts` struct
  (first name, last name, email and billing address) instead of a three-field
  tuple, so callers that rebuild a contact must decide how to handle the
  address.
- The raw `syrup_rail_nmi_client::BillingContact` struct gains a public
  `address: Option<BillingAddress>` field. Existing struct literals must add
  `address: None` to keep sending no address.
- Pre-validate addresses to the NMI adapter's local rules before reserving a
  payment. A core-valid address that the adapter rejects fails before
  submission after the attempt is reserved, and a corrected retry needs a new
  idempotency key.
- Take the host subject lock before `scrub_subscriber_billing_data`, as the
  coordinator contract already requires; the scrub now also enters the
  payment-method approval domain before it changes any row.

### Fixed

- Submit merchant-initiated saved-card renewals through NMI Classic, preserving
  stored-credential metadata, processor duplicate checking, and the original
  transaction reference. Preserve the submitted vault ID when an approval omits
  its echo. No automatic fallback or resubmission is introduced.
- Measure a merchant-initiated renewal's encoded request size as the Classic
  form it is sent as, rather than as v5 JSON, before any network I/O.
- Make subscriber billing scrubs exclusive with payment-method approvals and
  renewal reservations. The scrub previously used only its own lock domain, so
  a concurrent approval could restore contact data mid-scrub.

### Added

- Add schema v5 (`schema/v5/install.sql`, `schema/v5/upgrade_from_v4.sql`)
  with six nullable billing-address columns and validated all-or-nothing
  address constraints on stored methods and payment attempts, plus
  `assert_runtime_schema_v5_compatible`. `assert_runtime_schema_v4_compatible`
  remains for confirming the pre-cutover state. Historical rows keep NULL
  addresses.
- Add the provider-neutral `BillingAddress` value (required first line and
  two-letter country; optional second line, city, region and postal code),
  `BillingContact::with_address`, `BillingContact::from_address` for an
  address-only contact, and `BillingContact::address`. Addresses are trimmed,
  limited to 255 bytes per field, free of control characters, and redacted from
  ordinary formatting. `BillingContactSnapshot` records the address and compares
  it structurally for exact replay; attempt fingerprints are unchanged.
- Persist the address on all five attempt kinds and on approved stored
  methods. A same-reference approval without an address keeps the whole stored
  address, and a new card never inherits another card's address. A same-key
  retry with a different address, including an address added to a historical
  addressless attempt, is an idempotency conflict before provider I/O.
- Snapshot the current method's address when a renewal is reserved
  (`SubscriptionRenewalLockedTerms::with_billing_address`) and send only that
  snapshot as an address-only contact at submission. Addressless renewals keep
  their previous provider request.
- Send billing addresses to NMI on Classic sales (enrollment, recovery and
  merchant renewal), Classic validate (payment-method replacement) and v5 sales
  (host charges). The raw client rejects addresses outside its conservative
  local rules before network I/O: 100-byte address lines, a 50-byte city, a
  two-character state, a 20-byte ZIP of letters, digits, spaces and hyphens,
  and an uppercase two-letter country. Requests without an address keep their
  previous wire fields. Local validation does not prove that NMI or the
  processor accepts the address or the payment.
- Add read-only payment diagnostics. `payment_attempt_diagnostic_eligibility`
  reports, without provider I/O, which owned subscription attempts can be
  diagnosed, and `query_payment_attempt_diagnostics` makes one exact provider
  query by the recorded transaction ID to return the original action's gateway
  and processor response codes and text, AVS and CSC results, with typed,
  stably spelled outcomes for ineligible, missing, unsupported, throttled,
  timed-out, changed, and unavailable results. They never write payment,
  contact, or subscription state; a rate-limited query extends the shared
  provider cooldown, which pauses renewals and enrollments for that provider,
  so hosts must bound diagnostic volume and must not diagnose scrubbed
  subscribers.
- Add `PaymentGateway::query_transaction_diagnostics` with a default that
  returns `Unsupported` without I/O, a `ResolvedGateway` passthrough, the
  provider-neutral `GatewayTransactionDiagnostics*` types, and the NMI
  implementation (`Client::query_transaction_diagnostics`), which selects
  exactly one original sale or validate action by type and amount and treats
  ambiguous, mismatched, or settlement-only responses as unavailable. Gateway
  decorators must forward the new method.
- Add `Client::with_customer_receipts_disabled` to explicitly send
  `customer_receipt=false` on every Classic payment and v5 sale, including
  existing-vault renewals.
- Add `fail_review_required_renewal_for_retry` for host-authorized incident
  recovery after a fresh exact provider query finds no transaction. The operation
  atomically closes an eligible reviewed renewal and accelerates only its next
  permitted dunning retry. Replays, linked processor evidence, cancellations,
  terminal subscriptions and exhausted policies cannot reopen another retry.
  Schema v4 and ordinary manual-failure behavior remain unchanged.

## [0.5.3] - 2026-09-08

### Fixed

- Restore missing NMI card brand, last four digits, and expiry through a dedicated
  metadata query while preserving 0.5.2 financial descriptor normalization and
  immutable replay equality. Retained approvals can reconcile before missing
  display fields are filled.
- Treat Classic `cc_type` and `cc_exp` fields on HTTP-error mutation responses as
  possible payment-processing evidence, preventing an unsafe same-key retry.

### Added

- Add `PaymentGateway::query_payment_method_metadata` with a default
  implementation for existing providers and a metadata-only result type. NMI
  overrides it to enrich display independently of financial sale/query evidence,
  reusing exact-selector validation and bounded query transport.

- Add `refresh_payment_method_metadata` and its subscription-service entrypoint
  to fill missing saved-card display from one bounded read-only exact query.
  Hosts can call it after approval or for explicit repair of existing approved
  methods. Refresh preserves financial evidence and good display fields and
  rejects stale responses after replacement or scrubbing. It retains provider
  brand evidence for consistent portal display, allows missing optional vault
  references, honors shared gateway cooldowns, and distinguishes absent
  transactions from candidates changed during the query. Methods shared across
  plans remain repairable using their latest approval. Schema v4 is unchanged.
  Initial database reads and write revalidation use bounded lock and statement
  waits; database connections are released before the provider query.

Hosts must invoke refresh to populate missing display metadata; upgrading alone
does not backfill saved methods. Gateway decorators must forward the metadata
query to retain provider-specific enrichment.

## [0.5.2] - 2026-09-04

### Fixed

- Serialize lifecycle-quarantine alert claims per gateway account so concurrent
  claimants cannot both emit an operator alert within one cadence window.
  Contending same-account callers now return `None` without waiting, while
  claims for different accounts remain independent.

## [0.5.1] - 2026-09-02

### Added

- Expose call-scoped payment-result diagnostics through
  `observation_diagnostics()` and the corresponding `with_` and `into_parts_`
  methods. The name distinguishes the latest gateway observation from the
  authoritative durable attempt status it annotates.

### Fixed

- Treat a blank or JSON `null` foreground transaction identifier like an omitted
  identifier for every non-approved NMI decision. Declines remain `Declined`;
  response codes `300`, `410`, `411`, `460`, and `461` remain `Failed`; and
  processor-error codes `400`, `440`, and `441`, communication-error codes `420`
  and `421`, and otherwise unresolved generic provider errors remain `Unknown`
  because NMI does not guarantee that they had no financial effect. Approved
  responses still fail closed through the public operation's required-identity check,
  while any independently valid customer-vault identifier remains available as
  reconciliation evidence and cannot be refined into approved evidence.
  Conflicting identity aliases clear the identity bundle while preserving an
  otherwise determinate decline or failure. Exact-query XML still rejects
  multiple records and binds every selector supplied by the caller; an
  order-only result may retain a coherent non-approved decision after its
  matching order ID is bound, while an unusable response transaction ID remains
  quarantined and diagnosed. The exact-query parser distinguishes a genuinely
  absent transaction ID from a present but invalid ID before identity-bundle
  quarantine, so it does not mislabel rejected evidence as missing.
- Preserve every payload-free NMI payment anomaly across the provider-neutral
  gateway boundary. Missing, malformed, conflicting, and unrecognized decision
  or identifier evidence—including values rejected by stricter provider-neutral
  identifier admission—no longer disappears before host policy can inspect
  `GatewayPaymentOutcome::diagnostics()`. A missing identity may leave its valid
  sibling available for reconciliation, but an invalid, conflicting, or
  adapter-rejected identity quarantines the complete NMI identity bundle so a
  parseable sibling cannot later become authoritative. Identity quarantine does
  not erase an otherwise determinate decline or failure.
  Every reconciled payment workflow now compares observed identities with the
  current durable attempt under its canonical application lock. Conflicts keep
  the attempt unresolved without overwriting its forensic identity bundle;
  conflicting approvals are retained in the processor-charge ledger as
  reconciliation-required observations instead of mutating subscription or
  host-target state. Approvals never restore a missing or quarantined identity
  from older evidence. Compatible non-approved observations may retain a
  durable identity, but their decision and descriptor bundles come entirely
  from the current observation so evidence from separate responses cannot
  synthesize approval. When an unanchored partial identity must be discarded
  to preserve that bundle boundary, the result reports the rejected field as a
  typed observation conflict instead of silently losing it.
  Already-terminal attempts compare the raw observation rather than a
  backfilled replay and report identity conflicts without rewriting the durable
  winner; a conflicting late approval is recorded for external reversal, and
  replaying an older reconciliation-required charge after the attempt becomes
  approved promotes it into that reversal queue.
  A contradictory payment-method reference for the same known processor
  transaction is reported as observation metadata conflict without rewriting
  or reclassifying an already-applied charge. For an unresolved attempt, the
  approval still enters the charge ledger; an existing immutable charge with
  contradictory metadata fails visibly rather than making the approval
  disappear. Late approvals after a durable decline or failure carry those
  identity-conflict diagnostics through the existing reversal-retention path.
  Late-approval parking preserves any established attempt observation instead
  of replacing it with sparse or conflicting identity fields, while retaining
  the raw approval in the charge ledger. Reconciled approvals use the same transaction-local
  charge-observation and parking core as foreground approvals, and exhausted
  host-coordinator retries fall back to the same locked pool-backed
  reconciliation policy instead of losing or blindly writing the latest
  approval; that fallback cannot demote an already applied charge into the
  external-reversal queue.
  Diagnostics are deduplicated in a canonical order and have set semantics;
  route with `has_diagnostic()` rather than assigning meaning to sequence.
- Make payment certainty a monotonic invariant of `GatewayPaymentOutcome`:
  malformed, conflicting, unrecognized, missing, indeterminate, unmapped, or
  processor-duplicate decision diagnostics force `Unknown` from any reported
  status. Replacing diagnostics cannot restore an earlier terminal status.
  Identity diagnostics remain field-usability facts and now quarantine their
  corresponding fields on `GatewayPaymentOutcome`, so workflow-specific
  identity requirements cannot accidentally apply diagnosed evidence. A
  missing identity leaves an approval visible for workflow-specific parking;
  an invalid or conflicting identity makes an approval `Unknown`. Neither kind
  converts an explicit decline or failure into reconciliation work.
- Preserve generic provider-error provenance when malformed or conflicting
  sibling evidence prevents a reported failure from winning the complete NMI
  decision reduction.
- Pin the four coordinated Syrup Rail crates to the exact same internal release
  version. Payment-diagnostic fallback is deliberately conservative, so Cargo
  must not silently combine different patch-level policy vocabularies. The
  release preflight verifies the exact `=VERSION` requirements.

### Deprecated

- Deprecate the 0.5.0 payment-result `gateway_diagnostics()` names in favor of
  their observation-specific replacements. The compatibility methods continue
  to forward without changing behavior.

### Action required for hosts

- Remove host-side parsing or reclassification of NMI response strings when
  upgrading. Use `GatewayPaymentOutcome::status()` as the authoritative
  decision and typed `GatewayPaymentDiagnostic` values for anomaly routing.
  The diagnostic enum remains non-exhaustive; retain a wildcard match arm.
- Audit custom `Gateway` adapters that call `with_diagnostics()`. Decision-
  certainty and processor-duplicate diagnostics now make `Approved`,
  `Declined`, or `Failed` effectively `Unknown`, and that downgrade is sticky.
  Identity diagnostics do not reclassify determinate non-approved decisions.
  They remove the corresponding unusable identity from the returned outcome;
  retain raw provider evidence only at the adapter's protected diagnostic
  boundary, not as application authority.
  Route exclusively on the returned `status()` rather than a status captured
  before diagnostics were attached.
- Expect processor-error codes `400`, `440`, and `441` plus otherwise unresolved
  generic provider errors to enter exact reconciliation instead of terminal
  failure handling. NMI does not document an empty exact-query result as final,
  so a stale empty result remains operator review for sales and renewal/dunning
  attempts rather than consuming a determinate failure.
- Monitor the age and volume of `attempt_review_page` results and drain them
  through the privileged operator workflow. Syrup Rail exposes bounded review
  and resolution primitives, but the host owns scheduling, alerting, operator
  authorization, and presentation. After the operator has independently
  established that an attempt with no gateway reference and no approval
  evidence had no financial effect, use `fail_review_required_attempt`; rows
  carrying a gateway reference or approval evidence deliberately remain open
  for stronger reconciliation or reversal evidence.

## [0.5.0] - 2026-08-28

### Fixed

- Remove the global `dup_seconds=0` hardcode from NMI sale encoders. The new
  `ClientFactory::client_with_duplicate_check` constructor requires each
  account client to choose `ProcessorConfigured` or a validated positive
  `Window` explicitly. Zero is not a valid window and is no longer modeled or
  sent by any constructor.
- Keep payment certainty order-independent when NMI repeats numerically
  equivalent decision fields. Only exact textual canonical response code `301`
  proves a pre-processing rate limit; whitespace, numeric JSON, contradictory
  non-2xx payment evidence, unproven HTTP 400 envelopes, and the undocumented
  v5 HTTP 422 status remain indeterminate. Classic query/report HTTP 422 keeps
  its permanent invalid-request classification. Unknown, malformed,
  conflicting, noncanonical, or outer-status-mismatched `status` fields also
  remain indeterminate, while generic canonical HTTP metadata does not
  masquerade as payment evidence. Form-encoded evidence returned from a v5
  endpoint, unknown or extended JSON error objects, and non-empty top-level JSON
  arrays also fail closed. The pre-processing `301` proof accepts only NMI's
  closed documented field set. Equivalent duplicate fields retain a
  deterministic provider-observed spelling rather than a synthetic token.
- Preserve provider-neutral gateway diagnostics on foreground subscription and
  host-charge payment results. The exact response code remains durable;
  foreground diagnostics are not separately persisted for later replay and do
  not participate in equality of the durable result.

### Deprecated

- Deprecate `ClientFactory::client`. Releases through 0.4.0 sent
  `dup_seconds=0`; the deprecated constructor now corrects that invalid
  override by using the processor-configured policy.
- Deprecate the compatibility `GatewayPaymentOutcome::into_parts` and
  `SubscriptionEnrollmentPaymentResult::into_parts` methods because they drop
  diagnostics. Use their diagnostic-preserving replacements.

### Maintenance

- Update the locked test-tooling dependency from yanked `chacha20` 0.10.1 to
  0.10.2.

### Action required for hosts

- Migrate every NMI account client to `client_with_duplicate_check`. Use
  `ProcessorConfigured` to omit `dup_seconds`; select a positive `Window` only
  after verifying that the account permits that per-transaction override.
  Retaining the processor policy trades additional defense in depth for
  possible heuristic rejection of a legitimate later payment. Duplicate
  response code `430` remains `Unknown` and must be reconciled; NMI does not
  document it as proof of non-submission. It now carries the payload-free
  raw-client `DuplicateTransactionAtProcessor` diagnostic, which the adapter
  maps to provider-neutral
  `GatewayPaymentDiagnostic::ProcessorReportedDuplicate` on
  `GatewayPaymentOutcome`, so hosts can route it without parsing provider text.
- NMI's sandbox does not exercise a payment processor, so validate the
  effective duplicate-check and merchant-override settings for each controlled
  pre-production processor account before rollout. Hosts that deny deprecation
  warnings must migrate from `ClientFactory::client` in the same change as
  upgrading the dependency. Keep the processor duplicate window shorter than
  the shortest normal billing or renewal interval and the host's
  replacement-charge interval, then wait out the window by default after an
  indeterminate attempt.

## [0.4.0] - 2026-08-27

### Added

- Allow hosts to require an exact gateway account mode for payment mutations.
  The service remains live-only by default; explicitly requiring test mode
  permits test-account mutations while rejecting an observed live account
  before submission.
- Add PostgreSQL schema v4 and its forward-only v3 cutover. Payment attempts
  and subscriptions now persist their required gateway account mode so neither
  prepared work nor future renewal authority can cross deployment modes.
- Require an opaque, mode-verified gateway capability at every supported
  low-level provider-submission boundary.
- Make `EntitlementQuery` and `EntitlementGuard` default to live paid
  subscriptions. Test workers select `Test`; trusted administrative tooling
  can opt into cross-mode reads with `across_gateway_account_modes`.

### Changed

- Require every low-level reservation constructor, plus direct
  `PaymentAttemptIdentity` construction, to state the trusted gateway account
  mode explicitly instead of silently choosing `live`. The public
  `Subscription::new` and `RenewalDispatch::new` constructors now take that
  mode, `RenewalDispatchPageCursor::new` now takes its optional mode filter,
  and `preflight_host_charge_in_transaction` now takes the service's required
  mode so it can skip host callbacks for wrong-mode prepared replay.
- Return terminal idempotent results across deployment-mode changes while
  rejecting only prepared attempts that could still reach the provider.
- Leave a prepared initial-enrollment attempt intact when a wrong-mode
  low-level admission caller reaches it, so the matching deployment can still
  complete the canonical work. Submission admission now validates the locked
  attempt first, so wrong-mode and already-admitted replays do not invoke the
  host offer callback.
- Include the subscription's required gateway account mode in renewal
  dispatches so hosts can route work to a matching service deployment. Add
  `due_renewals_page_for_mode` and `due_renewals_for_mode` so a mode-specific
  worker uses a dedicated mode-leading index before applying the bounded page
  limit. Renewal cursors now record their mode filter and reject cross-mode or
  filtered/unfiltered reuse.
- Remove the v4 cutover defaults after backfill so every current-schema
  payment-attempt and subscription writer must supply an explicit mode.
- Add the scope-neutral `GATEWAY_MUTATION_RATE_LIMIT_RETRY_AFTER_SECONDS`
  constant. The incompatible 0.4.0 cutover removes the pre-existing
  renewal-specific name; migrate callers to the scope-neutral constant.
- Stage the schema-v3-to-v4 cutover so the large constraint-validation scan
  runs after the exclusive preparation lock is committed.
- Build the mode-leading renewal index in a dedicated non-transactional
  `index_from_v3.sql` stage with `CREATE INDEX CONCURRENTLY`, along with a
  covering replacement for the all-mode renewal index, before writers stop,
  instead of putting either table scan in the final billing outage.
- Publish the mandatory schema-v4 runtime boundary as Cargo-incompatible 0.4.0
  and raise the minimum `h2` version to 0.4.16.

### Action required for hosts

- Obtain explicit deployment-owner sign-off before starting the schema-v4
  prepare stage. Preparation opens a roll-forward-only availability-risk window
  in which a restarted v3 process cannot pass startup validation. Use a full
  billing maintenance window for all four stages by default. Keeping v3 writers
  active through the concurrent-build stages is an exception that requires
  written sign-off proving process restarts are prevented for the whole window.
- Rehearse NMI query-rate headroom for the deployment's mutation volume. The
  final mode verification adds one account-mode request to initial enrollment
  and prepared host-charge replay; other flows already performed that final
  query. Alert before rollout if the added control-plane traffic approaches the
  provider's throttle budget.
- Update test-deployment entitlement construction before upgrading:
  `EntitlementQuery::new` and `EntitlementGuard::new` now select live paid
  subscriptions. Every test worker that previously relied on these constructors
  without a mode must explicitly call
  `with_required_gateway_account_mode(GatewayAccountMode::Test)`; otherwise its
  test subscriptions are denied. Use `across_gateway_account_modes` only for
  trusted administrative tooling that intentionally owns both modes.
- Return `Applied` or `ExactReplay` from every successful
  `HostChargeTargetStore::apply_transition`. `StaleTarget` and `Unchanged` now
  fail closed for submitted declines as well as pre-submission releases and
  first-time approved/reversal paths. The sole exception is a `Paid` callback
  made while locking an already-approved canonical replay: after the attempt
  lock proves the original paid transition committed, a refused replay returns
  that canonical payment so a later legitimate reversal remains intact. Keep
  host transitions monotonic—return `StaleTarget` for a reversed target and
  never move it back to paid. A submitted attempt remains pending until lifecycle
  reconciliation or operator review if the host refuses the target transition;
  routine account/provider cooldown pacing also invokes
  `ReleasedBeforeSubmission` and returns `InvalidState` if refused. Audit this
  callback before deploying 0.4.0 to avoid stranded attempts. Make a host
  integration test that applies and exactly replays
  `ReleasedBeforeSubmission` for ordinary cooldown pacing a release gate; enum
  exhaustiveness forces a new match arm but cannot prove the adapter returns a
  durable outcome. If a refusal follows a concurrent canonical winner, the
  caller reloads and returns that canonical payment instead of reporting
  `InvalidState`.
- Alert on repeated `syrup_rail::gateway_cooldown` warnings for the same account
  or configuration. A rotated or removed identity intentionally skips its
  advisory cooldown, but repeated identity mismatches can reveal stale resolver
  configuration and leave that account without shared throttle protection.
  Treat an error on the same target as a schema/configuration invariant breach:
  provider-scoped cooldown storage is missing and the financial attempt is
  deliberately left unresolved.
- Alert on `syrup_rail::host_charge_target` warnings. They identify refused
  payment/release transitions whose financial attempt intentionally remains
  unresolved until host repair or explicit reconciliation.
- Partition production access explicitly if test- and live-mode subscriptions
  coexist in one database. Entitlement reads and guards default to live paid
  subscriptions; test workers must select `Test`, and trusted cross-mode tools
  must call `across_gateway_account_modes`. Host-issued grants,
  current-subscription reads, and billing portal reads remain mode-neutral.
- Treat subscriber/plan state as one aggregate across modes. A test-mode
  subscription or active grant blocks a second live enrollment, saved discount
  claims are shared, and cancellation/deletion blockers are mode-neutral.
  Entitlement guidance for an in-flight initial attempt is also mode-neutral,
  so it agrees with enrollment admission even when paid-subscription projection
  is mode-filtered. Use isolated databases/tenants or synthetic test subscribers
  when test activity must not affect a real subscriber's live billing lifecycle.
- Audit every custom `PaymentGateway` adapter before upgrading.
  `GatewayNotSubmittedError::Unavailable` was renamed to `NotTransmitted` so
  adapters must acknowledge that the variant now authorizes same-attempt,
  same-order replay and is valid only when the adapter proves that no request
  reached the provider. A possibly transmitted request must remain
  indeterminate; misclassification can duplicate a charge.
  The durable resolution code intentionally remains
  `gateway_unavailable_before_submission` for stored-data compatibility even
  though rows carrying it now certify the stronger `NotTransmitted`, same-key
  retryable contract.
- Implement the renamed `HostChargeTargetStore::ensure_submission_admitted`
  callback as a repeat-safe operation for the same attempt. A transient final
  mode query retains the claimed target, and same-key retry revalidates it
  through that callback before provider I/O. Repeating the callback for an
  attempt must produce no additional observable side effect: use keyed upserts
  for audit facts and do not increment counters or append duplicate audit rows.
- Keep enrollment offer callbacks within the documented lock order. Submission
  admission now locks and validates the attempt before invoking the callback;
  already-admitted replay and wrong-mode rejection skip it. The callback must
  use only the supplied connection, must not acquire attempt-ledger locks, and
  must not perform slow external I/O. Reservation may still invoke it before an
  attempt row exists.
- Keep `HostChargeTargetStore::preflight_target` side-effect-free. Terminal
  and review-required replay, plus a wrong-mode prepared replay, now resolve
  before that callback; a same-mode prepared replay still invokes it to
  revalidate target economics. Canonical review replay owns its retained
  economics, so changed one-shot command values do not replace it with an
  idempotency conflict. Canonical terminal and submitted in-flight replay use a
  lock-free snapshot path and do not re-check current host economics; unlike
  0.3, an in-flight replay can observe the canonical attempt as pending instead
  of waiting for its concurrent application transaction. The attempt identity
  remains authoritative.
  `HostChargeReservationDecision::IdempotentContender` now carries the current
  target snapshot, which hosts must return so the ledger can reject a changed
  same-key charge before gateway I/O.
- Handle the new `HostChargeTargetTransitionKind::ReleasedBeforeSubmission`
  variant by repeat-safely releasing a claimed target. It represents a
  determinate pre-submission failure, including infrastructure
  misconfiguration and an already-active mutation cooldown; `PaymentFailed`
  remains reserved for submitted outcomes.
- Update stale host-charge cleanup handling: the existing
  `fail_stale_unsubmitted_host_charges` path now emits
  `ReleasedBeforeSubmission` instead of `PaymentFailed`. Move any host dunning,
  notification, or retry logic for that never-submitted cleanup outcome to the
  new transition; `PaymentFailed` will no longer fire for it.
- Prepared host-charge mode mismatch now returns
  `Err(GatewayReadiness(Configuration))` after durably resolving and releasing
  the target, matching fresh host charges. Subscriber flows retain their
  existing `Ok(canonical failed payment)` surface for determinate readiness
  failures. Terminal same-key replay still returns the canonical payment.
- Handle post-reservation renewal readiness failures as
  `SubscriptionRenewalOutcome::NotSubmitted { payment, error }`. These failures
  were previously resolved and returned as `Noop`; schedulers should now record
  or classify the typed not-submitted error while treating the returned payment
  as the canonical durable result.
- Route each `RenewalDispatch` to a service whose configured required mode
  matches `RenewalDispatch::required_gateway_account_mode`. Mode-specific
  workers should scan with `due_renewals_page_for_mode` and keep that mode for
  the whole cursor chain; the unfiltered API is for a central router that owns
  both modes. Reservation also revalidates the durable subscription mode and
  fails closed on mismatch. The mode is write-once subscription authority;
  there is no supported API or migration that changes an existing
  subscription's mode. Route it to the matching deployment instead.
- Update exhaustive matches for the new
  `GatewayNotSubmittedError::{AccountModeMismatch, AccountModeVerification}`
  variants; the new `GatewayAccountModeChanged` variants on
  `SubscriptionEnrollmentReservationRejection`,
  `SubscriptionEnrollmentSubmissionRejection`,
  `SubscriptionRecoveryReservationRejection`,
  `SubscriptionPaymentMethodReplacementRejection`,
  `SubscriptionRenewalReservationRejection`, and `HostChargeReservationOutcome`;
  the new `RenewalStoreError::CursorModeMismatch`; the new
  `GatewayLifecycleApplyOutcome::HostTargetTransitionSkipped`; and the new durable
  `PaymentResolutionCode::GatewayTestReadinessFailedBeforeSubmission` value.
  Keep provider-mode details out of subscriber UI copy; typed low-level errors
  retain required and observed modes for protected operator diagnostics.
- Treat `GatewayLifecycleReconciliationSummary::skipped()` as retryable host
  reconciliation work. A refused full-reversal target transition now rolls
  back the attempt update, durably re-stages first-seen evidence before a
  provider cursor can advance, and continues the batch so unrelated reports
  still make progress. `GatewayLifecycleReconciliationSummary::staged()` now
  counts only newly inserted pending evidence; redelivery of the same unmatched,
  ambiguous, or host-refused report contributes zero instead of counting the
  already-durable pending row again.
- During the staged v3-to-v4 cutover, do not restart a schema-v3 process after
  `prepare_from_v3.sql` commits: its v3 startup assertion intentionally rejects
  the prepared catalog. Keep existing v3 writers running through validation,
  then run `index_from_v3.sql` outside an explicit transaction while they
  continue. Stop them only after the concurrent index is valid, then roll
  forward through `upgrade_from_v3.sql` and the 0.4 deployment.

### Removed

- Remove the schema-v3 runtime assertion from the ordinary production facade;
  schema-v3 validation remains available only to tests and migration tooling.

### Fixed

- Verify the required gateway account mode both before final admission and
  again at the provider-submission boundary. The first check avoids creating or
  admitting work when the account is already misconfigured; the mandatory
  second check prevents supported low-level submitters from carrying a stale
  observation across admission. NMI still exposes mode lookup and mutation as
  separate requests, so hard test/live isolation requires separate merchant
  accounts rather than coordination around one mutable account switch. Initial
  enrollments and prepared host-charge replays gain one provider query; a
  transient failure of that final post-admission query now atomically restores
  resumable enrollment, recovery, payment-method replacement, and host-charge
  attempts to prepared state. Automatic renewal retains its established
  terminal not-submitted handling because it does not resume prepared attempts.
- Centralize replay classification for durable attempts so terminal and local
  repair results remain canonical across deployment-mode changes, while every
  prepared attempt that could still reach the provider rejects a changed
  required mode consistently.
- Classify every not-submitted mutation once for its durable resolution,
  cooldown, retry safety, and host-target release. Determinate final
  account-mode failures now release a claimed host target together with the
  terminal never-submitted attempt, while transient unavailability restores
  the prepared attempt and retains its claim. Host-charge mutation
  throttles now persist the same account cooldown as subscriber mutations and
  release their terminal attempt's claimed target; determinate
  prepared-readiness failures and already-active cooldown gates likewise
  release their target atomically.
- Treat every transient `Unavailable` result that is provably not submitted as
  retry-safe for flows with prepared-attempt replay, regardless of whether it
  came from the mutation transport or the final account-mode query. Invalid
  adapter attempts to return caller-owned account-mode variants are normalized
  to a terminal malformed-contract error.
- Commit an observed provider/account throttle independently of canonical
  attempt and host-target resolution. Concurrent operator or reconciliation
  resolution, a stale host target, or a later host callback failure can no
  longer roll back cooldown protection for unrelated gateway work. A rotated
  or removed gateway identity skips the advisory cooldown with a warning
  instead of stranding the financial attempt.
- Record mutation-endpoint account throttles as the new
  `GatewayAccountRateLimitedBeforeSubmission` resolution code while retaining
  `GatewayProviderRateLimitedBeforeSubmission` for provider-wide readiness
  throttles. Both codes retain the renewal fast-to-slow retry curve, while
  their cross-subscription cooldown scopes remain account and provider.
  NMI HTTP 429 remains provider-scoped because it is a documented system-wide
  transport throttle with an indeterminate mutation outcome; only in-band code
  301 proves a not-submitted, merchant-account-scoped throttle. The account-mode
  query API collapses both signals into one `GatewayError::RateLimited`, so
  readiness failures conservatively retain provider-wide cooldown.
- Rename the public renewal rate-limit pacing symbols to match their expanded
  account-and-provider semantics:
  `RENEWAL_PROVIDER_RATE_LIMIT_FAST_RETRY_ATTEMPTS` to
  `RENEWAL_RATE_LIMIT_FAST_RETRY_ATTEMPTS`,
  `RENEWAL_PROVIDER_RATE_LIMIT_SLOW_RETRY_AFTER_SECONDS` to
  `RENEWAL_RATE_LIMIT_SLOW_RETRY_AFTER_SECONDS`, and
  `provider_rate_limit_retry_after_seconds` to
  `rate_limit_retry_after_seconds`. Rename `RenewalAttemptState` fields
  `provider_rate_limited_attempt_count` and `last_provider_rate_limited_at` to
  `rate_limited_attempt_count` and `last_rate_limited_at`. Remove
  `RENEWAL_PROVIDER_RATE_LIMIT_RETRY_AFTER_SECONDS` in favor of
  `GATEWAY_MUTATION_RATE_LIMIT_RETRY_AFTER_SECONDS`; 0.4.0 applies the same
  Cargo-breaking migration policy to the whole symbol family.
- Classify NMI HTTP 404 and 405 responses as terminal configuration defects,
  not transient `Unavailable` transport failures. The adapter maps a proven
  pre-transmission `Unavailable` to `GatewayNotSubmittedError::NotTransmitted`,
  which authorizes same-attempt, same-order replay.
- Normalize recovery and payment-method replacement reservation-time, plus
  enrollment admission-time, gateway mode changes to the service-level
  `GatewayConfigurationChanged` error used by the other payment flows, while
  their lower-level outcomes retain a distinct `GatewayAccountModeChanged`
  reason.
- Preserve that mode-change classification in concurrent enrollment and host
  reservation races. Typed verification and not-submitted errors retain both
  the required and observed modes for protected operator triage, while the
  high-level subscriber facade and durable `gateway_response_text` use
  provider-neutral, subscriber-safe wording. The durable text now says that the
  account mode did not match the deployment without revealing either mode.

## [0.3.0] - 2026-08-16

### Fixed

- Resume same-idempotency-key subscription recovery and payment-method
  replacement attempts that were durably prepared but not submitted, reusing
  their persisted attempt and gateway order identities.
- Expire abandoned unsubmitted renewal and recovery attempts locally, and
  exclude every never-submitted attempt from exact gateway reconciliation.
- Locally expire never-submitted initial attempts that version 0.2.0 exact
  reconciliation had already parked as `review_required`.
- Preserve exact gateway-readiness failure categories after reservation while
  keeping retry-safe prepared attempts pending on transient unavailability.
- Retire stale unsubmitted host charges together with their host-owned targets,
  and stop stale local attempts from blocking entitlement and deletion reads.
- Enforce durable account and provider cooldowns before host-charge gateway
  resolution, so a closed local gate performs no credential resolution or
  provider readiness I/O.
- Skip contended abandoned renewal/recovery rows during local cleanup while
  preserving them as semantic cancellation blockers instead of leaking a
  transient database lock failure.
- Include the normalized durable billing-contact snapshot in replay identity
  for every token-bearing foreground payment command. A same-key retry can
  refresh its memory-only token and candidate attempt ID, but changed contact
  now returns an idempotency conflict before provider submission.
- Preserve billing-contact first and last names separately in durable attempt
  identity, so distinct structured contacts cannot collide merely because they
  produce the same receipt display name.
- Reject structurally incoherent payment results, including host attempts in
  subscription results, mismatched applied subscriptions, and confirmation-
  pending results without an authoritative approved gateway outcome.

### Migration

- PostgreSQL schema v3 is now required. Stop all schema-v2 billing writers and
  apply `schema/v3/upgrade_from_v2.sql` transactionally before starting 0.3.
  Update host startup checks from `assert_runtime_schema_v2_compatible` to
  `assert_runtime_schema_v3_compatible` before restarting against schema v3.
  Historical combined attempt names become canonical first-name values with no
  last-name component; new attempts retain both normalized components. Do not
  restart a v2 writer after the cutover.

- Hosts upgrading an existing 0.2.0 deployment must extend each gateway
  account's reconciliation pass with the local payment-method replacement,
  subscription charge, enrollment, and (when configured) host-charge cleanup
  phases before claiming attempts for exact provider queries. These cleanup
  phases retire attempts that never crossed the provider boundary; run the
  bounded phases on every scheduled pass so a backlog drains safely. The
  enrollment phase automatically repairs affected 0.2.0 `review_required`
  rows; no schema migration or manual backfill is required.
- Subscriber and host-charge mutations may now return an exact
  `GatewayReadiness` error after committing a token-free attempt. Transient
  unavailability leaves it pending; determinate readiness failures persist a
  terminal result first. Hosts must not infer that `Err` means no durable
  attempt exists and must reuse the same idempotency key to recover or resume
  that canonical result.
- Replace `SubscriptionEnrollmentPaymentResult::new` and the optional
  subscription argument to `confirmation_pending` with the checked `applied`,
  `not_applied`, and `confirmation_pending` constructors. This prevents an
  approved result without an applied subscription and prevents non-applied or
  confirmation-pending results from carrying one.
- Update host-charge payment-result construction to return checked results,
  and derive confirmation-pending processor evidence only from an
  authoritative approved gateway outcome. Hosts that directly construct
  these public result values must handle the new validation errors.

## [0.2.0] - 2026-08-13

### Added

- Add explicit immediate-recurring and positive paid-trial offer terms with
  fixed-day or calendar-month billing periods, separate introductory and
  recurring prices, and durable versioned enrollment snapshots.
- Add `Entitlement::permits_product_access()` as the canonical subscription
  entitlement decision while retaining host authentication and authorization
  as host responsibilities.
- Add the redacted, request-scoped `SubscriptionPaymentContext` shared by
  enrollment, recovery, and payment-method replacement commands.
- Add checked `DunningRetryDelay` constructors for whole hours, whole days, and
  exact `std::time::Duration` values, plus array-friendly
  `DunningSchedule::from_delays` construction. Both iterator-based schedule
  constructors consume at most the supported sixteen steps plus one overflow
  witness.
- Add per-subscription relative dunning schedules, configurable exhausted
  behavior and past-due access, terminal `unpaid` state, and provider-neutral
  nonpayment lifecycle events.
- Add PostgreSQL schema v2 fresh-install, read-only v1 preflight and retry-
  reclassification audit, and transactional forward-only v1-to-v2 upgrade
  artifacts with fresh/upgrade catalog-parity coverage.
- Add high-level subscriber cancellation and discount claim/clear operations.
  They run exact end-user mutation admission; cancellation commits its
  canonical mutation and typed outbox event through one host-prepared
  transaction, while discount operations preserve their typed semantic
  outcomes without gateway or provider I/O.
- Add provider-neutral customer billing portal and exact-plan payment-history
  reads. Portal snapshots preserve canonical entitlement semantics and expose
  only a value-redacted, nonempty masked-card display; normalized absence is
  represented only by `None`. History uses a checked cursor page size and
  excludes provider references, transaction IDs, contacts, responses, and raw
  diagnostics.
- Add stable `due_renewals_page` dispatch pagination. Its cursor carries the
  first PostgreSQL-observed scan timestamp and strict scheduling key so hosts
  can drain more than one hundred unchanged due subscriptions without
  offset/timestamp-tie gaps or repeats. It freezes eligibility time rather than
  taking a cross-page snapshot, so concurrent mutable candidates can wait for
  a fresh scan; it is not a queue lease, and `due_renewals` remains the
  compatible fixed-first-page helper.
- Add default-feature `assert_runtime_schema_v2_compatible` startup validation.
  It uses the exact schema-contract catalog and fingerprint checks in one
  repeatable-read, read-only transaction, requires PostgreSQL 18, accepts
  separately named host-prefixed objects, and fails closed for v1, added
  canonical columns, or other canonical drift without embedding or exposing a
  production migrator. `SUPPORTED_POSTGRES_MAJOR_VERSION` exposes the required
  major to host startup code.
- Add non-exhaustive `SubscriptionBillingServiceError` dispositions for
  conflict, rejected, temporarily unavailable, misconfigured, and internal
  failures. Hosts can use the conservative retry helpers without exposing
  gateway diagnostics; retryability permits only resubmitting the same
  idempotent command and does not guarantee success.

### Fixed

- Keep runtime schema-v2 validation available during PostgreSQL concurrent
  reindexing by excluding only invalid `_ccnew` and `_ccold` shadow indexes
  whose locks and visible PostgreSQL progress both identify a non-initializing
  `REINDEX CONCURRENTLY`. Recheck that live evidence before commit and retry a
  transition once from a fresh snapshot; stale, cross-role-hidden, or
  independently created suffix-bearing indexes remain fail-closed.
- Make the dependency-advisory wrapper run without an empty-array expansion
  when no RustSec exception is needed, including on Bash versions before 4.4.
- Narrow the internal offer comparison helper to ignore only the recurring
  amount; currency and paid-trial pricing remain accepted terms.
- Enforce complete PostgreSQL schema artifacts from their first stable release
  tag, so shipped versions remain byte-immutable while the current unreleased
  version can still be corrected before publication.

### Changed

- Separate the economic `next_renewal_at` period anchor from the mutable
  `next_payment_attempt_at` scheduler clock. Only submitted determinate
  automatic-renewal failures consume dunning; operational and provider pacing
  remain independent.
- Remove renewal dispatch's forced full-candidate CTE materialization and make
  its ordered outer limit eligible for an early-stopping index plan. PostgreSQL
  plan choice remains cost-based, so hosts must rehearse representative data.
  Align both renewal and exact-plan payment-history keysets with explicit
  schema-v2 indexes. The runtime contract validates each complete index shape,
  including its table, access method, uniqueness, key ordering and null
  behavior, operator classes, included columns, predicate, and planner/write
  readiness.
- Replace raw protected-write transactions with a pool-created top-level
  `EntitlementWriteTransaction` that cannot commit before admission and an
  `AdmittedEntitlementWriteTransaction` returned only on success. Completed
  denials and SQL failures await a full rollback; cancellation remains
  fail-closed through ownership. Successful guards restore the caller's
  timeout and retain their locks through the host write.
- Make renewal, recovery, reconciliation, operator review, entitlement,
  cancellation, grants, deletion, and payment-method cleanup exhaustive over
  paid trials, scheduled dunning, and terminal unpaid history.
- Require `past_due` for fresh recovery reservations while honoring the exact
  `active` or `past_due` authority snapshotted by unresolved v1 attempts across
  the v2 maintenance cutover.
- Treat finite `LimitedMonths` discounts as recurring-calendar-month terms;
  paid trials consume zero discount periods, and incompatible recurring
  cadences are rejected through a dedicated `LimitedDiscountCadence` error
  before an attempt is created.
- Give subscriber-specific enrollment offer locks a typed reservation context
  with lifecycle stage, stable attempt identity, and idempotency identity.
  Attempt-history eligibility must exclude the supplied in-flight attempt.
- Mark `SubscriptionBillingServiceError` non-exhaustive. Consumers must retain
  a wildcard when matching its disposition, use `retry_after()` only as an
  exact delay when it is present, and rebuild/reconcile rather than retry a
  conflict as-is.
- Reduce provider card-brand text to the closed `PaymentCardBrand` vocabulary
  before customer display or host event projection. Unknown nonempty values
  become `Other`; exact provider evidence remains available only at its
  explicit persistence and reconciliation boundary. Recognize NMI's documented
  `diners` label as `DinersClub` and conformance-test its card-scheme vocabulary.
- Keep arbitrary host callback errors out of ordinary formatting and the
  standard error-source chain. Hosts that intentionally need the original
  value consume the wrapper with `into_source()`.

### Developer experience

- Replace wildcard crate-facade exports with explicit reviewed export lists
  while preserving the pre-release core and PostgreSQL root API inventories.
  Add a layered public-API guide and enforce rustdoc on the closed
  billing-event, high-level service, and host transaction boundaries. The
  small-project CI gate deliberately avoids a custom compiler-diagnostic debt
  baseline: it checks readable facades, rejects wildcard exports, builds
  warning-free docs, and runs doctests.
- Add a compile-tested host-owned version-1 billing-event envelope example.
  It retains the admitted event subject, maps every closed event variant,
  separates host kind/version and semantic-key columns from a minimized
  payload, and keeps Rust domain types out of the wire-format contract. Its
  replay value compares every stable field while excluding first-write
  identifiers/timestamps. A concrete same-transaction helper compares the
  untouched split columns and structural JSONB payload before exact typed
  reconstruction, so unknown or normalized fields cannot become an accepted
  replay. V1 owns every nested enum label instead of inheriting future core
  display changes. Its `Debug` output exposes only schema version and event
  kind, never subject identifiers or payload values.
- Package a focused README and explicit proprietary notice with every crate.
  Release preflight now rejects a package that omits either file.
- Verify all workspace targets on the declared Rust 1.88 minimum in CI and the
  release workflow. Add a RustSec gate whose sole exception is the unreachable
  RSA implementation locked behind SQLx's unused MySQL feature; the gate fails
  if that implementation ever enters a workspace build graph.

### Migration

- Schema-v1 hosts must prebuild the 0.2 application, stop all 0.1 billing
  writers, run `schema/v2/preflight_from_v1.sql`, apply
  `schema/v2/upgrade_from_v1.sql` transactionally, and roll forward with 0.2.
  Schema v1 remains byte-immutable and 0.1 writers must not restart after the
  v2 migration commits.
- Budget that maintenance window for the upgrade's transactional replacement
  of the renewal-dispatch index and construction of the exact-plan
  payment-history index. PostgreSQL scans the full payment-attempt heap while
  building that partial index and stores only non-host-charge entries, so the
  build can dominate large upgrades; rehearse against representative data
  rather than changing the atomic artifact to `CREATE INDEX CONCURRENTLY`.
- The upgrade intentionally reclassifies dunning history. Version 1's global
  five-attempt ceiling combined automatic-renewal and subscriber-recovery
  failures; version 2 counts only submitted determinate automatic renewals.
  Some `active` or `past_due` subscriptions that had stopped dispatching under
  v1 can therefore resume automatic collection after cutover. Run
  `schema/v2/audit_retry_reclassification_from_v1.sql` before maintenance and
  review the returned accounts.

### API migration from 0.1

- Construct one `SubscriptionPaymentContext` from the authorized subscriber
  payment request, then pass it with operation-specific data to
  `EnrollSubscription::new`, `RecoverSubscriptionPayment::new`, or
  `ReplaceSubscriptionPaymentMethod::new`. The context keeps ordinary debug
  output free of idempotency-key, payment-token, and billing-contact values.
- Rename `SubscriptionEnrollmentServiceError` to
  `SubscriptionBillingServiceError`. The service error covers enrollment,
  recovery, renewal, payment-method replacement, reconciliation, and optional
  host-charge orchestration. Its generic storage and application messages now
  use billing/payment terminology while retaining typed error sources.
- Standard error-chain traversal no longer reaches arbitrary application
  errors supplied by host transaction, event, charge-target, or operator-review
  callbacks. Classify a `SubscriptionBillingServiceError` first; only in an
  explicitly protected diagnostic path, destructure its owned callback-error
  variant and consume that wrapper with `into_source()`. Generic error
  reporters should retain the intentionally terminated source chain.
- Provider-free cancellation and discount transactions now surface pool
  acquisition timeouts and PostgreSQL serialization, deadlock, lock-timeout,
  and statement-timeout failures as `StorageTemporarilyUnavailable`. Its
  disposition is retryable without an invented delay. Other storage failures,
  including ambiguous provider-facing paths, remain internal.
- Renewal dispatch selection now applies non-attempt eligibility first and
  probes the indexed attempt history only for each candidate's exact current
  billing period. Eligibility, ordering, page size, and cursor semantics are
  unchanged; unrelated historical attempts are no longer globally aggregated
  for every page.
- Replace `next_monthly_billing_period` and `MonthlyBillingPeriodError` with
  `next_billing_period(start_at, rule)` and `BillingPeriodPolicyError`. Pass
  `SubscriptionPeriodRule::calendar_months(1)` for the former monthly behavior.
- Construct `SubscriptionOffer` with `RecurringSubscriptionTerms`,
  `SubscriptionStart`, and `RenewalFailurePolicy`. Replace
  `SubscriptionEnrollmentExpectedCharge` and `expected_charge()` with
  `SubscriptionEnrollmentExpectedTerms` and `expected_terms()`.
- Replace overrides of `SubscriptionOfferStore::lock_enrollment_offer` with the
  new `(connection, SubscriptionEnrollmentOfferContext)` signature. Branch on
  `context.stage()` only for stage-specific locking, and exclude
  `context.attempt_id()` from historical eligibility queries.
- After replacing the version-0.1 enrollment charge expectation with
  `SubscriptionEnrollmentExpectedTerms`, use `activation_projection()` when
  applying accepted terms. Its `initial_charge()` authorizes enrollment and
  `recurring_charge_after_initial()` is stored for the next recurring
  collection; these differ for an immediate start with a one-period discount.
- Use `PaymentAttemptFingerprint::for_subscription_initial_v2` for new
  enrollment terms. The `_v1` constructor and matcher exist only to recognize
  durable version-1 attempts during migration and reconciliation.
- Remove handling for `CancelSubscriptionOutcome::BlockedByPastDue`.
  Cancellation during dunning now returns `Canceled` after the existing
  in-flight renewal and payment-method-update fences pass.
- Treat cancellation outcomes as lifecycle outcomes: the newest exact canceled
  subscription returns `AlreadyCanceled` even after paid-through access expires,
  while a newest terminal `unpaid` subscription returns `NotFound`. Here,
  `NotFound` means there is no cancelable lifecycle; retained financial history
  may still exist.
- Discount-code administration now returns durable
  `SubscriptionDiscountCodeRecord` values. Listing and disabling codes no longer
  require a current offer or attempt to construct a quote; use
  `validate_subscription_discount_code` for current-offer eligibility and
  pricing. Active create/update operations still validate the locked offer.
- Replace customer uses of `MAX_RENEWAL_TERMINAL_ATTEMPTS_PER_PERIOD` and
  `RENEWAL_RETRY_AFTER_SECONDS` with the offer's `RenewalFailurePolicy`. Use
  `RENEWAL_INFRASTRUCTURE_RETRY_AFTER_SECONDS` or
  `RENEWAL_PROVIDER_RATE_LIMIT_SLOW_RETRY_AFTER_SECONDS` only for their named
  operational pacing paths. Prefer checked `DunningRetryDelay::hours`,
  `DunningRetryDelay::days`, or `DunningRetryDelay::try_from(Duration)` values
  with `DunningSchedule::from_delays`; the second-based APIs remain available
  for persistence adapters.
- Update event consumers for `SubscriptionStarted.phase`, the closed
  `SubscriptionPaymentFailureDisposition`, the accompanying
  `SubscriptionPaymentFailureAccess`, and the new `SubscriptionEnded` event.
  The failure event's `access` field is the canonical post-failure access fact;
  do not infer access from its disposition or current offer. `Subscription`
  now exposes phase, recurring-period, failure-policy, and scheduler facts.
  `Entitlement::PastDue` no longer inherently means that product access is
  suspended: use `Entitlement::permits_product_access()` for the canonical
  subscription decision. Inspect `PastDueAccess` separately only when the host
  needs to present the dunning reason. With
  `ContinueUntilDunningExhausted` plus `RemainPastDue`, the final failure's
  `access: Ended { .. }` is the revocation signal and no `SubscriptionEnded`
  event follows it.
- Treat `SchemaConformanceError` as non-exhaustive and handle
  `UnsupportedPostgresVersion` during startup. PostgreSQL 18 is the sole
  supported major; `SUPPORTED_POSTGRES_MAJOR_VERSION` is the machine-readable
  requirement.

## [0.1.1] - 2026-08-09

### Fixed

- Normalize PostgreSQL timestamps to database precision so round trips do not
  produce false optimistic-state mismatches.

### Changed

- Centralize locked payment-attempt terms and subscriber-readiness policy.
- Consolidate payment outcome, approved-application, and fallback processor
  evidence persistence while preserving the existing public constructors.

### Maintenance

- Restore clean-runner Jig bootstrap and enforce schema-backed SQLx metadata in
  repository policy CI.
- Add a release preflight and a manual crates.io trusted-publishing workflow
  that uses short-lived OIDC credentials.

## [0.1.0] - 2026-08-08

- Initial crates.io release of `syrup-rail`, `syrup-rail-postgres`,
  `syrup-rail-nmi`, and `syrup-rail-nmi-client`.

[Unreleased]: https://github.com/bpcakes/syrup-rail/compare/v0.5.3...HEAD
[0.5.3]: https://github.com/bpcakes/syrup-rail/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/bpcakes/syrup-rail/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/bpcakes/syrup-rail/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/bpcakes/syrup-rail/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/bpcakes/syrup-rail/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/bpcakes/syrup-rail/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/bpcakes/syrup-rail/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/bpcakes/syrup-rail/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/bpcakes/syrup-rail/tree/v0.1.0
