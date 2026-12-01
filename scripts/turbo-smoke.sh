#!/usr/bin/env bash
# Drives a real `turbo` binary against a running cache server's Turborepo remote cache (/v8).
#
# It builds a two-package fixture monorepo in a scratch directory (outside any repository) and
# checks, from turbo's own output and exit codes: miss, upload, remote hit, partial hit, a
# read-only token (builds, never uploads), a bad token (builds locally, exit 0), a revoked
# token, and an unreachable server (builds locally, exit 0).
#
# Needs: bash, git, node and npm (network access to install turbo), openssl, curl.
#
# Environment:
#   TURBO_SMOKE_URL         base URL of the server, no trailing slash (required unless SERVER_BIN is set)
#   TURBO_TOKEN_SECRET      the server's TURBO_TOKEN_SECRET (at least 32 bytes), used to mint tokens
#   TURBO_SMOKE_OWNER_ID    numeric owner id of a throwaway owner (default 424242)
#   MANAGEMENT_API_KEY      optional; with it the script allowlists the owner (see below), checks
#                           usage and tests token revocation. Without it the owner must already
#                           be allowlisted with turbo=true and those checks are skipped.
#   TURBO_SMOKE_REPLACE_OWNERS=1
#                           PUT /management-api/allowed-owners REPLACES the whole list. The script
#                           only does it when this is 1; use it on a throwaway server, never on
#                           one with real owners.
#   TURBO_VERSION           npm version of turbo to test (default 2.11.13)
#   SERVER_BIN              path to the server binary: the script then starts its own throwaway
#                           server (sqlite and filesystem in a temp dir, random port, its own
#                           secret and key) and stops it at exit; the variables above are then
#                           not needed.
#
# Exit status 0 when every check passed.
set -euo pipefail

turbo_version=${TURBO_VERSION:-2.11.13}
owner_id=${TURBO_SMOKE_OWNER_ID:-424242}
work=$(mktemp -d)
server_pid=""
failures=0

cleanup() {
  if [ -n "$server_pid" ]; then kill "$server_pid" 2>/dev/null || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

pass() { printf 'ok   %s\n' "$1"; }
fail() { printf 'FAIL %s\n' "$1" >&2; failures=$((failures + 1)); }
check() { # check <description> <command...>
  local description=$1; shift
  if "$@"; then pass "$description"; else fail "$description"; fi
}

# ---- server ---------------------------------------------------------------------------------
if [ -n "${SERVER_BIN:-}" ]; then
  port=$(node -e 'const s=require("net").createServer().listen(0,()=>{console.log(s.address().port);s.close()})')
  TURBO_SMOKE_URL="http://127.0.0.1:$port"
  TURBO_TOKEN_SECRET="smoke-secret-$(openssl rand -hex 24)"
  MANAGEMENT_API_KEY="smoke-key-$(openssl rand -hex 12)"
  TURBO_SMOKE_REPLACE_OWNERS=1
  mkdir -p "$work/server"
  env -i PATH="$PATH" PORT="$port" API_BASE_URL="$TURBO_SMOKE_URL" \
    DB_DRIVER=sqlite DB_SQLITE_PATH="$work/server/db.sqlite" \
    STORAGE_DRIVER=filesystem STORAGE_FILESYSTEM_PATH="$work/server/storage" \
    TURBO_ENABLED=true TURBO_TOKEN_SECRET="$TURBO_TOKEN_SECRET" \
    MANAGEMENT_API_KEY="$MANAGEMENT_API_KEY" SKIP_TOKEN_VALIDATION=true \
    "$SERVER_BIN" >"$work/server.log" 2>&1 &
  server_pid=$!
  for _ in $(seq 1 60); do
    curl -fs "$TURBO_SMOKE_URL/health" >/dev/null 2>&1 && break
    sleep 0.5
  done
fi
: "${TURBO_SMOKE_URL:?set TURBO_SMOKE_URL or SERVER_BIN}"
: "${TURBO_TOKEN_SECRET:?set TURBO_TOKEN_SECRET}"
base=${TURBO_SMOKE_URL%/}

# ---- tokens ---------------------------------------------------------------------------------
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
# mint <mode> <epoch> <seconds until expiry>
mint() {
  local header payload signature now
  now=$(date +%s)
  header=$(printf '{"alg":"HS256","typ":"JWT"}' | b64url)
  payload=$(printf '{"iss":"zr-dashboard","aud":"zr-turbo","own":"%s","mode":"%s","ep":%s,"exp":%s,"repo":"1"}' \
    "$owner_id" "$1" "$2" "$((now + $3))" | b64url)
  signature=$(printf '%s.%s' "$header" "$payload" \
    | openssl dgst -sha256 -hmac "$TURBO_TOKEN_SECRET" -binary | b64url)
  printf '%s.%s.%s' "$header" "$payload" "$signature"
}

manage() { # manage <method> <path> [json]
  curl -fsS -X "$1" -H "x-api-key: $MANAGEMENT_API_KEY" -H 'content-type: application/json' \
    ${3:+--data "$3"} "$base/management-api$2"
}

if [ -n "${MANAGEMENT_API_KEY:-}" ]; then
  if [ "${TURBO_SMOKE_REPLACE_OWNERS:-0}" = 1 ]; then
    manage PUT /allowed-owners "{\"owners\":[{\"id\":\"$owner_id\",\"turbo\":true}]}" >/dev/null
  else
    echo "note: owner $owner_id is assumed to be allowlisted with turbo=true (TURBO_SMOKE_REPLACE_OWNERS is not 1)"
  fi
fi

# ---- the fixture monorepo -------------------------------------------------------------------
repo="$work/repo"
mkdir -p "$repo/packages/a/src" "$repo/packages/b/src"
cd "$repo"
cat >package.json <<JSON
{ "name": "smoke", "private": true, "packageManager": "npm@10.8.2",
  "workspaces": ["packages/*"], "devDependencies": { "turbo": "$turbo_version" } }
JSON
cat >turbo.json <<'JSON'
{ "tasks": { "build": { "outputs": ["dist/**"] } } }
JSON
for name in a b; do
  printf '{ "name": "%s", "version": "1.0.0", "scripts": { "build": "node build.js" } }\n' "$name" \
    >"packages/$name/package.json"
  printf 'one\n' >"packages/$name/src/input.txt"
  cat >"packages/$name/build.js" <<'JS'
const fs = require("fs");
fs.mkdirSync("dist", { recursive: true });
fs.writeFileSync("dist/out.txt", fs.readFileSync("src/input.txt", "utf8").toUpperCase());
// Some bytes, so that an upload is not trivial.
fs.writeFileSync("dist/pad.bin", Buffer.alloc(200000, 7));
JS
done
# Turbo hashes what git does not ignore; build outputs and its own logs must not be inputs.
printf 'node_modules\ndist\n.turbo\n.turbo-local-*\n' >.gitignore
git init -q .
npm install --no-audit --no-fund --loglevel=error >/dev/null
turbo=$repo/node_modules/.bin/turbo
"$turbo" --version | sed 's/^/turbo /'

export TURBO_TELEMETRY_DISABLED=1 DO_NOT_TRACK=1 TURBO_NO_UPDATE_NOTIFIER=1 TURBO_DAEMON=false

run_count=0
# run_build <api> <token>: writes turbo's output to $work/last.log and its exit status to
# $status. Every run uses a fresh local cache directory and no leftover outputs, so only the
# remote cache can hit.
status=0
run_build() {
  run_count=$((run_count + 1))
  rm -rf packages/a/dist packages/b/dist
  status=0
  TURBO_API=$1 TURBO_TOKEN=$2 TURBO_TEAM=zr TURBO_REMOTE_CACHE_TIMEOUT=5 \
    "$turbo" run build --cache-dir=".turbo-local-$run_count" >"$work/last.log" 2>&1 || status=$?
}
cached_line() { grep -E 'Cached:' "$work/last.log" | head -1 | sed 's/^ *//'; }
cached() { cached_line | grep -qE "Cached: +$1 cached, $2 total"; }

rw=$(mint rw 0 3600)
ro=$(mint ro 0 3600)

# 1. cold: nothing anywhere, builds both and uploads them
check "server answers /v8/artifacts/status for a valid token" \
  curl -fs -H "Authorization: Bearer $rw" "$base/v8/artifacts/status"
run_build "$base" "$rw"
check "cold run exits 0" test "$status" -eq 0
check "cold run: 0 cached, 2 total ($(cached_line))" cached 0 2
sleep 1 # uploads are asynchronous; turbo waits for them, this is only a margin

# 2. warm: a new local cache directory, so the only source is the remote cache
run_build "$base" "$rw"
check "warm run exits 0" test "$status" -eq 0
check "warm run: 2 cached, 2 total ($(cached_line))" cached 2 2

# 3. partial: one package changes
printf 'two\n' >packages/b/src/input.txt
run_build "$base" "$rw"
check "partial run exits 0" test "$status" -eq 0
check "partial run: 1 cached, 2 total ($(cached_line))" cached 1 2

# 4. read-only token: reads, builds what is missing, never uploads
printf 'three\n' >packages/b/src/input.txt
run_build "$base" "$ro"
check "read-only run exits 0" test "$status" -eq 0
check "read-only run reads: 1 cached, 2 total ($(cached_line))" cached 1 2
run_build "$base" "$ro"
check "read-only run did not upload: still 1 cached, 2 total ($(cached_line))" cached 1 2
run_build "$base" "$rw"
check "read-write run after it builds and uploads: 1 cached, 2 total ($(cached_line))" cached 1 2
run_build "$base" "$ro"
check "read-only run now hits what rw stored: 2 cached, 2 total ($(cached_line))" cached 2 2

# 5. a bad token: remote is refused, the build still passes locally
run_build "$base" "not-a-token"
check "bad token: build exits 0" test "$status" -eq 0
check "bad token: built locally, 0 cached ($(cached_line))" cached 0 2
expired=$(mint rw 0 -60)
run_build "$base" "$expired"
check "expired token: build exits 0" test "$status" -eq 0
check "expired token: built locally, 0 cached ($(cached_line))" cached 0 2

# 6. a server that is not there
started=$(date +%s)
run_build "http://127.0.0.1:1" "$rw"
check "unreachable server: build exits 0" test "$status" -eq 0
check "unreachable server: built locally, 0 cached ($(cached_line))" cached 0 2
echo "info unreachable server added about $(( $(date +%s) - started )) s"

# 7. revocation: the old token stops working, a new epoch works
if [ -n "${MANAGEMENT_API_KEY:-}" ]; then
  usage=$(manage GET "/turbo/usage?ownerId=$owner_id")
  check "usage lists stored artifacts" bash -c '[[ "$1" == *"\"artifacts\":"* && "$1" != *"\"artifacts\":0,"* ]]' _ "$usage"
  revoked=$(manage POST /turbo/revoke "{\"ownerId\":\"$owner_id\"}")
  epoch=$(printf '%s' "$revoked" | sed -E 's/.*"turboEpoch":([0-9]+).*/\1/')
  run_build "$base" "$rw"
  check "revoked token: build exits 0" test "$status" -eq 0
  check "revoked token: built locally, 0 cached ($(cached_line))" cached 0 2
  run_build "$base" "$(mint rw "$epoch" 3600)"
  check "token of the new epoch hits again: 2 cached, 2 total ($(cached_line))" cached 2 2
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed; last turbo output:" >&2
  sed 's/^/  | /' "$work/last.log" >&2
  [ -f "$work/server.log" ] && tail -20 "$work/server.log" | sed 's/^/  srv| /' >&2
  exit 1
fi
echo "all checks passed"
