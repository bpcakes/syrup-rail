# Syrup Rail PostgreSQL schema v7

Schema v7 is the current canonical contract. New hosts copy `install.sql`
byte-for-byte into an immutable host migration. Existing schema-v6 hosts apply
`upgrade_from_v6.sql` once, in one transaction. Do not run `install.sql` over
v6 and do not edit any shipped artifact under `schema/v1` through `schema/v6`.

Version 7 appends one nullable column and replaces one function to cover it:

- `billing_payment_attempts.gateway_avs_response varchar(1)` holds the provider's
  address-verification result code from the attempt's original response.
- `billing_host_charge_ledger_admission` additionally requires a pending
  host-charge attempt to have no AVS result before `submit` admission, as it
  already requires for the other gateway response columns.

No row, constraint, index, trigger, view, or other column changes, and the
upgrade infers nothing about historical rows: they keep `NULL`.

The `varchar(1)` type bounds the value to one character on every write: NMI's
AVS result codes, like the card networks' AVS scheme they follow, are single
characters. Raising a `varchar` limit later is a catalog-only change, so a
provider with longer codes can widen it online in a later schema version. The
attempt's other gateway response columns are bounded by the
`billing_payment_attempts_gateway_text_check` constraint instead. The new
column uses a type bound because adding a column whose type has a length limit
verifies no existing rows, while adding a CHECK scans the table under the
`ALTER TABLE` lock. The bound limits length, not vocabulary. Syrup Rail 0.6.0
never writes the column. From 0.7.0, each attempt transition that records
provider evidence writes the response's `GatewayAvsResponse`, which parses
only a single ASCII letter or digit and records no result for any other value
rather than shortening it. Never persist raw provider text or address
fragments here, because subscriber
scrubbing retains the value with `gateway_response_code` as a closed decision
code rather than the address it was checked against.

## Runtime compatibility

| Startup assertion | v6 catalog | v7 catalog |
| --- | --- | --- |
| `assert_runtime_schema_v6_compatible` | accepts | rejects |
| `assert_runtime_schema_v6_or_v7_compatible` | accepts | accepts |
| `assert_runtime_schema_v7_compatible` | rejects | accepts |

The 0.6.0 runtime reads and writes only schema-v6 columns, by name, so it is
correct on either catalog and calls
`assert_runtime_schema_v6_or_v7_compatible` (which 0.7.0 moves behind the
`schema-contract-test-support` feature). No runtime query projects
attempts with `*`, so statements a pooled connection prepared against v6 keep
working after the upgrade commits. The 0.7.0 runtime reads and writes
`gateway_avs_response` and calls `assert_runtime_schema_v7_compatible`. Serving
roles require table-level `SELECT`
on `billing_payment_attempts` (not v6-only column grants), because catalog
validation and the canonical trigger and admission functions inspect the
table's full column set.

## Cutover

The upgrade is online. Adding a nullable column without a default and
replacing the admission function change only the catalog: neither rewrites nor
scans the table. Writers do not stop.

1. Deploy a Syrup Rail 0.6.0 bridge build that calls
   `assert_runtime_schema_v6_or_v7_compatible` and make it the oldest permitted
   rollback target. A build that calls `assert_runtime_schema_v6_compatible`
   refuses to start once v7 commits.
2. Apply `upgrade_from_v6.sql` in one host-owned transaction and commit it.
   `ALTER TABLE` takes an `ACCESS EXCLUSIVE` lock for the catalog change and
   holds it until that transaction commits, so commit promptly. Run nothing
   else in that transaction: the lock and the artifact's `lock_timeout` both
   last until it ends, so a migration runner that batches several migrations
   into one transaction must give this artifact a transaction of its own.
   While the request waits, every later statement on the attempt table queues
   behind it.
   The artifact's 100-millisecond `lock_timeout` stays under the runtime's
   250-millisecond billing lock timeout, so a blocked upgrade gives up before
   queued billing statements fail. On a timeout the transaction rolls back
   with no change and can be retried. A running autovacuum of
   `billing_payment_attempts` also blocks the lock, and the timeout expires
   before PostgreSQL would cancel that vacuum for the waiting `ALTER TABLE`
   (after `deadlock_timeout`, 1 second by default), so retries keep timing out
   until it finishes; an anti-wraparound vacuum is never cancelled. Check
   `pg_stat_progress_vacuum` for the table and apply once it is idle. The
   artifact refuses a database that is not schema v6 and a rerun.
3. Confirm the result with `assert_runtime_schema_v7_compatible`, then deploy
   a build that requires v7, such as Syrup Rail 0.7.0, which records each
   response's AVS result.

## Repairing historical charge disposition

After every writer runs the payment-decision update, run
`repair_terminal_charge_queue.sql` once with autocommit enabled. Use a dedicated maintenance session and run
`SET statement_timeout = 0` before the script so its full scan can finish. Each
batch sets its own 250 ms lock timeout. The script requeues
identified, positive charges still awaiting reconciliation after a decline or failure,
after a grant conflict, or when the sale is additional or its transaction ID differs from the attempt’s. The ordinary account classifier verifies their disposition and routes
them to reversal review. For legacy enrollments, renewals, and recoveries, it also clears an expiry
reason copied from a different transaction onto an open attempt. That restores
exact reconciliation for the attempt’s transaction while retaining the other
sale’s reversal requirement or completed attestation. For attested sales that older writers left in a queue or marked with the final
refund or void code, it restores the charge disposition and prior reason from
the matching attestation. Host release and subsequent charges can then proceed.
The script walks the charge primary key and commits
every 250 rows inspected. A lock timeout or interrupted run can be retried from
the beginning. Run it again after retiring an older writer used for rollback.

Run `audit_reversal_identities.sql` after the repair. For an open attempt, the
returned charge has an attestation for the attempt’s sale or for the primary
approved charge of a legacy initial enrollment reopened after a decline. Replay the
recorded `attest_external_reversal` command with the original actor, reason,
kind and transaction ID. It verifies the evidence, closes the attempt at the
recorded time, and checks host release in the same transaction. This also
settles an expiry park that an older writer left on the wrong transaction.

For a failed attempt, if the ledger already contains a verified attestation for
the attempt’s own sale whose final code or timestamp has not yet been projected
onto the attempt, the audit returns that charge so replaying
`attest_external_reversal` repairs the closure directly. Otherwise, it lists
historical closures under a reversal code that lack a verified attestation for
the attempt’s transaction—either because the attestation identifies a different
sale or because its stored evidence snapshot does not match the charge and
attempt. Use the
returned scope, attempt, and charge IDs to review the recorded evidence and
query the original transaction with the provider. The same historical shape
can follow a prior decline or an unresolved sale. Preserve the existing
attestation and record the disposition of the original transaction separately.

## Recovery

Any failure before commit leaves schema v6 intact. After commit, any build
that accepts v7 at startup may run, including the bridge build as a rollback
target. Dropping the column, resetting the database, or rewriting a historical
migration is not a rollback and must not be attempted.
