#!/usr/bin/env bash
# Clean-PATH behavioral smoke test for a built `deja` release binary (DEJA-70).
#
#   scripts/release-smoke.sh <path/to/deja>
#
# Runs the binary with `env -i PATH=/usr/bin:/bin` (no Bun, Node, Java, Maestro or Cargo) against
# the deterministic Web checkout fixture in spikes/002-web-deja, served by the fixture's own
# stdlib Python server on 127.0.0.1. It checks `--version`, `--help`, `doctor --json`,
# `remember` (cold verify), a warm `run` with zero model calls and a cache hit, `list`, `inspect`,
# `gate` on the exact build (and its refusal after the build changes), `manifest check`, a binary
# size / startup-time sanity bound, and on Linux the glibc >= 2.35 baseline (DEJA_SMOKE_MAX_GLIBC).
# Needs Chromium or Google Chrome at a standard path (or DEJA_CHROME) and /usr/bin/python3.
# Exits non-zero on the first failed check.
set -euo pipefail

BIN_ARG="${1:?usage: scripts/release-smoke.sh <path/to/deja>}"
ROOT="$(CDPATH="" cd -- "$(dirname "$0")/.." && pwd)"
BIN="$(CDPATH="" cd -- "$(dirname "$BIN_ARG")" && pwd)/$(basename "$BIN_ARG")"
[[ -x "$BIN" ]] || { echo "release-smoke: $BIN is not executable" >&2; exit 1; }

MAX_BYTES="${DEJA_SMOKE_MAX_BYTES:-62914560}"   # 60 MiB
MAX_STARTUP_MS="${DEJA_SMOKE_MAX_STARTUP_MS:-1500}"
PYTHON=/usr/bin/python3
[[ -x "$PYTHON" ]] || { echo "release-smoke: $PYTHON is required for the fixture server" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/deja-release-smoke.XXXXXX")"
SERVER_PID=""
# Kills every process whose command line contains the literal text $1 (a run's scratch path).
# Chromium runs in its own process group, so it is found by its profile path, never by pattern.
sweep() {
  "$PYTHON" - "$1" <<'PY'
import os, signal, subprocess, sys
needle, me = sys.argv[1], os.getpid()
out = subprocess.run(["/bin/ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
for line in out.splitlines():
    pid_text, _, command = line.strip().partition(" ")
    if pid_text.isdigit() and int(pid_text) != me and needle in command:
        try:
            os.kill(int(pid_text), signal.SIGKILL)
        except ProcessLookupError:
            pass
PY
}
cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  # Anything still using this run's scratch dirs (a Chromium left by a timed-out step).
  sweep "$WORK/" 2>/dev/null || true
  [[ -n "${DEJA_SMOKE_KEEP:-}" ]] || rm -rf "$WORK"
}
trap cleanup EXIT

step() { printf '== %s\n' "$*"; }
fail() {
  echo "release-smoke: FAIL: $*" >&2
  for f in "$WORK"/*.out "$WORK"/*.err "$WORK/server.log"; do
    [[ -s "$f" ]] && { echo "--- $(basename "$f")" >&2; tail -40 "$f" >&2; }
  done
  exit 1
}

# Clean environment: only the system PATH, a scratch HOME, and an explicit browser when given.
clean_env=(env -i PATH=/usr/bin:/bin HOME="$WORK/home" TMPDIR="$WORK/tmp" DEJA_LOG="${DEJA_SMOKE_LOG:-debug}")
[[ -z "${DEJA_CHROME:-}" ]] || clean_env+=(DEJA_CHROME="$DEJA_CHROME")
mkdir -p "$WORK/home" "$WORK/tmp"
STEP_TIMEOUT="${DEJA_SMOKE_STEP_TIMEOUT:-240}"
# Runs a command with a time limit; on timeout kills its whole process group (Chromium included).
bounded() {
  "$PYTHON" - "$STEP_TIMEOUT" "$@" <<'PY'
import os, signal, subprocess, sys
limit, cmd = int(sys.argv[1]), sys.argv[2:]
tmpdir = os.environ.get("SMOKE_TMPDIR", "")

def sweep():
    if not tmpdir:
        return
    out = subprocess.run(["/bin/ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
    for line in out.splitlines():
        pid_text, _, command = line.strip().partition(" ")
        if pid_text.isdigit() and int(pid_text) != os.getpid() and tmpdir in command:
            try:
                os.kill(int(pid_text), signal.SIGKILL)
            except ProcessLookupError:
                pass

def teardown(proc):
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()
    sweep()

proc = subprocess.Popen(cmd, start_new_session=True)

def interrupted(signum, _frame):
    teardown(proc)
    print(f"release-smoke: interrupted by signal {signum}: {' '.join(cmd)}", file=sys.stderr)
    sys.exit(128 + signum)

for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
    signal.signal(sig, interrupted)

try:
    rc = proc.wait(timeout=limit)
except subprocess.TimeoutExpired:
    teardown(proc)
    print(f"release-smoke: timed out after {limit}s: {' '.join(cmd)}", file=sys.stderr)
    sys.exit(124)
if rc < 0:
    print(f"release-smoke: killed by signal {-rc}: {' '.join(cmd)}", file=sys.stderr)
    sys.exit(128 - rc)
if rc != 0:
    print(f"release-smoke: exit {rc}: {' '.join(cmd)}", file=sys.stderr)
sys.exit(rc)
PY
}
deja() { (cd "$WORK/ws" && SMOKE_TMPDIR="$WORK/tmp/" bounded "${clean_env[@]}" "$BIN" "$@"); }

step "binary size and startup time"
size="$(wc -c <"$BIN" | tr -d ' ')"
(( size > 0 && size <= MAX_BYTES )) || fail "binary size $size bytes is outside 1..$MAX_BYTES"
startup_ms="$("$PYTHON" - "$WORK/version.txt" "$MAX_STARTUP_MS" "${clean_env[@]}" "$BIN" --version <<'PY2'
import subprocess, sys, time
out, budget_ms, cmd = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
start = time.monotonic()
with open(out, "w") as fh:
    try:
        subprocess.run(cmd, stdout=fh, check=True, timeout=budget_ms / 1000)
    except subprocess.TimeoutExpired:
        print(f"--version did not finish within {budget_ms} ms", file=sys.stderr)
        sys.exit(1)
print(int((time.monotonic() - start) * 1000))
PY2
)" || fail "--version (startup budget ${MAX_STARTUP_MS} ms)"
(( startup_ms <= MAX_STARTUP_MS )) || fail "--version took ${startup_ms} ms (limit ${MAX_STARTUP_MS} ms)"
echo "size=${size} bytes startup=${startup_ms} ms $(cat "$WORK/version.txt")"
grep -Eq '^deja [0-9]+\.[0-9]+\.[0-9]+' "$WORK/version.txt" || fail "unexpected --version output"
if [[ "$(uname -s)" == Linux ]]; then
  step "glibc baseline"
  MAX_GLIBC="${DEJA_SMOKE_MAX_GLIBC:-2.35}"
  command -v objdump >/dev/null || fail "objdump is required to check the glibc baseline"
  newest="$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)"
  [[ -n "$newest" ]] || fail "no GLIBC symbol versions found"
  highest="$(printf '%s\n%s\n' "$newest" "$MAX_GLIBC" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)"
  [[ "$highest" == "$MAX_GLIBC" ]] || fail "binary needs glibc $newest, above the $MAX_GLIBC baseline"
  echo "newest glibc symbol: $newest (baseline $MAX_GLIBC)"
fi
"${clean_env[@]}" "$BIN" --help >/dev/null || fail "--help"
"${clean_env[@]}" "$BIN" guide >/dev/null || fail "guide"

step "fixture workspace"
PORT="$("$PYTHON" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
mkdir -p "$WORK/ws"
cp -R "$ROOT/spikes/002-web-deja/public" "$ROOT/spikes/002-web-deja/server.py" "$WORK/ws/"
mkdir -p "$WORK/ws/flows"
sed "s/127\.0\.0\.1:4174/127.0.0.1:${PORT}/g" "$ROOT/spikes/002-web-deja/flows/checkout.yaml" >"$WORK/ws/flows/checkout.yaml"
cat >"$WORK/ws/deja.config.json" <<JSON
{
  "workspaceRoot": ".",
  "appId": "http://127.0.0.1:${PORT}",
  "platform": "web",
  "browser": "chromium",
  "adapter": "maestro-web/v1",
  "device": "chromium",
  "headless": true,
  "screenSize": "1280x800",
  "buildPath": "public",
  "manifest": "deja.walks.json",
  "timeoutMs": 120000
}
JSON
(cd "$WORK/ws" && exec env -i PATH=/usr/bin:/bin DEJA_WEB_HOST=127.0.0.1 DEJA_WEB_PORT="$PORT" DEJA_FIXTURE_ORDER=WC-1001 "$PYTHON" server.py >"$WORK/server.log" 2>&1) &
SERVER_PID=$!
for _ in $(seq 1 50); do
  "$PYTHON" -c "import urllib.request,sys; urllib.request.urlopen('http://127.0.0.1:${PORT}/', timeout=1)" 2>/dev/null && break
  sleep 0.2
done
"$PYTHON" -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:${PORT}/', timeout=2)" \
  || { cat "$WORK/server.log" >&2; fail "fixture server did not start"; }

step "doctor --json"
deja doctor --json >"$WORK/doctor.json" || { cat "$WORK/doctor.json" >&2; fail "doctor"; }
"$PYTHON" -c 'import json,sys; d=json.load(open(sys.argv[1])); [print("  %s: %s %s" % (c.get("name"), c.get("status"), c.get("detail",""))) for c in d.get("checks", [])]' "$WORK/doctor.json" || fail "doctor --json is not JSON"

step "remember (cold verify)"
deja remember checkout --flow flows/checkout.yaml --summary >"$WORK/remember.out" 2>"$WORK/remember.err" \
  || { cat "$WORK/remember.out" "$WORK/remember.err" >&2; fail "remember"; }
grep -qE '^deja-summary v=1 .*outcome=remembered .*failure=none' "$WORK/remember.err" "$WORK/remember.out" \
  || { cat "$WORK/remember.err" >&2; fail "remember did not pass"; }

step "manifest check"
deja manifest check >"$WORK/manifest.out" 2>&1 || { cat "$WORK/manifest.out" >&2; fail "manifest check"; }

step "warm run (zero model calls, cache hit)"
deja run checkout --summary >"$WORK/run.out" 2>"$WORK/run.err" \
  || { cat "$WORK/run.out" "$WORK/run.err" >&2; fail "warm run"; }
summary="$(grep -h '^deja-summary v=1 ' "$WORK/run.err" "$WORK/run.out" | tail -1)"
echo "$summary"
[[ "$summary" == *" outcome=passed "* ]] || fail "warm run outcome"
[[ "$summary" == *" cache=hit "* ]] || fail "warm run was not a cache hit"
[[ "$summary" == *" model_calls=0 "* ]] || fail "warm run made model calls"

step "list and inspect"
deja list >"$WORK/list.out" 2>&1 || { cat "$WORK/list.out" >&2; fail "list"; }
grep -q 'checkout' "$WORK/list.out" || { cat "$WORK/list.out" >&2; fail "list does not show checkout"; }
deja inspect checkout >"$WORK/inspect.out" 2>&1 || { cat "$WORK/inspect.out" >&2; fail "inspect"; }

step "gate on the exact build"
deja gate --goals deja.walks.json --label release-smoke >"$WORK/gate.out" 2>&1 \
  || { cat "$WORK/gate.out" >&2; fail "gate"; }

step "gate refuses a changed build"
printf '\n/* changed build */\n' >>"$WORK/ws/public/app.js"
gate_rc=0
deja gate --goals deja.walks.json --label release-smoke-changed >"$WORK/gate-changed.out" 2>&1 || gate_rc=$?
[[ "$gate_rc" == 10 ]] || fail "gate on a changed build exited $gate_rc, expected 10 (gate closed)"

echo "release-smoke: PASS"
