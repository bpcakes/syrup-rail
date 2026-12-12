# Dependency advisory policy

Every release and relevant CI run executes `scripts/check-advisories.sh`. A
dedicated workflow also runs it every Monday so a newly published advisory is
detected without waiting for a repository change. The script audits the
complete lockfile and denies vulnerabilities, warnings, unmaintained packages,
unsound packages, and yanked releases, except for the historical lockfile-only
reachability guard and the single unmaintained notice described below. The test
harness uses its supported external-server mode, removing Testcontainers,
unmaintained `astral-tokio-tar`
([RUSTSEC-2026-0440](https://rustsec.org/advisories/RUSTSEC-2026-0440.html)), and
`rustix` ([RUSTSEC-2026-0486](https://rustsec.org/advisories/RUSTSEC-2026-0486.html))
from both the resolved graph and lockfile. Neither advisory has an exception.
`scripts/with-test-postgres.py` independently provisions the disposable server
for local and CI gates, while the harness retains database-lease ownership.

Upgrading SQLx to `0.9.1` also permitted updating the optional `sqlx-sqlite`
lockfile entry `libsqlite3-sys` to `0.40.0`, retiring the former
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)
lockfile-only exception. The script retains its reachability guard for
historical SQLx lockfiles (`RUSTSEC-2023-0071`): any reachable `rsa` dependency
fails the check, and when `rsa` is absent from `Cargo.lock` no exception is
passed. New exceptions require a written reachability and impact analysis.

## Reachable unmaintained `chrono`

[RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) is an
informational `unmaintained` notice against every `chrono` version. It reports
no vulnerability and has no patched release; it recommends `jiff` or `time`.

Unlike an unreachable optional lockfile entry, `chrono` is reachable and cannot
be made unreachable by a lockfile change. `syrup-rail`, `syrup-rail-nmi`, and
`syrup-rail-postgres` depend on it directly, SQLx's `chrono` feature maps
PostgreSQL timestamps to it, and `chrono::DateTime<Utc>` is part of the public
API of `syrup-rail` and `syrup-rail-postgres`. Replacing it changes public
types for every host and needs its own breaking release, so it is not done as
an advisory fix.

Impact today is none: the notice describes maintenance status, not a defect in
code this workspace runs. The risk is a later `chrono` defect that receives no
upstream fix. The wrapper therefore passes `--ignore RUSTSEC-2026-0543` whenever
`chrono` is locked, and ignores nothing else about the package: a vulnerability
or unsoundness advisory against `chrono` is published under its own ID, stays
denied, and fails every CI run and the Monday scheduled check. Wrapper tests
cover the ignored notice, a preserved audit failure beside it, and its
combination with the `rsa` exception.

Remove this exception when the workspace no longer depends on `chrono`, or
sooner if the advisory is withdrawn. If a denied `chrono` advisory appears
before then, treat the migration to a maintained time library as release
blocking rather than widening this exception.
