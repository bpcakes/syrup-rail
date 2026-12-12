#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
subject="$repo_root/scripts/check-advisories.sh"
test_root="$(mktemp -d)"
trap 'rm -rf "$test_root"' EXIT

# Bash 4.4 changed empty-array expansion under `set -u`. Keep a structural
# regression guard because CI's newer Bash cannot reproduce the 3.2 failure.
if grep -Eq '\$\{[[:alnum:]_]+\[@\]' "$subject"; then
  printf 'advisory wrapper must not expand arrays under set -u\n' >&2
  exit 1
fi
if [[ "$(grep -Fc 'cargo audit "$@"' "$subject")" -ne 1 ]]; then
  printf 'advisory wrapper must invoke cargo audit exactly once\n' >&2
  exit 1
fi
if grep -Fq 'RUSTSEC-2026-0459' "$subject"; then
  printf 'advisory wrapper must not retain the retired libsqlite3-sys exception\n' >&2
  exit 1
fi

mkdir -p "$test_root/bin"

cat >"$test_root/bin/git" <<'EOF'
#!/usr/bin/env bash
if [[ "$*" != "rev-parse --show-toplevel" ]]; then
  printf 'unexpected git command: %s\n' "$*" >&2
  exit 1
fi
printf '%s\n' "$ADVISORY_TEST_REPO_ROOT"
EOF

cat >"$test_root/bin/cargo" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
  tree)
    if [[ "$*" != "tree --locked --workspace --all-features --target all -e all --prefix none --format {p}" ]]; then
      printf 'unexpected cargo tree arguments: %s\n' "$*" >&2
      exit 1
    fi
    : >"$ADVISORY_TEST_TREE_CALLED"
    if [[ -n "${ADVISORY_TEST_TREE_OUTPUT:-}" ]]; then
      printf '%s\n' "$ADVISORY_TEST_TREE_OUTPUT"
    fi
    if [[ "${ADVISORY_TEST_TREE_EXIT:-0}" -ne 0 ]]; then
      printf 'fixture graph resolution failed\n' >&2
      exit "$ADVISORY_TEST_TREE_EXIT"
    fi
    ;;
  audit)
    shift
    printf '%s\n' "$*" >"$ADVISORY_TEST_AUDIT_ARGS"
    exit "${ADVISORY_TEST_AUDIT_EXIT:-0}"
    ;;
  *)
    printf 'unexpected cargo command: %s\n' "$*" >&2
    exit 1
    ;;
esac
EOF

chmod +x "$test_root/bin/git" "$test_root/bin/cargo"

prepare_case() {
  local name="$1"
  local rsa_locked="$2"
  local case_root="$test_root/$name"

  mkdir -p "$case_root"
  printf '[[package]]\nname = "other"\nversion = "1.0.0"\n' >"$case_root/Cargo.lock"
  if [[ "$rsa_locked" == true ]]; then
    printf '[[package]]\nname = "rsa"\nversion = "0.9.10"\n' >>"$case_root/Cargo.lock"
  fi
  printf '%s\n' "$case_root"
}

run_success_case() {
  local name="$1"
  local rsa_locked="$2"
  local expected_args="$3"
  local expect_tree="$4"
  local case_root
  case_root="$(prepare_case "$name" "$rsa_locked")"
  local actual="$case_root/audit-args"
  local tree_called="$case_root/tree-called"

  ADVISORY_TEST_REPO_ROOT="$case_root" \
    ADVISORY_TEST_TREE_OUTPUT="other v1.0.0
rsa-helper v1.0.0" \
    ADVISORY_TEST_TREE_CALLED="$tree_called" \
    ADVISORY_TEST_AUDIT_ARGS="$actual" \
    PATH="$test_root/bin:$PATH" \
    "$subject"

  if [[ "$(cat "$actual")" != "$expected_args" ]]; then
    printf 'unexpected cargo audit arguments for %s\n' "$name" >&2
    printf 'expected: %s\n' "$expected_args" >&2
    printf 'actual:   %s\n' "$(cat "$actual")" >&2
    exit 1
  fi
  if [[ "$expect_tree" == true && ! -f "$tree_called" ]]; then
    printf 'cargo tree was not called for %s\n' "$name" >&2
    exit 1
  fi
  if [[ "$expect_tree" == false && -e "$tree_called" ]]; then
    printf 'cargo tree was unexpectedly called for %s\n' "$name" >&2
    exit 1
  fi
}

run_reachable_rsa_case() {
  local version="$1"
  local case_root
  case_root="$(prepare_case "reachable-rsa-$version" true)"
  local actual="$case_root/audit-args"
  local tree_called="$case_root/tree-called"
  local stderr="$case_root/stderr"

  set +e
  ADVISORY_TEST_REPO_ROOT="$case_root" \
    ADVISORY_TEST_TREE_OUTPUT="other v1.0.0
rsa v$version" \
    ADVISORY_TEST_TREE_CALLED="$tree_called" \
    ADVISORY_TEST_AUDIT_ARGS="$actual" \
    PATH="$test_root/bin:$PATH" \
    "$subject" 2>"$stderr"
  local status=$?
  set -e

  if [[ "$status" -eq 0 ]]; then
    printf 'reachable rsa unexpectedly passed the advisory policy\n' >&2
    exit 1
  fi
  if [[ ! -f "$tree_called" ]]; then
    printf 'cargo tree was not called for reachable rsa\n' >&2
    exit 1
  fi
  if [[ -e "$actual" ]]; then
    printf 'cargo audit was called after reachable rsa was detected\n' >&2
    exit 1
  fi
  if ! grep -Fq 'RUSTSEC-2023-0071 may not be ignored because a locked rsa package is reachable' "$stderr"; then
    printf 'reachable rsa failure omitted the policy diagnostic\n' >&2
    exit 1
  fi
}

run_audit_failure_case() {
  local case_root
  case_root="$(prepare_case "audit-failure" false)"
  local actual="$case_root/audit-args"
  local tree_called="$case_root/tree-called"

  set +e
  ADVISORY_TEST_REPO_ROOT="$case_root" \
    ADVISORY_TEST_TREE_OUTPUT="" \
    ADVISORY_TEST_TREE_CALLED="$tree_called" \
    ADVISORY_TEST_AUDIT_ARGS="$actual" \
    ADVISORY_TEST_AUDIT_EXIT="42" \
    PATH="$test_root/bin:$PATH" \
    "$subject"
  local status=$?
  set -e

  if [[ "$status" -ne 42 ]]; then
    printf 'cargo audit failure exited with %s instead of 42\n' "$status" >&2
    exit 1
  fi
  if [[ "$(cat "$actual")" != "--deny warnings" ]]; then
    printf 'cargo audit failure received unexpected arguments\n' >&2
    exit 1
  fi
  if [[ -e "$tree_called" ]]; then
    printf 'cargo tree was unexpectedly called for audit failure\n' >&2
    exit 1
  fi
}

run_graph_failure_case() {
  local case_root
  case_root="$(prepare_case "graph-failure-rsa" true)"
  local status=0
  ADVISORY_TEST_REPO_ROOT="$case_root" \
    ADVISORY_TEST_TREE_OUTPUT="other v1.0.0" \
    ADVISORY_TEST_TREE_EXIT=47 \
    ADVISORY_TEST_TREE_CALLED="$case_root/tree-called" \
    ADVISORY_TEST_AUDIT_ARGS="$case_root/audit-args" \
    PATH="$test_root/bin:$PATH" \
    "$subject" 2>"$case_root/stderr" || status=$?
  if [[ "$status" -ne 47 || ! -f "$case_root/tree-called" || -e "$case_root/audit-args" ]]; then
    printf 'graph resolution failure did not stop before audit for rsa\n' >&2
    exit 1
  fi
  if ! grep -Fq 'fixture graph resolution failed' "$case_root/stderr"; then
    printf 'graph resolution stderr was lost for rsa\n' >&2
    exit 1
  fi
}

run_unignored_package_case() {
  local package="$1"
  local version="$2"
  local case_root
  case_root="$(prepare_case "unignored-$package" false)"
  printf '[[package]]\nname = "%s"\nversion = "%s"\n' "$package" "$version" >>"$case_root/Cargo.lock"
  local status=0
  ADVISORY_TEST_REPO_ROOT="$case_root" \
    ADVISORY_TEST_TREE_OUTPUT="$package v$version" \
    ADVISORY_TEST_TREE_CALLED="$case_root/tree-called" \
    ADVISORY_TEST_AUDIT_ARGS="$case_root/audit-args" \
    ADVISORY_TEST_AUDIT_EXIT=42 \
    PATH="$test_root/bin:$PATH" \
    "$subject" || status=$?
  if [[ "$status" -ne 42 || "$(cat "$case_root/audit-args")" != "--deny warnings" || -e "$case_root/tree-called" ]]; then
    printf 'advisory for %s was suppressed or its audit failure was lost\n' "$package" >&2
    exit 1
  fi
}

run_success_case "rsa-absent" false "--deny warnings" false
run_success_case "rsa-unreachable" true "--deny warnings --ignore RUSTSEC-2023-0071" true
run_reachable_rsa_case 0.9.10
run_reachable_rsa_case 0.9.11
run_graph_failure_case
run_audit_failure_case
run_unignored_package_case astral-tokio-tar 0.6.4
run_unignored_package_case libsqlite3-sys 0.30.1
run_unignored_package_case libsqlite3-sys 0.40.0

# chrono is reachable, so its unmaintained notice is ignored without a graph
# check. Only that advisory ID is ignored: any other audit failure, such as a
# vulnerability advisory against chrono, keeps its exit status.
run_chrono_case() {
  local name="$1" rsa_locked="$2" audit_exit="$3" expected_args="$4" expect_tree="$5"
  local case_root
  case_root="$(prepare_case "$name" "$rsa_locked")"
  printf '[[package]]\nname = "chrono"\nversion = "0.4.45"\n' >>"$case_root/Cargo.lock"
  local status=0
  ADVISORY_TEST_REPO_ROOT="$case_root" \
    ADVISORY_TEST_TREE_OUTPUT="chrono v0.4.45" \
    ADVISORY_TEST_TREE_CALLED="$case_root/tree-called" \
    ADVISORY_TEST_AUDIT_ARGS="$case_root/audit-args" \
    ADVISORY_TEST_AUDIT_EXIT="$audit_exit" \
    PATH="$test_root/bin:$PATH" \
    "$subject" || status=$?
  if [[ "$status" -ne "$audit_exit" ]]; then
    printf 'chrono case %s exited with %s instead of %s\n' "$name" "$status" "$audit_exit" >&2
    exit 1
  fi
  if [[ "$(cat "$case_root/audit-args")" != "$expected_args" ]]; then
    printf 'unexpected cargo audit arguments for %s\n' "$name" >&2
    printf 'expected: %s\n' "$expected_args" >&2
    printf 'actual:   %s\n' "$(cat "$case_root/audit-args")" >&2
    exit 1
  fi
  if [[ "$expect_tree" == false && -e "$case_root/tree-called" ]]; then
    printf 'cargo tree was unexpectedly called for %s\n' "$name" >&2
    exit 1
  fi
}

run_chrono_case chrono-locked false 0 "--deny warnings --ignore RUSTSEC-2026-0543" false
run_chrono_case chrono-other-advisory false 42 "--deny warnings --ignore RUSTSEC-2026-0543" false
run_chrono_case chrono-after-rsa true 0 \
  "--deny warnings --ignore RUSTSEC-2023-0071 --ignore RUSTSEC-2026-0543" true

printf 'Dependency advisory wrapper tests passed.\n'
