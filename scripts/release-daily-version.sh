#!/usr/bin/env bash
# Picks the version of the daily release and writes it into this checkout.
# Run from the root of a checkout of oak/oak at the commit being released,
# before scripts/release-oak-ci.sh (server/ops/marks/cli-daily.sh does both).
#
# There is one release line. Cargo.toml holds the base version: a person
# bumps it (with docs/release-X.Y.Z.md) for a release worth notes. The daily
# release is the base when it hasn't shipped yet, and otherwise the next patch
# after the latest release:
#   base v0.117.0, latest v0.116.4  ->  v0.117.0
#   base v0.117.0, latest v0.117.0  ->  v0.117.1
#   base v0.117.0, latest v0.117.3  ->  v0.117.4
# A patch version exists only in the release Mac's checkout and the binaries;
# nothing is committed to main.
#
# Usage: scripts/release-daily-version.sh [--force] <oak-commit>
#   Prints RELEASE_VERSION=vX.Y.Z on stdout and exits 0, or exits 3 when the
#   latest release was already built from <oak-commit> (read off the
#   `oak-release ... commit=` trusted comment of its signature). --force
#   releases anyway.
# Environment: OAK_URL (default https://oak.space).
set -euo pipefail

die() { echo "release-daily-version: $*" >&2; exit 1; }

OAK_URL="${OAK_URL:-https://oak.space}"

# vX.Y.Z from [workspace.package] in ./Cargo.toml.
cargo_version() {
  echo "v$(awk '/^\[workspace.package\]/{f=1} f&&/^version *=/{gsub(/[" ]/,"");split($0,a,"=");print a[2];exit}' Cargo.toml)"
}

is_version() { [[ "$1" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; }

# Whether vX.Y.Z $1 is strictly newer than $2.
newer() {
  [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "${1#v}" "${2#v}" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)" = "${1#v}" ]
}

# The daily release's version for base $1 and latest release $2 (empty when
# nothing is released).
next_version() {
  local base="$1" latest="$2"
  is_version "$base" || die "Cargo.toml's version '$base' isn't vX.Y.Z."
  if [ -z "$latest" ] || newer "$base" "$latest"; then
    echo "$base"
    return 0
  fi
  is_version "$latest" || die "the latest release '$latest' isn't vX.Y.Z."
  local b="${base#v}" l="${latest#v}"
  [ "${b%.*}" = "${l%.*}" ] \
    || die "Cargo.toml's $base is behind the latest release $latest. Bump Cargo.toml to $latest or newer."
  echo "v${l%.*}.$(( ${l##*.} + 1 ))"
}

# Rewrite the workspace version $1 -> $2 (both vX.Y.Z) in Cargo.toml (the
# package version and the oak-core dependency), core/Cargo.toml and the
# two packages' entries in Cargo.lock, so `cargo --locked` builds $2.
set_version() {
  local from="${1#v}" to="${2#v}" f
  [ "$from" != "$to" ] || return 0
  sed -i.bak -E \
    -e "/^\[workspace.package\]/,/^\[/ s/^version = \"$from\"/version = \"$to\"/" \
    -e "s/^(oak-core = \{.*version = )\"$from\"/\1\"$to\"/" \
    Cargo.toml
  sed -i.bak -E "s/^version = \"$from\"/version = \"$to\"/" core/Cargo.toml
  awk -v from="$from" -v to="$to" '
    /^name = "oakvcs-(cli|core)"$/ { pkg = 1; print; next }
    pkg && $0 == "version = \"" from "\"" { print "version = \"" to "\""; pkg = 0; next }
    { pkg = 0; print }
  ' Cargo.lock > Cargo.lock.new
  mv Cargo.lock.new Cargo.lock
  rm -f Cargo.toml.bak core/Cargo.toml.bak
  [ "$(cargo_version)" = "v$to" ] || die "couldn't set Cargo.toml's version to v$to."
  for f in core/Cargo.toml Cargo.lock; do
    grep -q "^version = \"$to\"" "$f" || die "couldn't set $f's version to v$to."
  done
  [ "$(grep -c "^version = \"$to\"" Cargo.lock)" = 2 ] || die "expected two v$to entries in Cargo.lock."
  grep -Eq "^oak-core = \{.*version = \"$to\"" Cargo.toml || die "couldn't set the oak-core dependency to v$to."
}

# The latest promoted release's version, or nothing when none is released.
latest_version() {
  local out code
  out="$(mktemp)"
  code=$(curl -sS -o "$out" -w '%{http_code}' "$OAK_URL/api/releases/latest") || { rm -f "$out"; die "can't reach $OAK_URL."; }
  case "$code" in
    200) jq -r '.version // empty' "$out" ;;
    404) ;;
    *) cat "$out" >&2; rm -f "$out"; die "GET $OAK_URL/api/releases/latest returned HTTP $code." ;;
  esac
  rm -f "$out"
}

# The Oak commit the latest release was built from, off its darwin-arm64
# signature; nothing for a release signed before the comment existed.
latest_commit() {
  curl -fsSL "$OAK_URL/api/releases/latest/darwin-arm64/minisig" 2>/dev/null \
    | sed -nE 's/^trusted comment: oak-release .*commit=([0-9a-f]+).*/\1/p' | head -1
}

main() {
  local force=false commit latest version
  if [ "${1:-}" = "--force" ]; then force=true; shift; fi
  commit="${1:-}"
  [[ "$commit" =~ ^[0-9a-f]{64}$ ]] || die "usage: $0 [--force] <64-hex oak commit>"
  [ -f Cargo.toml ] && [ -f core/Cargo.toml ] && [ -f Cargo.lock ] || die "run from the root of an oak/oak checkout."

  latest="$(latest_version)"
  if [ -n "$latest" ] && [ "$force" != true ] && [ "$(latest_commit)" = "$commit" ]; then
    echo "release-daily-version: the latest release, $latest, is already ${commit:0:12}; nothing to release." >&2
    exit 3
  fi
  version="$(next_version "$(cargo_version)" "$latest")"
  set_version "$(cargo_version)" "$version"
  echo "release-daily-version: releasing $version (latest: ${latest:-none}) from ${commit:0:12}." >&2
  echo "RELEASE_VERSION=$version"
}

# Sourced by scripts/tests/release-daily-version-test.sh for the functions.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
