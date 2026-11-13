#!/usr/bin/env bash
# Boots a staged release before anything is published: serves it with the
# Worker under `wrangler dev` (a local R2 seeded from the plan), and runs the
# deployment smoke test (`npm run test:deployed`, Chromium) against it. It
# checks what the post-deploy test checks (headers, the Content-Security-Policy,
# cross-origin isolation, a first visit, a warm restore from the snapshot) on
# the very objects that will be uploaded, so a snapshot the wasm cannot
# restore, a wrong content type or a missing object fails the build and not
# the live site.
#
#   node deploy/stage.mjs && bash deploy/check-local.sh
#
# The address is 127.0.0.2, which Chromium treats as a secure context but the
# page does not treat as a developer's machine (`localhost`, `127.0.0.1`), so
# the page runs with the parameter rules of a deployment. Needs Chromium for
# Playwright (`npx playwright install chromium` in web/) and `npm ci` in both
# web/ and deploy/worker/.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
port=${PORT:-8787}
log=${TMPDIR:-/tmp}/rvpod-wrangler-dev.log
id=$(node -p "require('$root/target/deploy/plan.json').releaseId")

cd "$root/deploy/worker"
rm -rf .wrangler/state
node scripts/seed-local.mjs

# Its own session, so that wrangler and the runtime under it are stopped together.
setsid npx wrangler dev --port "$port" --ip 0.0.0.0 --persist-to .wrangler/state --var "RELEASE_ID:$id" >"$log" 2>&1 &
dev=$!
trap 'kill -- -"$dev" 2>/dev/null || true' EXIT

for _ in $(seq 1 60); do
    if curl -fsS "http://127.0.0.2:$port/" 2>/dev/null | grep -q "/r/$id/"; then
        ready=1
        break
    fi
    sleep 1
done
if [ -z "${ready:-}" ]; then
    echo "wrangler dev did not serve release $id within 60 s; its log:" >&2
    tail -n 30 "$log" >&2
    exit 1
fi

cd "$root/web"
RVPOD_URL="http://127.0.0.2:$port" npm run test:deployed
