// Puts a staged release into the local R2 that `wrangler dev` uses, so the
// Worker can be run on this machine with the real objects:
//
//   node deploy/stage.mjs
//   cd deploy/worker
//   node scripts/seed-local.mjs            # writes .wrangler/state/v3/
//   npx wrangler dev --var RELEASE_ID:$(node -p "require('../../target/deploy/plan.json').releaseId")
//
// It binds the config's bucket the way `wrangler dev` does (`getPlatformProxy`)
// and writes every object of the plan to it.

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { getPlatformProxy } from "wrangler";

const here = dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const option = (name, fallback) => (args.includes(name) ? args[args.indexOf(name) + 1] : fallback);
const planFile = resolve(option("--plan", resolve(here, "../../../target/deploy/plan.json")));
const persist = resolve(option("--persist-to", resolve(here, "../.wrangler/state/v3")));
const repo = resolve(here, "../../..");
const plan = JSON.parse(readFileSync(planFile, "utf8"));

// `getPlatformProxy` binds the config's R2 bucket to the local one that
// `wrangler dev --persist-to <dir>` reads.
const proxy = await getPlatformProxy({ configPath: resolve(here, "../wrangler.jsonc"), persist: { path: persist } });
try {
  for (const object of plan.objects) {
    await proxy.env.BUCKET.put(object.key, readFileSync(resolve(repo, object.file)));
  }
  console.log(`seeded ${plan.objects.length} objects of release ${plan.releaseId} into ${persist}`);
} finally {
  await proxy.dispose();
}
