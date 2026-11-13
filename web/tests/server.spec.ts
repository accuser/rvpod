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
});
