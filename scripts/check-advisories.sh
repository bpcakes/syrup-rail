#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

reachable_package_lines() {
  local package_name="$1"
  awk -v package_name="$package_name" '$1 == package_name'
}

# See docs/security/dependency-advisories.md. Each exact advisory/package pair
# is conditional on every version being absent from the complete build graph.
# Build cargo-audit's arguments through the shell positional parameters so the
# empty-argument case remains safe under `set -u` on Bash 3.2 through 4.3.
set -- --deny warnings
if grep -Fqx 'name = "rsa"' Cargo.lock; then
  # Keep graph resolution outside a filter: any Cargo failure stops the
  # wrapper before it can add an exception or invoke the audit.
  package_graph="$(cargo tree --locked --workspace --all-features --target all -e all \
    --prefix none --format '{p}')"
  reachable="$(printf '%s\n' "$package_graph" | reachable_package_lines "rsa")"
  if [[ -n "$reachable" ]]; then
    echo "RUSTSEC-2023-0071 may not be ignored because a locked rsa package is reachable:" >&2
    echo "$reachable" >&2
    exit 1
  fi
  set -- "$@" --ignore RUSTSEC-2023-0071
fi
# chrono is reachable by design, so this exception has no reachability guard.
# It names only the informational unmaintained notice: a vulnerability or
# unsoundness advisory against chrono has its own ID and stays denied.
if grep -Fqx 'name = "chrono"' Cargo.lock; then
  set -- "$@" --ignore RUSTSEC-2026-0543
fi
cargo audit "$@"
