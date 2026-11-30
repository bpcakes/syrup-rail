# syrup-rail-postgres

`syrup-rail-postgres` provides Syrup Rail's canonical provider-neutral ledger,
SQLx operations, and high-level subscription billing service. Version 0.7.0
supports PostgreSQL 18 only and requires schema v7.

```toml
[dependencies]
syrup-rail = "0.7.0"
syrup-rail-postgres = "0.7.0"
```

Requires Rust 1.94 and SQLx 0.9.0. Host SQLx types must come from 0.9.0;
0.8 pools, connections, transactions, and errors are not interchangeable.
Upgrade the host's SQLx CLI to 0.9.0 and regenerate its query metadata.
Version 0.7.0 records the provider's AVS result in the v7
`billing_payment_attempts.gateway_avs_response` column, so an existing v6 host
commits the online v7 upgrade before deploying it. Schema v6 artifacts are
unchanged from 0.5.5.

New hosts install `schema/v7/install.sql` through their normal migration
system. Existing schema-v6 hosts commit the online
`schema/v7/upgrade_from_v6.sql` following `schema/v7/README.md`, but only after
every serving and rollback-target build accepts v6 or v7 at startup (the 0.6.0
bridge release); deploy 0.7.0 only after `upgrade_from_v6.sql` commits. Existing
schema-v5 hosts stop every billing writer and commit
`schema/v6/upgrade_from_v5.sql` in one transaction, following
`schema/v6/README.md`; old 0.5.4 binaries must not restart after that commit.
Schema-v4 hosts first commit `schema/v5/upgrade_from_v4.sql` the same way,
following `schema/v5/README.md`. Hosts still on schema v3 first complete the
staged v4 cutover (`schema/v4/prepare_from_v3.sql`,
`schema/v4/validate_from_v3.sql`, `schema/v4/index_from_v3.sql` outside a
transaction, and `schema/v4/upgrade_from_v3.sql`). Schemas v1 through v6 are
immutable. The
detailed versioned guides explain the required lock, maintenance, and
rehearsal boundaries.

After the host applies its migration and before it serves billing traffic,
verify the runtime catalog:

```rust,no_run
# async fn verify(pool: &sqlx::PgPool) -> Result<(), syrup_rail_postgres::SchemaConformanceError> {
syrup_rail_postgres::assert_runtime_schema_v7_compatible(pool).await?;
# Ok(())
# }
```

During `REINDEX CONCURRENTLY`, PostgreSQL exposes the command, phase, and
target details only to the maintenance role and statistics-privileged roles.
The runtime assertion tolerates `_ccnew` and `_ccold` shadows only when those
visible progress details and the backend's relation locks agree, then rechecks
the evidence before committing. Run maintenance and startup validation as the
same database role when startup must remain available during a reindex; a
cross-role observer fails closed. Drop stale invalid shadows left by failed
maintenance before serving billing traffic.

`SubscriptionBillingService` is the primary mutation facade. Hosts supply
offer locking, gateway resolution, abuse admission, and a transaction
coordinator that locks the authorized billing subject first and appends every
typed `BillingEvent` to the host outbox on the same connection. The packaged
`host_integration` example includes concrete service wiring and a versioned,
redacted host-owned event-envelope mapping. It separates first-write metadata
from the replay-stable value and demonstrates the complete atomic
insert/conflict-read/raw-structural-comparison/typed-reconstruction path on the
same transaction. Version 1 owns its nested enum labels instead of delegating
them to core display methods. The example keeps subject identifiers and
payload values out of `Debug` output; its card payload uses the core canonical
brand vocabulary and never copies an unknown provider string into the host
event.

The service requires a live gateway account by default. A host exercising a
dedicated test environment can call
`with_required_gateway_account_mode(GatewayAccountMode::Test)` to require an
exact test account instead. That setting permits test-mode mutations but still
rejects an observed live account before submission; bind it only to trusted
deployment configuration. A single NMI account can therefore be used only for
a carefully serialized staging/live cutover, but NMI mode lookup and sale are
separate requests and a Merchant Portal user can change the same account-wide
switch out of process. Use separate NMI test and production merchant accounts
when test/live isolation matters. The service performs an early account-mode
query before final admission and a mandatory second query immediately before
provider submission. The second query narrows the race window and makes the
safety check structural for supported low-level submitters; it cannot make two
NMI requests atomic. Initial enrollments and prepared host-charge replays change
from `query → mutation` to `query → query → mutation`, roughly 50% more provider
requests for those flows. Renewals, recoveries, payment-method replacements,
and fresh host charges already performed a final readiness query, so their
request counts do not increase. A transient failure of the new final query
occurs after durable admission, but the provider mutation endpoint was not
contacted. Resumable enrollment, recovery, payment-method replacement, and
host-charge attempts are therefore atomically restored to prepared state and
can retry with the same command and idempotency key. Automatic renewal retains
terminal not-submitted handling because its scheduler does not resume prepared
attempts.
Approved enrollments also persist the required mode on the subscription.
Renewal dispatches expose it for host routing, and renewal, recovery, and
payment-method replacement reservations reject a service configured for the
other mode before creating new provider work. A mode-specific scheduler should
use `due_renewals_page_for_mode`; the returned cursor records that mode and
rejects cross-mode reuse. Its dedicated mode-leading index filters before the
bounded SQL page limit. The unfiltered
`due_renewals_page` remains available to a central router that owns both modes.
Entitlement queries and guards default to live paid subscriptions; test workers
select `Test`, while trusted administrative tooling can opt into both modes
with `across_gateway_account_modes`. Current-subscription, portal, and history
projections remain mode-neutral, so a host that mixes modes must enforce its
own trusted production access partition around those reads.

Supported low-level provider submission functions consume an opaque
`ModeVerifiedGateway` created by `verify_gateway_account_mode`; they do not
accept a raw gateway. The value captures early readiness and the expected mode,
then revalidates that mode when consumed. A successful test-mode capability
still executes the real NMI API request, whose processing is controlled by
NMI's account-wide TEST mode.
All matching reservation constructors require the trusted account mode
explicitly rather than defaulting to live.
When a transient final mode query restores a host charge for same-key retry,
`HostChargeTargetStore::ensure_submission_admitted` is invoked again for that
attempt.
Hosts must make that callback repeat-safe and reserve one-shot paid/failed
business effects for `apply_transition`.
Terminal host-charge replay and prepared replay owned by the other deployment
mode resolve by idempotency before `HostChargeTargetStore::preflight_target`.
A same-mode prepared replay invokes the snapshot callback again so a changed
target charge becomes an idempotency conflict before gateway I/O.

Errors returned by host transaction, event, charge-target, and operator-review
callbacks remain opaque through ordinary formatting and the standard
`Error::source()` chain. A host can deliberately recover its original callback
error only by classifying the outer service error, destructuring an owned
callback-error variant, and consuming that wrapper with `into_source()` in a
protected diagnostic path.

`GatewayReadiness` can be returned after a token-free attempt was committed.
At that boundary, transient unavailability leaves the attempt pending for the
same-key retry, while determinate readiness failures first persist their exact
terminal resolution. Replaying the same command and idempotency key returns or
resumes the canonical attempt before host admission or gateway I/O; an error is
not permission to substitute a new key.

## Reconciliation phase order

The host owns the reconciliation scheduler. For each account returned by
`reconciliation_gateway_accounts`, run the local-only cleanup phases before
calling `claim_exact_reconciliation_attempts`:

1. `fail_stale_unsubmitted_payment_method_replacements`;
2. `fail_stale_unsubmitted_subscription_charges`;
3. `fail_stale_unsubmitted_subscription_enrollments`; and
4. `fail_stale_unsubmitted_host_charges` when host charges are configured.

The host-charge phase also requires the host's `HostChargeTargetStore`; it
releases the host-owned target and fails the canonical attempt in one database
transaction. Local cleanup never contacts the gateway. The cleanup functions
are safe to repeat, and the bounded phases should run on every scheduled pass
so locked work or a backlog is retried later. Exact provider queries are only
for attempts whose `submitted_at` proves that submission began.

`fail_stale_unsubmitted_host_charges` returns failed and skipped counts. A
`StaleTarget`, `Unchanged`, concurrent change, or contended-row outcome leaves
the target and financial attempt state untouched, increments `skipped`, and
does not prevent later candidates from progressing. Candidate selection uses
the attempt's `updated_at` as a durable scheduling claim, so previously skipped
rows sort behind unclaimed work and become retryable after the claim interval.
The host callback should record the target-specific incident for operator
follow-up; the account scheduler can continue its remaining local and exact
reconciliation phases.

An existing 0.2.0 host must add the subscription-charge phase, plus the
host-charge phase when host charges are configured, to its reconciliation loop
when upgrading to 0.3.0. Omitting them leaves abandoned local
rows for foreground reads or later cleanup even though exact reconciliation
correctly excludes never-submitted attempts. The existing enrollment phase also
repairs never-submitted initial attempts that 0.2.0 may already have parked as
`review_required`. The schema-v3 cutover separately preserves historical
combined attempt names as canonical first-name values and adds lossless
last-name persistence for new attempts.

Customer billing portal/history queries, stable due-renewal pagination, and
other lower-level transaction-local operations remain available for hosts that
need to compose them into a larger application transaction. The protected-write
guard described below deliberately owns its top-level transaction instead.
Authentication, authorization, migrations, job queues, and event transport
remain host-owned.

For an approved subscription whose current saved method has incomplete card
display, call `SubscriptionBillingService::refresh_payment_method_metadata`
with `RefreshPaymentMethodMetadata::new(billing_scope_id, subscriber_id,
attempt_id)`. The standalone `refresh_payment_method_metadata` operation takes
a pool and host `GatewayResolver` for hosts that do not use the service. Use the
latest approved attempt for that saved method. The host must authorize the
scope and subscriber before calling either entrypoint.
Saved methods can be shared across plans. Use the latest approval for the method
across those plans, even if its original subscription has since switched methods;
another subscription for the same account and subscriber must still use it.
Renewals may approve without echoed vault-reference evidence; their durable
method and subscription linkage is sufficient. A conflicting retained reference
is rejected, and an older approval cannot bypass a newer approved renewal.

Invoke refresh after the approval transaction commits, or enqueue that same
command for explicit historical repair. One invocation performs at most one
read-only exact transaction query, with a 10-second provider timeout and no
internal retry. A complete display returns `Unchanged` without contacting the
provider. Initial candidate/cooldown reads use the existing billing lock and
statement timeouts in a short transaction that ends before gateway resolution.
These are per-statement database limits; the 10-second provider budget is
separate, and pool acquisition remains governed by the host's pool settings.
Existing durable account/provider cooldowns return `CooldownActive`
before gateway resolution. A rate-limited query extends the existing shared
provider cooldown and returns `Query(RateLimited)`; a failure to persist that
cooldown returns `RateLimitCooldownPersistenceFailed`, retaining both errors.
Back off for either result even when the storage cause is transient.
The provider cooldown pauses financial readiness and renewal dispatch for
**every gateway account with that provider key**, including other billing scopes.
The gateway's coarse rate-limit error does not establish a query-only quota, so
refresh follows the existing conservative policy. NMI documents HTTP 429 as a
[system-wide limit spanning Payment and Query APIs](https://docs.nmi.com/reference/rate-limiting).
The shared cooldown lasts 60 seconds, exposed as
`syrup_rail::GATEWAY_MUTATION_RATE_LIMIT_RETRY_AFTER_SECONDS`.
Budget background backfills
across that provider and prioritize payment traffic. Scheduling/concurrency
limits remain host-owned.
Query errors are independent of payment success: keep the approved
payment result and retry only the refresh operation with host-owned bounded
scheduling and concurrency. Never resubmit a sale or replay financial approval
to backfill display.
Refresh calls `PaymentGateway::query_payment_method_metadata`, whose result has
no financial approval authority. NMI enriches this observation with expiry while
keeping its financial sale and `query_transaction` descriptor normalization
compatible with 0.5.2. An old parked approval can therefore reconcile before its
saved method is enriched. Existing JSON financial expiry remains intact. Other
providers inherit a default projection of their ordinary exact query and may
override the metadata operation independently. Financial evidence equality
remains strict; hosts retain normalized `ProcessorEvidence` for financial retries.
The separate refresh error type does not use the financial service's
`disposition()` method. A host may retry the same refresh with bounded backoff
for storage SQLSTATE `40001`, `40P01`, `55P03`, or `57014`; other storage failures
need investigation. The refresh error's ordinary `Display` and `Debug` omit
details, but its SQLx error source retains database diagnostics for explicit
inspection. Use the top-level format for logs; automatic source-chain formatting
can expose database values. A commit acknowledgement can be ambiguous, so a retry
rechecks current display. Refresh briefly shares the approval lock domain and
locks the gateway-account identity through commit. It can therefore delay both
approval application and account configuration/cooldown writes; keep its
scheduling below payment traffic to avoid contention.
The supersession check uses the method index but still filters that method's
retained attempt history; include long shared-method histories in capacity rehearsal.

`NotFound` means the exact query returned no transaction, not that display is
complete or the approved payment failed. Hosts may retry with a bounded budget;
the provider gives no visibility-delay guarantee. `Unchanged` means either the
display was already complete or a matching observation supplied no additional
safe fields. Hosts should use the local portal projection to assess remaining
display gaps and record refresh outcomes/errors in their own metrics. Neither
`Updated` nor `Unchanged` alone promises complete display.
Hosts must cap calls per subscriber and across the account, including calls
from user-facing endpoints. Stop automatic retries after that budget; do not
loop until all display fields are present. The resolver may deny unavailable
or deactivated accounts. Refresh itself is a historical read/repair operation
and does not apply financial account-activation admission.

Refresh fills only absent card brand, last four, and expiration fields on the
still-current active method. It checks exact account, subject, transaction,
vault linkage, and method/subscription identity again under locks after the
query. Conflicting evidence leaves display unchanged; a replaced, disabled,
scrubbed, or superseded method returns `Ineligible` before provider I/O. An
initially eligible candidate that changes during I/O returns `ChangedDuringQuery`;
select the latest approved attempt before a bounded retry. Lifecycle-only
reconciliation of that attempt does not invalidate otherwise eligible display.
Charge and attempt
evidence, vault references, access, amounts, renewal
dates, contacts, and events are not changed. Billing portal reads then use the
refreshed local method. This does not backfill historical attempt descriptors.
Each validated expiry component can fill its own absent field. A later approval
that reuses a vault reference replaces the method's display evidence, which may
clear these fields: the vault reference alone cannot prove that the underlying
card stayed the same. Refresh that latest approval to restore its display;
retaining old fields unconditionally could display the previous card.
`Ineligible` deliberately does not distinguish wrong identity from an obsolete
candidate. Verify the supplied scope/subscriber/attempt from authorized canonical
history before treating it as a terminal backfill result. For `EvidenceRejected`,
inspect the conflict through authorized operator tooling; repeated identical
queries cannot repair conflicting stored fields. If the card changed, use the
normal payment-method replacement/re-approval workflow and refresh its latest
approval. Do not clear canonical display columns merely to bypass that guard.

The method retains bounded provider brand text, as the approval writer does;
the core presentation boundary alone converts it to `PaymentCardBrand`.
Unrecognized existing brand text stays untouched and cannot establish a brand
conflict that blocks other absent fields. Known brand, last-four, and expiry
disagreements still reject the entire refresh. Exact transaction correlation
does not require a repeated vault reference: an absent reference and the
`MissingPaymentMethodReference` diagnostic are allowed. All other diagnostics
and conflicting returned references reject the observation. Account-mode
verification remains part of financial admission; refresh does not add a
profile query to its single exact-query budget.

The approved ledger attempt remains the payment authority. A diagnostic-free
`Unknown` query observation can supply display after later lifecycle changes
such as a void; it cannot change the approved payment or entitlement. Explicit
decline/failure observations and contradictory diagnostics are rejected.
The timestamp comparison is deliberately conservative: it detects replacement
away from and back to the same method while the query is in flight. Unrelated
updates may therefore produce `ChangedDuringQuery`; the host's bounded retry policy
applies.

The 0.5.3 card-display repair uses columns that exist since schema v4 and
adds no migration of its own. Synthetic parser and PostgreSQL fixtures verify the
library behavior; host staging retests and invocation for existing accounts
remain a separate host integration step.

Protected product writes use two ownership-enforced phases. Start an
`EntitlementWriteTransaction` from the pool and use its connection for any
preparatory host writes; that pending value has no commit operation.
`require_entitlement_for_update` returns an
`AdmittedEntitlementWriteTransaction` only when current paid or granted access
is admitted and keeps the relevant locks held for the host mutation. Completed
denials and SQL failures await rollback, while cancellation queues rollback of
the owned transaction, including any earlier host writes. Perform and commit
the host-owned protected mutation only through the admitted value, and finish
any nested savepoint before consuming that value with `commit` or `rollback`.

`payment_attempt_diagnostic_eligibility` and `query_payment_attempt_diagnostics`
are optional, read-only operator tools for historical initial, recovery,
replacement, and renewal attempts, including unpaid history. Eligibility
requires submission, a non-pending status, and a recorded transaction ID;
host charges are an unsupported kind. A query reads the target in a short
timed transaction, honors durable account and provider cooldowns before I/O,
resolves the account's current canonical configuration, makes one exact query
bounded by 10 seconds and by the caller's deadline less a bookkeeping reserve,
and revalidates ownership, configuration, transaction ID, and status after every
completed provider response, keeping that work within the caller's deadline.
It never writes attempts, charges, subscriptions, methods, or contacts. The only
possible write is the shared provider cooldown after a rate limit, which pauses
renewals and enrollments for that provider; hosts bound diagnostic volume, do
not diagnose scrubbed subscribers, and purge cached observations in their own
scrub transaction.

## Provider decline retry advice

`BillingTransactionCoordinator::renewal_decline_retry_advice` defaults to
`RenewalDeclineRetryAdvice::FollowSchedule`, which keeps the historical
schedule-only dunning. A host opts in by overriding it, typically by matching
the provider key and delegating to the provider adapter's interpretation, for
example `syrup_rail_nmi::nmi_renewal_decline_retry_advice` for NMI accounts.
Foreground application, reconciliation, and
`fail_review_required_attempt`/`fail_review_required_renewal_for_retry` all
call it with the attempt's gateway provider key and durable processor evidence,
inside the same transaction, before projecting the submitted, determinate
automatic-renewal failure. Indeterminate outcomes are not advised; the
reconciliation that later resolves them is.

Advice only narrows the snapshotted schedule. `StopAutomaticRetries` ends
automatic dunning at the current failure under the subscription's exhaustion
policy (`RemainPastDue` or `MarkUnpaid`); `RetryNoEarlierThan` postpones a
scheduled retry that would come sooner and leaves a later one unchanged. Advice
never adds an attempt, moves a retry earlier, or changes the snapshotted
past-due access policy. It can still move when access ends: under
`ContinueUntilDunningExhausted`, stop advice ends access with dunning at the
current failure, and a postponed retry keeps access until that later retry. The
hook must be a pure function of its arguments: replaying the same failure must
reach the same decision. Earlier failures of the period are admitted by the
schedule alone, so history written before advice was enabled stays valid. An
operator "retry now" decision makes the retry due immediately only when the
advice follows the schedule; stop advice ends dunning, and any
`RetryNoEarlierThan` advice keeps its advised retry time (the floor or a later
scheduled step), because retrying now would precede the provider's floor. No
schema change is involved.

## Billing-period expiry

`SubscriptionPeriodExpiryPolicy::Disabled` is the default and keeps the
historical behavior. A host opts in by returning `RejectExpiredPeriods` from
its coordinator's `subscription_period_expiry_policy`. Because foreground
application and
reconciliation share that coordinator, every subscription payment application
then compares the period it would apply with the database clock; a period whose
end is at or before that time has expired. A late approval keeps its exact
processor evidence, moves its charge to external-reversal review and its
attempt to review-required, both with the typed code
`subscription_approved_period_expired`, and never activates, renews, or
reschedules the subscription. A parked attempt is never applied afterwards,
whatever the policy, and exact reconciliation no longer claims it. Initial
approvals are covered too, because activating an initial period that already
ended would make its first recurring charge immediately due. Keep the policy
enabled once it is enabled: an approval whose evidence could only be stored
without the attempt lock is queued for external reversal with the expiry code
and its attempt is parked by the next reconciled application, while disabling
the policy would return an unparked attempt to historical application.

The high-level service's renewal and recovery final admission reject an
expired period before provider I/O with `BillingPeriodExpired` and the
attempt code `subscription_period_expired_before_charge`, which is not dunning
history. `renew` then retires the expired due period instead of selling it.
Hosts that compose low-level payment workflows themselves use the top-level
transaction-consuming `admit_*_with_transaction` functions (such as
`admit_subscription_recovery_submission_with_transaction` and
`admit_subscription_renewal_submission_with_transaction`) or explicit-policy
`reserve_subscription_renewal_with_policy_in_transaction`,
`admit_subscription_recovery_submission_with_policy`, and
`admit_subscription_renewal_submission_with_policy`: final admission runs on the
host's top-level transaction after the host's same-lock checks, commits it, and
only then returns a `#[must_use]` one-shot `Admitted*` capability; any error,
nested savepoint, or failed commit rolls everything back and yields none. Check
`check_gateway_mutation_cooldown` before readiness and after admission, pass
failed `verify_gateway_account_mode` checks to `resolve_*_readiness_failure`,
and if a post-admission check aborts before provider I/O, consume the capability
with `restore_admitted_*_before_submission`,
`abort_admitted_subscription_renewal_before_submission`, or
`abort_admitted_*_for_cooldown`.

`retire_expired_subscription_period_in_transaction` (or
`SubscriptionBillingService::retire_expired_period`) retires one exact obsolete
due period as terminal `unpaid`. Under the aggregate and row locks it rechecks
owner, plan, the exact period start, and expiry, and refuses while any
submitted, unknown, review-required, or same-period approved renewal or
recovery attempt, or any pending, reconciliation-required, or
external-reversal-required charge remains. Declined, failed, and fully reversed
history does not block it. It rejects the period's still-unsubmitted renewal
and recovery authority in the same transaction, preserves dates, amounts,
identifiers, and payment records, never touches a canceled lifecycle, emits
`BillingEvent::SubscriptionPeriodExpired`, and replays as `AlreadyUnpaid`. Its
`access_ends_at` is the retirement time when access was still open, and
otherwise the cycle's causal failure boundary.

An operator resolves a parked late approval by refunding or voiding the exact
charge outside Syrup Rail, verifying the full original amount, and calling
`attest_external_reversal` with the host's `HostChargeTargetStore` (or
`&UnconfiguredHostChargeTargetStore` when host charges are not configured); the
attestation records `subscription_approved_period_expired` as its prior
resolution. For host charges, `attest_external_reversal`,
`fail_review_required_attempt`, and gateway lifecycle full-reversal
reconciliation all acquire `HostChargeTargetStore::lock_target` before locking
canonical attempt or processor-charge rows and apply fenced
`HostChargeTargetTransition` values on the same transaction. A verified
renewal or recovery reversal is stable terminal history: reconciliation no
longer reclaims it, and a later observation of the original approval neither
fails nor reopens review. The period can then be retired.

`change_subscription_past_due_access_in_transaction` moves an existing active
or past-due subscription to another persisted past-due access policy under the
aggregate lock. Entitlement and later failure events derive access from the
persisted policy, so a past-due row moved to `SuspendImmediately` loses access
at once with its first qualifying failure as the boundary. Canceled and unpaid
lifecycles keep their historical terms, and a repeated change is `Unchanged`.

Schema v5 stores an optional customer-confirmed billing address on payment
methods and all five attempt kinds. Approved enrollment, recovery, and
payment-method replacement write the command's billing address to the stored
method; a same-reference approval without one keeps the whole stored address,
and a new card never inherits another card's address. Renewal reservation
enters the payment-method approval domain before the subscription aggregate
and copies the selected active method's address into the attempt, so a later
method change cannot alter a reserved renewal. Submission sends only that
snapshot, as an address-only contact, and an addressless renewal sends no
contact. A same-key retry whose billing address differs from the durable
attempt, including one added to a historical addressless attempt, is an
idempotency conflict before provider I/O. `scrub_subscriber_billing_data`
clears the addresses under the scrub and approval domains, so a concurrent
approval or renewal reservation cannot restore them; the host still takes its
subject lock first.

The optional cardholder network address on an enrollment or recovery command is
separate and needs no schema: it is sent with that command's token sale and
never stored. It is not part of replay identity, so a same-key retry with
another network address, or none, is not a conflict. A retry that resumes a
prepared attempt sends its own; a retry of a submitted sale returns the recorded
result and sends nothing. Do not store the address to repeat it on retries.

This package is proprietary software distributed under the terms in the
packaged `LICENSE` file.
