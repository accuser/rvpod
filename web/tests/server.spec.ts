import { expect, test } from "@playwright/test";

test("the dev server answers a malformed URL with 400 and keeps serving", async ({ request }) => {
  const bad = await request.get("/assets/%");
  expect(bad.status()).toBe(400);
  const dist = await request.get("/dist/%E0%A4%A");
  expect(dist.status()).toBe(400);
  // Still up, and still refusing what it should.
  expect((await request.get("/")).status()).toBe(200);
  expect((await request.get("/assets/..%2Fpackage.json")).status()).toBe(404);
  expect((await request.get("/assets/rootfs.ext4")).status()).toBe(404);
  // The disk route serves the manifest and hash-named chunks, and nothing else.
  expect((await request.get("/disk/manifest.json")).status()).toBe(200);
  expect((await request.get("/disk/%")).status()).toBe(400);
  expect((await request.get("/disk/..%2Fmanifest.json")).status()).toBe(404);
  expect((await request.get("/disk/chunks/..%2F..%2Frootfs%2Fmanifest.json")).status()).toBe(404);
  expect((await request.get("/disk/chunks/not-a-hash")).status()).toBe(404);
  expect((await request.get("/disk/chunks/" + "0".repeat(64))).status()).toBe(404);
});
