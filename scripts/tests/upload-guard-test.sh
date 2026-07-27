#!/usr/bin/env bash
# Regression tests for the `make upload-release` fail-closed guard: any HTTP
# error (or network failure) must abort the upload loop immediately — no
# platform is uploaded after a failure, "Upload complete!" never prints on a
# failure, the server's error body is surfaced, the B1 blackout error_code
# (release_writes_retired) gets its dedicated message, and the admin secret
# never leaks into output.
#
# Run via `make test-upload-guard`. Requires bash, curl, python3 (stub HTTP
# server). No network access; nothing is really uploaded. Exits nonzero on
# any failure.
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

for tool in curl python3 make; do
  command -v "$tool" >/dev/null 2>&1 || { echo "SKIP-FAIL: '$tool' is required for upload-guard tests" >&2; exit 1; }
done

V=v0.0.0-guard-test
SECRET=stub-admin-secret-983172
TMP="$(mktemp -d)"
PASS=0
FAIL=0
STUB_PID=""
RELEASES_BACKUP=""

cleanup() {
  [ -n "$STUB_PID" ] && kill "$STUB_PID" 2>/dev/null && wait "$STUB_PID" 2>/dev/null
  rm -rf "$TMP" target/releases
  if [ -n "$RELEASES_BACKUP" ] && [ -d "$RELEASES_BACKUP" ]; then
    mv "$RELEASES_BACKUP" target/releases
  fi
}
trap cleanup EXIT

ok()  { PASS=$((PASS + 1)); echo "PASS $1"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL $1" >&2; }

# ---------------------------------------------------------------- artifacts
if [ -d target/releases ]; then
  RELEASES_BACKUP="target/releases.test-backup.$$"
  mv target/releases "$RELEASES_BACKUP"
fi
mkdir -p target/releases
for p in darwin-arm64 darwin-x86_64 linux-x86_64 linux-arm64; do
  echo "bin-$p" > "target/releases/oak-$p"
  echo "sig-$p" > "target/releases/oak-$p.minisig"
done
echo win > target/releases/oak-windows-x86_64.exe
echo winsig > target/releases/oak-windows-x86_64.exe.minisig
echo mounter > target/releases/OakMount.zip
echo mountersig > target/releases/OakMount.zip.minisig

# ---------------------------------------------------------------- stub
cat > "$TMP/stub.py" <<'EOF'
import sys, json
from http.server import BaseHTTPRequestHandler, HTTPServer
MODE, PORT, COUNT_FILE = sys.argv[1], int(sys.argv[2]), sys.argv[3]
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get('Content-Length') or 0))
        with open(COUNT_FILE, 'a') as f:
            f.write("POST %s\n" % self.path)
        if MODE == 'ok':
            self.reply(200, {"uploaded": True})
        elif MODE == 'redirect300':
            self.reply(300, {"error": "multiple choices stub body"})
        elif MODE == 'retired':
            self.reply(410, {"error": "gone", "error_code": "release_writes_retired"})
        elif MODE == 'boom':
            self.reply(500, {"error": "stub internal error body"})
        elif MODE == 'mounter-fail':
            if b'darwin-mounter' in body:
                self.reply(500, {"error": "mounter stub failure body"})
            else:
                self.reply(200, {"uploaded": True})
        else:
            self.reply(500, {"error": "unknown stub mode"})
    def reply(self, code, obj):
        payload = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)
HTTPServer(('127.0.0.1', PORT), H).serve_forever()
EOF

COUNTS="$TMP/requests.log"
start_stub() { : > "$COUNTS"; python3 "$TMP/stub.py" "$1" 8461 "$COUNTS" & STUB_PID=$!; sleep 0.4; }
stop_stub()  { kill "$STUB_PID" 2>/dev/null; wait "$STUB_PID" 2>/dev/null; STUB_PID=""; }
requests()   { wc -l < "$COUNTS" | tr -d ' '; }

run_upload() { # $1 = OAK_URL
  make upload-release VERSION="$V" OAK_ADMIN_API_KEY="$SECRET" OAK_URL="$1" 2>&1
}

no_secret_leak() { # $1 name, $2 output
  if grep -q "$SECRET" <<<"$2"; then bad "$1: admin secret LEAKED into output"; else ok "$1: admin secret absent from output"; fi
}

# ---------------------------------------------------------------- 1. success
start_stub ok
out=$(run_upload http://127.0.0.1:8461); rc=$?
if [ "$rc" -eq 0 ] && grep -q "Upload complete!" <<<"$out" && [ "$(requests)" = "6" ]; then
  ok "2xx: all six platforms upload, success reported ($(requests) requests)"
else
  bad "2xx success (rc=$rc requests=$(requests))"; sed 's/^/    /' <<<"$out" >&2
fi
no_secret_leak "2xx" "$out"
stop_stub

# ------------------------------------------------- 2. HTTP 300 is a failure
start_stub redirect300
out=$(run_upload http://127.0.0.1:8461); rc=$?
if [ "$rc" -ne 0 ] && ! grep -q "Upload complete!" <<<"$out" && [ "$(requests)" = "1" ] \
  && grep -q "multiple choices stub body" <<<"$out"; then
  ok "300: fails on first platform, exactly one request, body printed"
else
  bad "300 handling (rc=$rc requests=$(requests))"; sed 's/^/    /' <<<"$out" >&2
fi
no_secret_leak "300" "$out"
stop_stub

# --------------------------------------- 3. 410 release_writes_retired
start_stub retired
out=$(run_upload http://127.0.0.1:8461); rc=$?
if [ "$rc" -ne 0 ] && grep -q "release writes are retired on the server" <<<"$out" \
  && ! grep -q "Upload complete!" <<<"$out" && [ "$(requests)" = "1" ]; then
  ok "410 retired: blackout message, one request, no success line"
else
  bad "410 retired (rc=$rc requests=$(requests))"; sed 's/^/    /' <<<"$out" >&2
fi
no_secret_leak "410" "$out"
stop_stub

# ---------------------------------------------------------- 4. HTTP 500
start_stub boom
out=$(run_upload http://127.0.0.1:8461); rc=$?
if [ "$rc" -ne 0 ] && ! grep -q "Upload complete!" <<<"$out" && [ "$(requests)" = "1" ] \
  && grep -q "stub internal error body" <<<"$out"; then
  ok "500: fails on first platform, exactly one request, body printed"
else
  bad "500 handling (rc=$rc requests=$(requests))"; sed 's/^/    /' <<<"$out" >&2
fi
no_secret_leak "500" "$out"
stop_stub

# ------------------------------------------- 5. network failure (HTTP 000)
out=$(run_upload http://127.0.0.1:9); rc=$?
if [ "$rc" -ne 0 ] && ! grep -q "Upload complete!" <<<"$out"; then
  ok "network-000: connection failure aborts, no success line"
else
  bad "network-000 (rc=$rc)"; sed 's/^/    /' <<<"$out" >&2
fi
no_secret_leak "000" "$out"

# ------------------------------- 6. mounter failure after five CLI uploads
start_stub mounter-fail
out=$(run_upload http://127.0.0.1:8461); rc=$?
if [ "$rc" -ne 0 ] && ! grep -q "Upload complete!" <<<"$out" && [ "$(requests)" = "6" ] \
  && grep -q "mounter stub failure body" <<<"$out"; then
  ok "mounter failure: six requests made, aborts with body, no success line"
else
  bad "mounter failure (rc=$rc requests=$(requests))"; sed 's/^/    /' <<<"$out" >&2
fi
no_secret_leak "mounter" "$out"
stop_stub

echo
echo "upload-guard tests: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
