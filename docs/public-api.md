# Syrup Rail 0.7.0 public API

Version 0.7.0 requires Rust 1.94, SQLx 0.9.1, and schema v7: it records the
provider's AVS result on payment attempts (`GatewayAvsResponse`,
`ProcessorEvidence::with_avs_response` / `avs_response`,
`GatewayPaymentOutcome::avs_response`, and the NMI client's
`PaymentOutcomeParts::avs_response`). `GatewayAvsResponse::parse` accepts only
a single ASCII letter or digit (omitting any other value rather than shortening
it) and keeps ordinary `Debug` and `Display` output value-free; read the code
through `as_char()` or `as_str()`. In-memory `ProcessorEvidence` equality
includes `avs_response`, whereas stored SQL replay and processor-charge checks
compare named columns that exclude it so 0.6.0-recorded evidence still replays
cleanly. `PaymentOutcomeParts::avs_response` breaks existing struct literals,
and `assert_runtime_schema_v6_or_v7_compatible` moves behind
`schema-contract-test-support` so upgrading hosts switch to
`assert_runtime_schema_v7_compatible` at compile time.

Version 0.6.0, the SQLx upgrade, requires Rust 1.94 and SQLx 0.9.0. The exposed SQLx connection,
pool, transaction, and error types are incompatible with SQLx 0.8; hosts must
upgrade their SQLx dependencies and CLI together and regenerate host metadata.
Schema v6 and existing billing behavior are unchanged from 0.5.5 at
`3a7756d1bcb6f7e1c8812b4ea0c46a210ebb413a`; dynamic statement descriptors are
opt-in.

Syrup Rail's four crates are released at one version and form one layered API.
Every root export is explicit: adding or removing a public symbol requires an
intentional facade edit rather than being pulled in by a wildcard re-export.

The 0.6.0 boolean-parameter API changes also affect two core helpers:

- `classify_past_due_access(policy, next_payment_attempt_at)` takes
  `Option<DateTime<Utc>>`. For a subscription, pass
  `subscription.next_payment_attempt_at().copied()`. A scheduled payment allows
  access only under `ContinueUntilDunningExhausted`; the timestamp is not
  compared with the current time here.
- `BillingDeletionBlockers::new` takes an iterator of named
  `BillingDeletionBlocker` reasons. For example,
  `BillingDeletionBlockers::new([BillingDeletionBlocker::UnresolvedPayment])`
  replaces `new(false, true)`. Use `new([])` or `default()` for no blockers.
  The constructor is no longer `const`; duplicate reasons are harmless.

## Primary host surface

Most applications should construct `syrup_rail_postgres::SubscriptionBillingService`
and use its enrollment, recovery, renewal, payment-method replacement,
subscriber cancellation, discount, reconciliation, and optional host-charge
methods. The host supplies four policy boundaries:

- `SubscriptionOfferStore` owns host plan rows and subscriber-specific offer
  eligibility;
- `GatewayResolver` constructs a short-lived provider adapter from host-owned
  credentials;
- `EndUserMutationAdmission` owns authenticated-host abuse controls; and
- `BillingTransactionCoordinator` locks the authorized host subject first and
  appends typed events to the host outbox on the same transaction.

The additive 0.5.3 `refresh_payment_method_metadata` service method (also a
standalone PostgreSQL function) repairs missing display for a current saved
method after approval has committed. `RefreshPaymentMethodMetadata` selects an
authorized scope, subscriber, and the latest approved attempt for that method.
It performs at most one read-only exact provider query with a 10-second timeout,
then revalidates canonical identity before filling absent card fields. It uses
its own `PaymentMethodMetadataRefreshOutcome` and
`PaymentMethodMetadataRefreshError`: a query failure never changes the approved
payment result and permits a separately scheduled refresh retry. `NotFound`
distinguishes an absent transaction observation; `Updated` and `Unchanged` do
not promise complete display. `Ineligible` stops before provider I/O;
`ChangedDuringQuery` asks the host to re-read current state before retrying.
`CooldownActive` honors the existing durable account/provider throttle. A
rate-limited query extends the shared provider cooldown, pausing financial
readiness and renewal dispatch for every account sharing that provider key.
`RateLimitCooldownPersistenceFailed` retains both query and storage errors;
hosts must still back off if the cooldown could not be recorded. Hosts must
authorize the subject and cap retries and concurrency per subscriber, account,
and provider, including calls
from user-facing endpoints. This call does not invoke the end-user financial
mutation admission hook or append billing events. See the
[PostgreSQL integration guide](../crates/syrup-rail-postgres/README.md) for replay,
replacement, scrub, and historical-repair behavior. No schema change is needed.

0.5.4 lets a host attach a customer-confirmed `BillingAddress` to the
`BillingContact` it passes to enrollment, recovery, payment-method replacement,
or a host charge (`with_address`, or `from_address` for an address-only
contact). The address becomes part of the durable contact snapshot and exact
replay equality; attempt fingerprints are unchanged. `BillingContact::into_parts`
now returns `BillingContactParts`, and the raw
`syrup_rail_nmi_client::BillingContact` struct gains an `address` field, so
existing literals must add `address: None`. The NMI adapter applies stricter
local address rules than the core type and rejects a nonconforming address as
`GatewayNotSubmittedError::Malformed` after the attempt is reserved; hosts must
pre-validate to the rules documented in the `syrup-rail-nmi` README before
reserving. No local rule proves provider or processor acceptance. Schema v5
persists the address on stored methods and attempts. Renewal reservation
snapshots the current method's address (a builder on
`SubscriptionRenewalLockedTerms` carries it), and submission sends only that
snapshot as an address-only contact; `BillingContactSnapshot::address`
exposes it for hosts that rebuild continuation contacts. Subscriber scrubbing
clears addresses and now also holds the payment-method approval domain, so the
host's own subject lock must still come first.

0.5.4 also adds optional, read-only payment diagnostics for operators.
`payment_attempt_diagnostic_eligibility` lists which owned subscription attempts
of one plan can be diagnosed, using only the database and never returning
provider identifiers. `query_payment_attempt_diagnostics` takes an authorized
`PaymentAttemptDiagnosticTarget` and a total deadline (the IdentityPro host
passes 15 seconds), makes at most one exact provider query by the recorded
transaction ID, and returns a `PaymentAttemptDiagnosticsOutcome`. An observation
reports the selected original action's gateway and processor response codes and
text, AVS and CSC results, completeness, and a database-clock `observed_at`;
values are sanitized, bounded, and value-free in ordinary formatting. Missing
fields never mean a match, a mismatch, or a financial decision. The functions
write nothing except the shared provider cooldown after a rate-limited query,
which pauses every account sharing that provider: renewals already reserved are
recorded as provider-rate-limited readiness failures, new renewals are skipped,
and enrollments are refused until it expires. Hosts must bound diagnostic
volume, must not diagnose subscribers that are scrubbed or being scrubbed, and
must purge cached observations in the same transaction as their own scrub.
Custom gateways inherit a default `query_transaction_diagnostics` that returns
`Unsupported`; decorators must forward it.

The compiled `syrup-rail-postgres` `host_integration` example is the canonical
composition guide. `SubscriptionBillingServiceError::disposition()` is the
stable operational classification boundary; callers retain a wildcard because
the error and disposition enums are non-exhaustive.
`SubscriptionEnrollmentPaymentResult::decision()` and `HostChargePaymentResult::decision()`
return a `PaymentDecision`. Route `has_charge_awaiting_reversal` to charge review
independently of the product outcome. A declined renewal can receive a late
approval, and a paid host charge can have an additional charge awaiting reversal.
Match `decision.outcome` exhaustively using `SubscriptionPaymentOutcome` or
`HostChargePaymentOutcome`. They distinguish applied/paid outcomes, unsubmitted
`Prepared` reservations, `ConfirmationPending` outcomes (covering unattached
approved evidence as well as durable `Unknown`, submitted-pending, and
non-parked `ReviewRequired` rows), `ParkedApproval` outcomes awaiting external
refund or void, `StoppedBeforeSubmission`, `Declined`, `ExternallyReversed`,
and `Failed`. Initial-enrollment `ReservationExpired` records expiry even when the reservation already carried an approval under review. A coded local stop carries its reason. For other terminal failures,
`Failed { submission_recorded }` reports whether admission was recorded. An
uncoded local cancellation and an exact processor failure can both lack an
admission timestamp. A pending reservation with retained processor-charge evidence cannot submit again.
Replay and final admission both consult the attempt and its charge ledger.
Use `review_required_attempt_can_be_manually_failed()` on the loaded attempt for
operator eligibility. An unresolved sale keeps the attempt open even when its
provider response has no transaction ID or approval text. For a subscription
attempt whose own sale already has a verified external-reversal attestation,
`fail_review_required_attempt` settles the attempt from that attestation instead
of recording a manual no-transaction failure or consuming renewal dunning.
Use `PaymentAttempt::is_locally_expirable()` for stale cleanup eligibility.
An ordinary retained charge prevents another submission while leaving its
unsubmitted reservation eligible for cleanup once the stale window elapses; a
matching external-reversal attestation preserves the open attempt for settlement.
A prepared automatic renewal belongs to its reserving worker.
Its replay disposition is `AwaitPreparedRenewal` until admission or local expiry. On replay of an applied host charge,
a recorded full refund, void, or chargeback yields `Reversed(kind)`.
An applied enrollment acknowledges the original payment. Use the entitlement
projection for current access. A late renewal or recovery approval preserves the
terminal attempt outcome in `decision().outcome`, including when the charge
still needs a transaction ID before it can enter reversal review.
A declined initial enrollment with an unresolved approval returns `ConfirmationPending`
on same-key replay. Once the original sale has a verified refund or void
(`PaymentAttempt::sale_attestation() == AttemptSaleAttestation::Verified`), both host
charges and enrollments report `ExternallyReversed`; historical closures whose
reversal code came from a different transaction report `ConfirmationPending`
until the recorded sale is verified. A separate approval can
still await identification or reversal in the charge ledger.
The foreground `status()`, `processor_evidence()`, and parts accessors retain
the separate approved observation. Use `processor_charge_review_page` for the
durable charge identity when routing reversal work.
A payment-method validation held for review is
`ConfirmationPending`. Once the validation closes, replay returns the recorded
replacement outcome even if the charge ledger retains validation evidence. A charge in reversal review carries an `ApprovalPark`.
An uncoded attempt in review carries `ChargeReversalRequired` when its primary
charge awaits reversal. An additional charge sets the independent review flag. Keep tracking a `StateConflict` enrollment because a reconciled approval can
activate it once the conflict clears. An `ExpiredPeriod` approval stays parked
even if the host later disables expiry checks. `is_confirmation_pending()` matches `ConfirmationPending`, while
`has_unattached_approved_evidence()` reports an approved observation carried
outside the attempt row. `PaymentAttempt::phase()` (`PaymentAttemptPhase`),
`PaymentAttempt::replay_disposition()` (`PaymentAttemptReplayDisposition`), and
`PaymentResolutionCode::category()` (`PaymentResolutionCategory`) expose the
underlying durable state machine directly.
`GatewayNotSubmittedError` is deliberately closed and exhaustive instead:
every new variant is a semver-breaking change that forces persistence adapters
to classify retry safety, durable resolution, cooldown scope, and host-target
effects together.

`SubscriptionBillingService` requires an exact live gateway account by
default. A host can require `GatewayAccountMode::Test` for a trusted test
deployment with `with_required_gateway_account_mode`; the exact requirement
also rejects an observed live account before submission.
The required mode is persisted on each attempt and on the subscription created
by an approved enrollment. Prepared retries under the other deployment mode
fail closed, while terminal replays remain readable. Renewal dispatches expose
the subscription mode so hosts can route each job to a matching service;
renewal, recovery, and payment-method replacement reservation revalidate it
before creating new provider work. Subscription mode is write-once authority:
there is no supported re-authorization API that changes an existing
subscription from test to live or vice versa. Route it to a matching service.
Because account-mode lookup and mutation are separate provider requests,
serialization in one host process cannot cover out-of-process Merchant Portal
toggles. Use separate test and production merchant accounts for hard isolation.
The high-level service queries mode before final admission, carries the expected
mode in a non-cloneable capability, and queries again when that capability is
consumed immediately before provider submission. Automatic renewals and new
host charges perform the early check before creating or admitting work; flows
with an existing token-free reservation verify against that durable attempt.
The final check narrows the race window but does not make the separate NMI
requests atomic. It changes the provider request shape from `query → mutation`
to `query → query → mutation` only for initial enrollments and prepared
host-charge replays, roughly 50% more requests for those flows. Renewals,
recoveries, payment-method replacements, and fresh host charges already had a
final readiness query and do not gain provider traffic. Because the new final
query runs after durable admission but before the mutation endpoint, a
transient failure atomically restores resumable enrollment, recovery,
payment-method replacement, and host-charge attempts to prepared state. Retry
those operations with the same command and idempotency key. Automatic renewal
retains terminal not-submitted handling because it does not resume prepared
attempts.
The same restoration applies to a mutation-transport
`GatewayNotSubmittedError::NotTransmitted`: both paths prove that provider
submission did not occur, so both retain the canonical idempotency key for
same-key retry when the flow supports prepared replay.
Both modes execute the real provider API. The mode check determines whether
submission is authorized; NMI's account setting determines whether that real
request is simulated or processed live.

A `GatewayReadiness` error does not imply that no attempt was committed. For
subscriber mutations and prepared host-charge retries whose readiness query
runs against a token-free reservation, transient `Unavailable` keeps the
prepared attempt pending, while a determinate `RequestRejected`, `Malformed`,
or `Configuration` failure records the exact terminal resolution before
returning the typed error. New host charges and automatic renewals verify before
reservation, so their readiness errors create no attempt. Reissue only the same
command and idempotency key to recover or resume a canonical prepared result;
terminal replay completes before host admission, gateway resolution, readiness,
or provider mutation. Do not replace the key merely because the first call
returned `Err`.

The high-level result shape intentionally differs for determinate account-mode
mismatch. At the pre-admission readiness boundary, subscriber enrollment,
recovery, and payment-method replacement return the canonical terminal failed
payment as `Ok`, preserving their existing subscriber-flow contract. A mismatch
caught by the final post-admission check returns
`Err(GatewayNotSubmitted(AccountModeMismatch))` after persisting that same
terminal outcome. A host charge returns `Err(GatewayReadiness)` after atomically
resolving the never-submitted attempt and releasing its host-owned target. In
every case the durable outcome is terminal and no provider mutation was
submitted.

At the low-level enrollment boundary, both reservation and submission
admission report `GatewayAccountModeChanged` without resolving the prepared
attempt. The mode check runs before the host offer callback, so a wrong-mode
worker cannot invoke host admission policy or destroy work owned by the
matching deployment.
Recovery, renewal, and payment-method replacement reservations likewise return
their typed `GatewayAccountModeChanged` conflicts. Their admission values can
only be created by a successful matching-mode reservation, so a later identity
mismatch is an internal invalid state rather than a second typed mode conflict.

Mode does not split the subscriber/plan write aggregate. Existing
subscriptions and grants block enrollment across modes, saved discount claims
are shared, and cancellation/deletion blockers remain mode-neutral. Hosts that
need test work to have no effect on live subscriber lifecycle must isolate the
tenant/database or use synthetic test subscribers.

0.6.0 adds opt-in dynamic statement descriptors. The core `StatementDescriptor`
value carries a merchant name of at most 25 printable-ASCII bytes with an
optional phone (20 bytes) and URL (40 bytes); `StatementDescriptorPolicy`
pairs a default descriptor with an optional override for the first recurring
charge after a paid trial. A host attaches the policy to its `ResolvedGateway`
with `with_statement_descriptors`, and `ResolvedGateway::sale` then fills
`GatewaySaleRequest::descriptor` from the sale's intent unless the request
already carries one (`with_descriptor`). The flag that drives the override is
new on `GatewaySaleIntent::RecurringStoredCredential`
(`first_charge_after_paid_trial`), which the PostgreSQL renewal workflow sets
from the subscription's phase under the admission lock, so a dunning retry of
the first post-trial charge keeps the trial wording. The NMI adapter maps the
descriptor onto the Classic `descriptor`, `descriptor_phone`, and
`descriptor_url` fields, which NMI forwards only on supported processors; the
v5 one-time sale sends none. Source breaks: `GatewaySaleRequest::into_parts`
returns `GatewaySaleRequestParts` (decorators that rebuild a request must pass
the descriptor on), the recurring intent variant gains a field, and the raw
`syrup_rail_nmi_client::SaleRequest` struct gains `descriptor`; add
`descriptor: None` to existing literals. Without a policy nothing changes on
the wire.

0.7.0 also adds an opt-in cardholder network address for customer-initiated
token sales. `CardholderIpAddress` wraps an `IpAddr`, stores an IPv4-mapped
IPv6 address as IPv4, and never prints its value. A host that has established
the cardholder's own address attaches it with
`SubscriptionPaymentContext::with_cardholder_ip`. The PostgreSQL enrollment and
recovery workflows build the sale they submit with the new
`SubscriptionPaymentContext::token_sale_request`, which sets it through
`GatewaySaleRequest::with_cardholder_ip`. The address is request-scoped like
the payment token: it is never persisted, is not part of the reservation or of
replay equality (a retry may carry a different address or none without an
idempotency conflict), and Syrup Rail makes no payment or entitlement decision
from it, though a merchant account's own IP rules may. A same-key retry of a
submitted sale returns the recorded result and sends nothing, so changing or
dropping the address there has no effect and another sale needs a new key; a
retry that resumes a prepared attempt sends the retry's own address. Provider
text that repeats the address is persisted as provider text, though card-number
redaction may remove some or all of it. Payment-method replacement, renewals
and host charges send none. The NMI adapter drops it from a
`RecurringStoredCredential` sale. Only an `InitialStoredCredential` sale puts
it on the wire, as the Classic `ipaddress` field in dotted IPv4 or compressed
IPv6 form; a `OneTime` sale uses v5, which sends no address. NMI documents only
the dotted format for `ipaddress`, but its sandbox approved sales with IPv6 and
recorded it as sent. The gateway does not validate the field, and what a
processor does with it is unverified. `Debug` output of the enrollment,
recovery, and replacement commands now nests their shared context. Source
breaks: `GatewaySaleRequestParts` and the raw
`syrup_rail_nmi_client::SaleRequest` each gain `cardholder_ip`; add
`cardholder_ip: None` to existing `SaleRequest` literals. A decorator that
rebuilds a sale with `GatewaySaleRequest::new` must forward the address with
`with_cardholder_ip`, and one that builds a `GatewaySaleRequestParts` literal
must copy the incoming `cardholder_ip`, not `None`. Without an address nothing
changes on the wire.

0.6.0 also adds opt-in provider retry advice for automatic-renewal declines.
The core `RenewalDeclineRetryAdvice` is `FollowSchedule`,
`StopAutomaticRetries`, or `RetryNoEarlierThan(DunningRetryDelay)`, and
`advised_renewal_failure_disposition` applies it to the snapshotted dunning
schedule: advice can end automatic dunning at the current failure under the
snapshotted exhaustion policy, or postpone a scheduled retry to its floor, but
never adds an attempt, moves one earlier, or changes access policy;
`renewal_failure_disposition` is unchanged. A host enables it by overriding
the defaulted `BillingTransactionCoordinator::renewal_decline_retry_advice`,
which receives the attempt's gateway provider key and durable
`ProcessorEvidence`. The default returns `FollowSchedule`, so hosts that do not
override it keep the historical schedule-only dunning and hard declines keep
being retried. Foreground application, reconciliation, and operator review all
consult the same coordinator for submitted, determinate renewal failures. The
hook must be a pure function of its arguments, because replaying a failure
must reach the same decision. Earlier failures of the same period are still
admitted by the schedule alone, so history written before a host enabled
advice stays valid. `fail_review_required_renewal_for_retry` makes the retry
due immediately only when the advice follows the schedule; stop advice ends
dunning, and any `RetryNoEarlierThan` advice keeps its advised retry time (the
floor or a later scheduled step). NMI hosts delegate to
`syrup_rail_nmi::nmi_renewal_decline_retry_advice` when the provider key is
`NmiPaymentGateway::provider_key()`; it stops on NMI codes 220-224, 250-252,
and 261-263, waits at least `NMI_RETRY_IN_A_FEW_DAYS_DELAY` (three days) on
264, and otherwise follows the schedule, including on 253 and 461. No schema
change is required.

0.6.0 also adds read-only original-payment receipt evidence to the raw
`syrup_rail_nmi_client::Client`. `query_transaction_receipt` takes a
`TransactionReceiptQuery` carrying both the original transaction ID and order
ID, makes one exact bounded query, and returns `Option<TransactionReceipt>`;
`TransactionReceipt::into_parts` yields `TransactionReceiptParts` with the
currency, optional card last four, and at most 100 historical actions,
independently of the current financial status, so a later refund or void does
not erase the original sale. It fails on conflicting or mismatched identities
and on duplicate fields that are not identical, and checks the shape of the
currency and card mask only; action values are returned as the provider sent
them. The opt-in `query_transaction_receipt_evidence` returns a
`TransactionReceiptLookup`: `Found`, `NotFound`, `Incomplete` with only the
individually valid fields, or `BoundConflict` listing payload-free
`ReceiptConflictField` kinds when two valid occurrences of one field disagree
after normalization. It also validates action amounts, dates, success flags,
and response codes, and accepts any well-shaped action type rather than a
fixed list. Hosts must select the action types they recognize, validate the
original successful action, amount, currency, and date against their recorded
charge before issuing a receipt, and never complete a receipt from
`Incomplete`. Neither method retries, searches merchant-wide, or changes
financial, report, or diagnostic parsing. The
[client README](../crates/syrup-rail-nmi-client/README.md) has the full rules.

0.5.5 added an opt-in billing-period expiry policy and the operations around
it. `SubscriptionPeriodExpiryPolicy` defaults to `Disabled`, which keeps the
historical behavior. A host enables `RejectExpiredPeriods` by overriding the
defaulted `BillingTransactionCoordinator::subscription_period_expiry_policy`.
Because foreground application and reconciliation share the coordinator, every
subscription payment application then refuses to apply a period whose end is
at or before the database clock: the approval keeps its exact processor
evidence, its charge moves to external-reversal review and its attempt to
review-required with `PaymentResolutionCode::SubscriptionApprovedPeriodExpired`,
and the subscription is never activated, renewed, or rescheduled. Initial
approvals are included because activating an ended initial period would make
the first recurring charge immediately due. The parked attempt is never applied
afterwards, whatever the policy. The service's renewal and recovery final
admission refuse an expired period with `BillingPeriodExpired`, and `renew`
retires an expired due period instead of selling it.

`admit_subscription_recovery_submission_with_transaction` consumes a
caller-owned transaction. Use PostgreSQL’s default `READ COMMITTED` isolation for caller-owned admission, stale reservation cleanup, and coordinator transactions. Their locked revalidation must see independently committed charge evidence. The function runs admission, commits, and
only then returns the one-shot authority accepted by
`submit_admitted_subscription_recovery`; a failed admission or commit rolls the
transaction back and yields none. A host composing that flow passes a failed
`verify_gateway_account_mode` to `resolve_subscription_recovery_readiness_failure`
instead of discarding it: it applies `SubscriptionBillingService::recover`'s
readiness policy to the prepared reservation, returning `Retained` for a
transient outage and `Resolved` (with the provider cooldown recorded for a rate
limit) otherwise. `retire_expired_subscription_period_in_transaction`
and `SubscriptionBillingService::retire_expired_period` retire one exact
obsolete due period as terminal `unpaid` after rechecking owner, plan, period,
expiry, and every unresolved payment outcome or unreversed charge; they reject
that period's remaining unsubmitted authority, preserve dates and payment
history, never touch a canceled lifecycle, emit
`BillingEvent::SubscriptionPeriodExpired`, and replay as `AlreadyUnpaid`.
`attest_external_reversal` records `subscription_approved_period_expired` as
the prior resolution of a parked charge, and a verified renewal or recovery
reversal is stable terminal history for reconciliation and later observations.
`change_subscription_past_due_access_in_transaction` moves an existing active
or past-due subscription to another persisted past-due access policy under the
aggregate lock; canceled and unpaid lifecycles keep their terms. These
resolution codes require schema v6.

## Read and scheduler surface

Use `subscription_billing_portal` and `subscription_payment_history_page` for
authorized customer billing pages. A present payment-method display always has
at least one renderable, normalized field; normalized absence is represented by
`None`, not an empty inner value. Use `due_renewals_page_for_mode` for a
bounded, trusted-host renewal scan owned by one account-mode worker, and retain
that mode for the entire cursor chain. The typed cursor records the filter and
returns `CursorModeMismatch` if reused with another mode or an all-mode scan.
Use `due_renewals_page` only for a central router that intentionally returns
both modes. A dedicated mode-leading index filters before the SQL limit, so
work for another mode cannot consume the worker's page. A cursor is not
end-user input, a queue lease, or a cross-page database snapshot.

`EntitlementQuery` and `EntitlementGuard` default to live paid subscriptions;
use `with_required_gateway_account_mode(Test)` for test workers or the explicit
`across_gateway_account_modes` opt-in for trusted cross-mode tooling.
Host-issued grants remain mode-neutral. Current-subscription, portal, and
history reads are intentionally cross-mode and still require a trusted
environment or tenant partition when their mode matters.

The host also owns reconciliation scheduling. For every result from
`reconciliation_gateway_accounts`, run the local cleanup functions for stale
unsubmitted payment-method replacements, subscription charges, enrollments,
and configured host charges before `claim_exact_reconciliation_attempts`.
These phases perform no provider I/O and are safe to repeat; bounded phases
belong in every scheduled pass so skipped locks and backlogs make progress.
Host-charge cleanup requires the host's `HostChargeTargetStore` and changes the
target and canonical attempt atomically. Its summary reports target outcomes
that were safely skipped; a durable scheduling claim places those rows behind
unclaimed work without changing their financial outcome, so the host can alert
on that target while unrelated work and the account's remaining reconciliation
phases continue. Exact provider queries are reserved for attempts with
`submitted_at IS NOT NULL`.

The host also owns operator-review scheduling and alerting. Page
`attempt_review_page` on a bounded cadence, monitor both backlog size and the
age of the oldest item, and route authorized decisions through the exported
operator-review workflows. Syrup Rail owns the durable review state and atomic
resolution primitives; it does not run workers, send alerts, authenticate
operators, or provide an operator interface.
`fail_review_required_attempt` is the bounded exit for an authorized operator
who has independently established that an attempt with no gateway reference
and no approval evidence had no financial effect. Attempts with either kind of
evidence remain open for stronger reconciliation or reversal evidence rather
than being expired automatically.

Hosts upgrading from 0.2.0 must add the subscription-charge and host-charge
cleanup phases to their existing loop when applicable.

Use `assert_runtime_schema_v7_compatible` after host migrations and before
serving billing traffic. This release supports PostgreSQL 18 and requires
schema v7, because attempt reads and writes include `gateway_avs_response`; the
assertion is read-only and does not install or upgrade a schema.
`assert_runtime_schema_v6_or_v7_compatible` is moved behind the
`schema-contract-test-support` feature (the 0.6.0 bridge release exports it in
its default facade), and `assert_runtime_schema_v6_compatible` confirms a
pre-upgrade v6 catalog.
`assert_runtime_schema_v5_compatible` remains for confirming the pre-cutover
state before a host commits `schema/v6/upgrade_from_v5.sql` with every billing
writer stopped, and `assert_runtime_schema_v4_compatible` likewise before
`schema/v5/upgrade_from_v4.sql`. The runtime assertion
tolerates concurrent-reindex shadows only when the validating role can observe
the matching `pg_stat_progress_create_index` details; cross-role maintenance is
fail-closed unless the observer has PostgreSQL statistics privileges.

## Typed domain and advanced transaction-local surface

The `syrup-rail` crate owns validated values, immutable command snapshots,
gateway ports, and closed lifecycle facts used by the primary facade. Its root
exports are supported because hosts need them to construct commands or
implement the required ports.

The lower-level `syrup-rail-postgres` functions are supported composition
points for hosts that already own a larger SQL transaction. Their transaction,
lock-order, replay, and provider-I/O constraints are part of the API contract;
prefer the high-level service unless that composition is required.
Every lower-level `submit_admitted_*` function requires a non-cloneable
`ModeVerifiedGateway` minted by `verify_gateway_account_mode`. Mint it as late
as practical before submission and consume it immediately. Within these
ledger-aware submission functions, the capability's mode and gateway identity
must match the durable attempt, so callers cannot bypass the account-mode guard
while applying an admitted attempt. `ResolvedGateway` still exposes raw gateway
mutations for host-owned composition outside these ledger-aware APIs; those
calls do not inherit the attempt-bound guard or ledger guarantees.
`GatewayPaymentOutcome::status()` is nevertheless the authoritative payment
decision for every adapter. Attaching an indeterminate, conflicting, malformed,
unrecognized, missing, unmapped, or processor-duplicate decision diagnostic
monotonically forces `Unknown`; replacing diagnostics cannot restore a terminal
status. Identity diagnostics instead describe field usability and quarantine
the corresponding field from the outcome. A missing required identity leaves
an approval visible so its workflow can park the incomplete approval. An
invalid or conflicting identity prevents the approval from remaining
authoritative while leaving a determinate decline or failure terminal;
third-party adapters do not need to duplicate that status policy.
Reconciliation never restores a missing or quarantined identity into an
approving observation. Every payment workflow compares new identity evidence
with the durable attempt under its canonical application lock. A conflict
leaves the attempt unresolved; an otherwise approving conflicting observation
is recorded in the processor-charge ledger as reconciliation-required rather
than mutating subscription or host-target state. For unresolved non-approved
observations the application may retain a compatible durable identity, but the
current observation supplies the complete decision and descriptor bundles;
fields from separate processor observations are not combined into synthetic
approval evidence. Already-terminal attempts compare the raw observation with
their durable evidence so a sparse observation cannot become an exact replay;
identity conflicts annotate the current call without rewriting that durable
winner, and a conflicting approval is retained for external reversal. If that
charge was first recorded as reconciliation-required, replay after the attempt
becomes approved promotes it into the external-reversal review queue. Parking a
late approval likewise preserves an established attempt observation rather
than replacing it with sparse or conflicting fields. The raw approval remains
available in the processor-charge ledger. A payment-method-reference conflict
on the same known processor transaction instead annotates the call without
reclassifying its existing applied charge; terminal late-approval paths retain
the same diagnostics while preserving their reversal evidence.
Enrollment and host-charge application results expose the current call's
diagnostics through `observation_diagnostics()`. Those annotations do not
reinterpret an already durable attempt status: for example, replaying a
duplicate observation after an approval was durably applied returns the
approved result annotated with that observation. This separates uncertain
provider observations from authoritative durable replay instead of weakening
the adapter boundary.
Low-level recovery, renewal, and payment-method replacement reservation
functions likewise require an explicit `GatewayAccountMode`; there is no
implicit live-mode reservation API. Enrollment, host-charge, recovery,
renewal, and payment-method replacement reservation outcomes distinguish a prepared
attempt's `GatewayAccountModeChanged` conflict from other gateway
configuration drift; the high-level service intentionally normalizes both to
`GatewayConfigurationChanged`. Typed low-level mismatch errors preserve the
required and observed modes for protected operator diagnostics; the
subscriber-facing facade and durable evidence deliberately use generic copy.

`HostChargeTargetStore::ensure_submission_admitted` is a repeat-safe
revalidation hook, not a one-shot business transition. A transient final
account-mode query can
restore an admitted host charge to prepared state without releasing its target;
same-key retry then invokes `ensure_submission_admitted` again for the same
attempt. Return the same admitted snapshot while the target and expected charge
remain unchanged, and apply one-shot paid/failed effects only in
`apply_transition`.
For a provider approval or submitted failure, Syrup Rail locks the target
through `preflight_target`, then locks the attempt `FOR UPDATE`. This waits for
in-flight charge inserts. Reversal settlement also locks earlier attempts on the
same target before the release callback inspects the ledger. Operator adapters
must implement the required `ExternalReversalHostStore::lock_target` to acquire
that same host row before Syrup Rail locks the target’s attempts in ID order. It invokes `Paid` for a new approval and returns the recorded
outcome on replay. A verified reversal of the identified sale invokes
`ReleasedAfterExternalReversal` in the same transaction, including when a new
observation omits the transaction ID. Other approvals remain on the charge
ledger and can keep the target claimed.
Determinate failures before submission use `ReleasedBeforeSubmission`.
`PaymentFailed` reports a submitted failure. An already-active cooldown is determinate and releases an existing
claim. A transient `Unavailable` result that is provably not submitted instead
restores prepared work and retains the claim when the flow supports same-key
replay.
`HostChargeTargetStore::preflight_target` is a side-effect-free snapshot hook.
The ledger resolves terminal replay and wrong-mode prepared replay before
invoking it. A same-mode prepared replay invokes it again and requires the
current snapshot even for an idempotent contender, so changed host-owned
economics become a conflict before gateway I/O.

Gateway lifecycle reconciliation reports
`GatewayLifecycleApplyOutcome::HostTargetTransitionSkipped` when a host refuses
a full-reversal transition. The attempt update is rolled back, first-seen
evidence is durably staged before the provider cursor may advance, and the
batch continues. Count these through
`GatewayLifecycleReconciliationSummary::skipped()` and repair the host target;
a first-seen outcome also contributes to `staged()`. A retry of an already
staged row contributes only to `skipped()`; in both cases the evidence remains
safe to retry. More generally, `staged()` counts newly inserted pending rows,
not classifications: redelivery of an already-staged no-match or ambiguous
report also contributes zero.

Transient final account-mode query failures emit a warning on the
`syrup_rail::gateway_control_plane` tracing target after the prepared-state
restoration commits. Operators should count or alert on repeated restoration
events; the attempt remains unresolved so the durable payment ledger does not
misrepresent a provider outcome that never occurred.
Cooldown persistence that discovers a rotated, removed, or mismatched gateway
identity emits a warning on `syrup_rail::gateway_cooldown` and deliberately
skips the advisory throttle instead of stranding the financial attempt. Alert
on repeated events for the same account or configuration: they can indicate a
systematically stale resolver identity rather than an ordinary rotation.
An error on the same tracing target means provider-scoped cooldown storage is
missing. Treat it as a schema/configuration invariant breach; the financial
attempt is deliberately left unresolved rather than resolving without the
required shared throttle.
Also monitor repeated advances of durable account/provider
`rate_limited_until`: replaying a still-unapplied throttled outcome deliberately
refreshes the fail-safe cooldown window and can pace unrelated work sharing the
same merchant boundary.
NMI throttle scopes intentionally differ by signal. An HTTP 429 is documented
as a system-wide transport throttle and does not prove whether the mutation was
processed, so `RateLimitedIndeterminate` applies provider-wide cooldown. An
in-band payment response code 301 proves non-submission for one resolved
merchant account, so `GatewayNotSubmittedError::RateLimited` applies only that
account's cooldown. This precise split is available on the mutation path. The
account-mode query API exposes one `GatewayError::RateLimited` category; because
the NMI query adapter cannot retain the original signal, readiness failures use
conservative provider-wide cooldown.
Host-target refusals emit a warning on `syrup_rail::host_charge_target` with the
attempt, target, boundary, and typed outcome. Alert on these events: the
financial attempt deliberately remains unresolved until the host repairs or
explicitly reconciles its target state.

## Events and compatibility

`BillingEvent` is deliberately closed and exhaustive. A host mapper should fail
to compile when a future event requires a new durable representation. It is not
a Serde wire schema. Map it into a host-owned envelope with an event ID,
database-observed occurrence time, subject, host kind/version, semantic key,
and minimized payload. The host integration example provides an exhaustive
version-1 mapping. Its envelope separates first-write facts (`event_id` and
`occurred_at`) from a typed replay contract. On a semantic-key conflict, every
replay-contract field must match: schema version, billing subject, event kind,
semantic key, and payload. The first-write facts need not match. JSONB equality
is structural rather than byte-for-byte because PostgreSQL normalizes JSONB.
The example's `append_host_billing_event_v1` helper demonstrates the complete
atomic path: insert with `ON CONFLICT DO NOTHING`, select the conflicting row
on the same transaction connection, compare its untouched split columns and
payload, and only then reconstruct the private typed payload. Reconstruction
must round-trip exactly, so unknown or normalized fields fail closed. The V1 DTO
also owns its phase, end-reason, and card-brand enums; future changes to core
display labels cannot silently rewrite this durable wire version. Its `Debug`
implementations expose only schema version and event kind so subject
identifiers, masked card data, and other payload values cannot leak through
ambient formatting.

Private fields plus checked constructors prevent invalid domain states.
Ordinary `Debug` and `Display` output for secrets, provider identifiers,
contacts, diagnostics, and card-display values is redacted or value-free.
Explicit `expose` methods are boundary operations and must not be used for
ambient logging. Provider card-brand evidence is reduced to the closed
`PaymentCardBrand` vocabulary before it enters a customer display or host
event; unknown nonempty values become `Other`, and the original provider text
is not retained by those projections. Provider adapters retain exact evidence
and conformance-test their documented labels; the NMI adapter includes the
provider's `diners` spelling for `DinersClub`.

Host callback failures can contain arbitrary application data. The public
host-error wrappers therefore keep ordinary `Display` and `Debug` value-free
and terminate the standard `Error::source()` chain before the arbitrary host
error. A host that deliberately needs its original error must consume the
wrapper through `into_source()` and handle the result as sensitive data. For a
high-level service failure, classify it before consuming it, then destructure
only the callback variants in an explicitly protected operator path:

```rust,ignore
let disposition = error.disposition();
match error {
    SubscriptionBillingServiceError::BillingTransaction(error) => {
        let sensitive_source = error.into_source();
        inspect_in_protected_operator_telemetry(disposition, sensitive_source);
    }
    SubscriptionBillingServiceError::BillingEvent(error) => {
        let sensitive_source = error.into_source();
        inspect_in_protected_operator_telemetry(disposition, sensitive_source);
    }
    _ => {}
}
```

Generic error reporters and `source()` walkers intentionally stop at the
redacted wrapper; this differs from 0.1 and is not a missing source link.

Breaking public API or event-shape changes require a semver release and a
changelog migration note. Schema artifacts and queued host wire events have
separate forward-compatibility obligations and must never rely on Rust debug or
enum serialization layout.

## Documentation enforcement

The closed event API, high-level billing service, and host transaction boundary
enable the missing-rustdoc warning directly in their owning Rust modules. The
CI documentation command promotes warnings to errors, without shipping a hard
lint level that could make a future compiler lint expansion break consumers.
These consequential downstream integration contracts currently have no
missing documentation.

The older low-level surface predates that policy and is too broad for
mechanical one-line comments to improve it. For this small project, the gate is
intentionally simple: `scripts/check-public-api.sh` verifies that every
expected root facade exists and is readable, rejects wildcard public
re-exports, builds warning-free all-feature documentation, and runs all-feature
doctests. It does not maintain a compiler-diagnostic debt snapshot or parse
human compiler output. Add meaningful documentation at an owning abstraction,
and expand `warn(missing_docs)` to another module only after that module is
ready to stay clean.
