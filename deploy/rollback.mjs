// Rolls the Worker back after a failed post-deploy smoke test, but only if
// production is still what this run deployed.
//
//   CLOUDFLARE_API_TOKEN=… CLOUDFLARE_ACCOUNT_ID=… node deploy/rollback.mjs --version <version id>
//
// `--version` is the Worker version this run's `wrangler deploy` made (from its
// output file). The script asks wrangler for the Worker's deployments
// (`wrangler deployments list --json`, oldest first), and rolls back, with
// `wrangler rollback <previous version>`, only if the newest deployment is
// that version at 100%. If something newer has been deployed since (another
// run, or a person), it does nothing: undoing that would be the wrong thing.
// It rolls back to the version that was live just before this one, which is
// the previous release, since a version carries its `RELEASE_ID`. If there is
// no earlier deployment (the first ever) there is nothing to go back to, and
// it says so. It does not fail the job: the smoke test's failure is what
// turns the workflow red.

import { execFileSync } from "node:child_process";
import { appendFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));

/** The version a deployment sends all its traffic to, or undefined if it is split. */
function sole(deployment) {
  const versions = deployment?.versions;
  if (!Array.isArray(versions) || versions.length !== 1 || versions[0].percentage !== 100) return undefined;
  return versions[0].version_id;
}

/**
 * What to do, given the deployments (oldest first) and the version this run made.
 * Returns `{ action: "rollback", to }` or `{ action: "skip", reason }`.
 */
export function planRollback(deployments, ours) {
  if (!Array.isArray(deployments) || deployments.length === 0) return { action: "skip", reason: "wrangler listed no deployments" };
  const live = sole(deployments.at(-1));
  if (live !== ours) {
    return { action: "skip", reason: `production is no longer the version this run deployed (it is ${live ?? "a split deployment"}, not ${ours}), so it was left alone` };
  }
  const previous = deployments.length > 1 ? sole(deployments.at(-2)) : undefined;
  if (previous === undefined) return { action: "skip", reason: "there is no earlier deployment to go back to (this was the first), so the broken release is still live" };
  if (previous === ours) return { action: "skip", reason: "the earlier deployment is the same version" };
  return { action: "rollback", to: previous };
}

function main() {
  const args = process.argv.slice(2);
  const at = args.indexOf("--version");
  const ours = at >= 0 ? args[at + 1] : undefined;
  if (!ours) {
    console.error("usage: rollback.mjs --version <Worker version id>");
    process.exit(2);
  }
  const worker = resolve(here, "worker");
  const wrangler = (...a) => execFileSync("npx", ["wrangler", ...a], { cwd: worker, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
  const summary = (text) => {
    console.log(text);
    if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${text}\n`);
  };

  const deployments = JSON.parse(wrangler("deployments", "list", "--json"));
  const plan = planRollback(deployments, ours);
  if (plan.action === "skip") {
    summary(`### Not rolled back\n${plan.reason}.`);
    return;
  }
  wrangler("rollback", plan.to, "--yes", "--message", `Smoke test failed on version ${ours}`);
  summary(`### Rolled back\nThe smoke test failed on version \`${ours}\`, so the Worker was rolled back to version \`${plan.to}\`, the deployment before it.`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
