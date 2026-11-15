import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { coldNote, type Descriptor, hex, parseDescriptor, reasonOfKind, refusal } from "../src/snapshot.ts";

const here = dirname(fileURLToPath(import.meta.url));

const ID = "ab".repeat(32);
const descriptor: Descriptor = {
  format: 1,
  file: "snapshot.bin",
  bytes: 2_841_668,
  sha256: "cd".repeat(32),
  emulator: "79a792f0cef8e17d 0.0.1+e5ab6efe1407",
  identity: "79a792f0cef8e17d",
  ramMiB: 256,
  disks: [{ slot: 0, id: ID, size: 268_435_456, overlayBlocks: 21 }],
};
const machine = { identity: "79a792f0cef8e17d", diskId: ID, ramMiB: 256, overlay: "empty" as const };

test("a snapshot that fits is restored, over an empty or a restored overlay", () => {
  assert.equal(refusal(descriptor, machine), undefined);
  assert.equal(refusal(descriptor, { ...machine, overlay: "imported" }), undefined);
});

test("the reasons come in the order identity, disk, RAM, overlay", () => {
  const everything = { identity: "other", diskId: "other", ramMiB: 128, overlay: "used" as const };
  assert.equal(refusal(descriptor, everything)?.reason, "identity");
  assert.equal(refusal(descriptor, { ...everything, identity: machine.identity })?.reason, "disk");
  assert.equal(refusal(descriptor, { ...everything, identity: machine.identity, diskId: ID })?.reason, "ram");
  assert.equal(refusal(descriptor, { ...machine, overlay: "used" })?.reason, "overlay-in-use");
});

test("a snapshot of a machine without exactly one root disk in slot 0 is refused", () => {
  assert.equal(refusal({ ...descriptor, disks: [] }, machine)?.reason, "disk");
  const two = [...descriptor.disks, { slot: 1, id: ID, size: 1, overlayBlocks: 0 }];
  assert.equal(refusal({ ...descriptor, disks: two }, machine)?.reason, "disk");
  assert.equal(refusal({ ...descriptor, disks: [{ ...descriptor.disks[0]!, slot: 1 }] }, machine)?.reason, "disk");
});

test("a descriptor is parsed strictly", () => {
  const text = JSON.stringify(descriptor);
  assert.deepEqual(parseDescriptor(text), descriptor);
  const bad = (change: Record<string, unknown>) => () => parseDescriptor(JSON.stringify({ ...descriptor, ...change }));
  assert.throws(bad({ format: 2 }));
  assert.throws(bad({ sha256: "XYZ" }));
  assert.throws(bad({ bytes: -1 }));
  assert.throws(bad({ bytes: "many" }));
  assert.throws(bad({ identity: "" }));
  // The file is a name beside the descriptor, not a path or a URL.
  assert.throws(bad({ file: "../snapshot.bin" }));
  assert.throws(bad({ file: "https://elsewhere.example/snapshot.bin" }));
  assert.throws(bad({ file: ".hidden" }));
  assert.throws(bad({ disks: "none" }));
  assert.throws(bad({ disks: [{ slot: 0 }] }));
  assert.throws(() => parseDescriptor("[]"));
  assert.throws(() => parseDescriptor("not json"));
});

test("every reason has a note, and the Rust failure kinds map to reasons", () => {
  for (const reason of [
    "disabled",
    "no-disk",
    "unavailable",
    "identity",
    "disk",
    "ram",
    "overlay-in-use",
    "damaged",
    "restore-failed",
    "reseed-failed",
  ] as const) {
    assert.match(coldNote(reason), /^cold boot: /);
  }
  assert.match(coldNote("damaged", "a checksum"), /\(a checksum\)$/);
  assert.equal(reasonOfKind("identity"), "identity");
  assert.equal(reasonOfKind("layout"), "ram");
  assert.equal(reasonOfKind("overlay-in-use"), "overlay-in-use");
  assert.equal(reasonOfKind("storage"), "restore-failed");
  assert.equal(reasonOfKind("whatever"), "restore-failed");
});

test("hex is lower-case and padded", () => {
  assert.equal(hex(new Uint8Array([0, 1, 171, 255]).buffer), "0001abff");
});

test("the snapshot script builds the machine the page boots", () => {
  const script = readFileSync(join(here, "..", "..", "scripts", "build-snapshot.sh"), "utf8");
  const page = readFileSync(join(here, "..", "src", "main.ts"), "utf8");
  const cmdline = /^CMDLINE="(.*)"$/m.exec(script)?.[1];
  assert.ok(cmdline, "CMDLINE in build-snapshot.sh");
  assert.ok(page.includes(`const DISK_CMDLINE = "${cmdline}"`), "DISK_CMDLINE in main.ts differs from the script's");
  const ram = /^RAM_MIB=(\d+)$/m.exec(script)?.[1];
  assert.ok(ram, "RAM_MIB in build-snapshot.sh");
  assert.ok(page.includes(`(fromDisk ? ${ram} : `), "the page's RAM for a disk boot differs from the script's");
});

test("a machine with an image disk restores only a snapshot taken with that image's disk as its second", () => {
  const IMAGE = "ef".repeat(32);
  const withImage = { ...machine, imageId: IMAGE };
  const two = [...descriptor.disks, { slot: 1, id: IMAGE, size: 1 << 20, overlayBlocks: 0 }];
  assert.equal(refusal({ ...descriptor, disks: two }, withImage), undefined);
  // The root disk's snapshot is not this machine's, nor is this one the root disk's.
  assert.equal(refusal(descriptor, withImage)?.reason, "disk");
  assert.equal(refusal({ ...descriptor, disks: two }, machine)?.reason, "disk");
  // Another image.
  const other = [...descriptor.disks, { slot: 1, id: ID, size: 1 << 20, overlayBlocks: 0 }];
  assert.match(refusal({ ...descriptor, disks: other }, withImage)?.detail ?? "", /another image disk/);
});

test("a descriptor's container carries its terminal's contents, from base64", () => {
  const text = JSON.stringify({
    ...descriptor,
    container: { name: "image", bundle: "/run/image/bundle", session: 1, screen: btoa(">>> ") },
  });
  const parsed = parseDescriptor(text);
  assert.equal(parsed.container?.session, 1);
  assert.equal(new TextDecoder().decode(parsed.container?.screen), ">>> ");
  assert.throws(() => parseDescriptor(JSON.stringify({ ...descriptor, container: { name: "image" } })));
});

test("the image snapshot script builds the machine the page boots with an image", () => {
  const script = readFileSync(join(here, "..", "..", "scripts", "build-image-web.sh"), "utf8");
  const page = readFileSync(join(here, "..", "src", "main.ts"), "utf8");
  const cmdline = /^CMDLINE="(.*)"$/m.exec(script)?.[1];
  assert.ok(cmdline, "CMDLINE in build-image-web.sh");
  assert.ok(page.includes(`const DISK_CMDLINE = "${cmdline}"`), "DISK_CMDLINE in main.ts differs from build-image-web.sh's");
  const ram = /^RAM_MIB=(\d+)$/m.exec(script)?.[1];
  assert.ok(ram, "RAM_MIB in build-image-web.sh");
  assert.ok(page.includes(`(fromDisk ? ${ram} : `), "the page's RAM for a disk boot differs from build-image-web.sh's");
});
