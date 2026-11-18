#!/usr/bin/env bash
# Tests for scripts/release-daily-version.sh: the version rule and the
# in-checkout rewrite (on a copy of this checkout's manifests).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=scripts/release-daily-version.sh
source "$root/scripts/release-daily-version.sh"

fail() { echo "FAIL: $*" >&2; exit 1; }
expect() { [ "$1" = "$2" ] || fail "expected '$2', got '$1' ($3)"; }

expect "$(next_version v0.117.0 "")" v0.117.0 "nothing released"
expect "$(next_version v0.117.0 v0.116.4)" v0.117.0 "unreleased base"
expect "$(next_version v0.117.0 v0.117.0)" v0.117.1 "base released"
expect "$(next_version v0.117.0 v0.117.3)" v0.117.4 "patches after the base"
expect "$(next_version v0.117.2 v0.117.9)" v0.117.10 "two-digit patch"
expect "$(next_version v0.117.10 v0.117.9)" v0.117.10 "numeric, not lexical"
if (next_version v0.116.0 v0.117.2) >/dev/null 2>&1; then
  fail "a base behind the latest minor must fail"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/core"
cp "$root/Cargo.toml" "$root/Cargo.lock" "$tmp/"
cp "$root/core/Cargo.toml" "$tmp/core/"
(
  cd "$tmp"
  base="$(cargo_version)"
  next="$(next_version "$base" "$base")"
  set_version "$base" "$next"
  expect "$(cargo_version)" "$next" "workspace version rewritten"
  grep -Eq "^oak-core = \{.*version = \"${next#v}\"" Cargo.toml || fail "oak-core dependency not rewritten"
  grep -q "^version = \"${next#v}\"" core/Cargo.toml || fail "core version not rewritten"
  expect "$(grep -c "^version = \"${next#v}\"" Cargo.lock)" 2 "two lock entries rewritten"
  # Nothing else in the lock changed.
  expect "$(diff "$root/Cargo.lock" Cargo.lock | grep -c '^>')" 2 "only two lock lines differ"
)

echo "release-daily-version: all tests passed"
