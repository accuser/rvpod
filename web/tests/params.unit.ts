import assert from "node:assert/strict";
import { test } from "node:test";

import { resolveParams, type PageFacts } from "../src/params.ts";

/** A page at `url`, with the given meta tags. */
function page(url: string, meta: Record<string, string> = {}): PageFacts {
  const u = new URL(url);
  return { search: u.search, hostname: u.hostname, origin: u.origin, href: u.href, meta: (n) => meta[n] };
}

const EVIL = "?base=https://attacker.example/x/&kernel=https://attacker.example/Image&disk=https://attacker.example/m.json";
const HOOKS = "&crash=1&stopafterrestore=1&fetchtimeout=1&machine=x&ram=64&snapshotcheck=skip&waitasync=off&transport=messages&boot=initramfs&reseedfail=1&traprestore=1";

test("a deployed page reads nothing from its address but ?snapshot=off", () => {
  const p = resolveParams(page(`https://site.example/${EVIL}${HOOKS}&snapshot=off`));
  assert.equal(p.mode, "deployed");
  for (const name of ["base", "kernel", "disk", "crash", "stopafterrestore", "fetchtimeout", "machine", "ram", "snapshotcheck", "waitasync", "transport", "boot", "reseedfail", "traprestore"]) {
    assert.equal(p.get(name), null, name);
    assert.ok(p.ignored.includes(name), name);
  }
  assert.equal(p.get("snapshot"), "off");
  assert.equal(p.ignored.includes("snapshot"), false);
});

test("?snapshot= with a URL is not public on a deployed page", () => {
  const p = resolveParams(page("https://site.example/?snapshot=https://attacker.example/snapshot.json"));
  assert.equal(p.get("snapshot"), null);
  assert.deepEqual(p.ignored, ["snapshot"]);
});

test("a *.localhost name and a lookalike host are not this machine", () => {
  for (const host of ["https://rvpod.localhost/", "https://localhost.example/", "https://127.0.0.1.example/"]) {
    const p = resolveParams(page(`${host}?ram=64`));
    assert.equal(p.mode, "deployed", host);
    assert.equal(p.get("ram"), null, host);
  }
});

test("a page on this machine reads its address, but only names assets on allowed origins", () => {
  for (const host of ["http://localhost:4173/", "http://127.0.0.1:4173/", "http://[::1]:4173/"]) {
    const p = resolveParams(page(`${host}?ram=64&crash=1&base=/mirror/&disk=https://attacker.example/m.json`));
    assert.equal(p.mode, "dev-host", host);
    assert.equal(p.get("ram"), "64");
    assert.equal(p.get("crash"), "1");
    assert.equal(p.get("base"), "/mirror/", "the page's own origin");
    assert.equal(p.get("disk"), null, "another origin");
    assert.deepEqual(p.ignored, ["disk"]);
  }
});

test("a deployed page can say it is a development page, and list the origins it trusts", () => {
  const meta = { "rvpod-dev": "1", "rvpod-base-allow": "https://cdn.example, https://other.example" };
  const p = resolveParams(page("https://staging.example/?base=https://cdn.example/rvpod&kernel=https://attacker.example/Image&ram=64", meta));
  assert.equal(p.mode, "dev-meta");
  assert.equal(p.get("base"), "https://cdn.example/rvpod");
  assert.equal(p.get("kernel"), null);
  assert.equal(p.get("ram"), "64");
  // Without the dev flag the allow-list alone does not open the address.
  const q = resolveParams(page("https://site.example/?base=https://cdn.example/rvpod", { "rvpod-base-allow": "https://cdn.example" }));
  assert.equal(q.get("base"), null);
});

test("malformed URLs are ignored, not thrown", () => {
  const p = resolveParams(page("http://localhost:4173/?base=http://[bad"));
  assert.equal(p.get("base"), null);
});

test("?network=off is public (it only takes something away); ?netallow= and other values are not", () => {
  const off = resolveParams(page("https://site.example/?network=off&netallow=evil.example:443"));
  assert.equal(off.get("network"), "off");
  assert.equal(off.get("netallow"), null, "no names added to the guest's allow-list from a link");
  assert.deepEqual(off.ignored, ["netallow"]);
  const on = resolveParams(page("https://site.example/?network=on"));
  assert.equal(on.get("network"), null);
  // On a development page the tests may add names.
  const dev = resolveParams(page("http://127.0.0.1:4173/?netallow=fetch.test:80"));
  assert.equal(dev.get("netallow"), "fetch.test:80");
});
