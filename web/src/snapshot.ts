/**
 * Deciding whether a snapshot may be restored, and saying why not.
 *
 * `rvpod snapshot --json` writes a small descriptor beside every snapshot
 * (`snapshot.json`). The worker reads it first, before it has fetched the
 * snapshot, and checks it against the machine it has made, in a fixed order
 * (the first that fails is the reason shown): the emulator's identity, the
 * root disk's identity, RAM, and finally what the disk's overlay holds. A
 * snapshot that cannot be restored is never downloaded.
 *
 * The descriptor is a hint that saves a download. It is never what the
 * restore trusts: the snapshot's own header, layout and disk records are
 * checked again by the Rust decoder, and the file's SHA-256 is checked
 * against the descriptor's before the decoder sees a byte. These are pure
 * functions so that the order and the wording are tested without a browser
 * (`tests/snapshot.unit.ts`).
 */

import type { ColdReason, RamCheck } from "./protocol.ts";

export const DESCRIPTOR_FORMAT = 1;

/** `snapshot.json`, as `rvpod snapshot --json` writes it. */
export interface Descriptor {
  format: number;
  /** The snapshot's name, relative to the descriptor. */
  file: string;
  bytes: number;
  /** Lower-case hex. */
  sha256: string;
  /** The emulator version string, for people. */
  emulator: string;
  /** The compared part of it (`STATE_IDENTITY`). */
  identity: string;
  ramMiB: number;
  disks: { slot: number; id: string; size: number; overlayBlocks: number }[];
  /**
   * A container the snapshot was taken with running (`rvpod snapshot
   * --container`): its session, and the terminal's contents then.
   */
  container?: { name: string; bundle: string; session: number; screen: Uint8Array };
}

/** Bytes from base64, which the descriptor holds a terminal's contents in. */
function fromBase64(text: string): Uint8Array {
  const binary = atob(text);
  return Uint8Array.from(binary, (c) => c.charCodeAt(0));
}

/** Reads a descriptor, refusing anything that is not one. */
export function parseDescriptor(text: string): Descriptor {
  const value: unknown = JSON.parse(text);
  if (typeof value !== "object" || value === null) throw new Error("not an object");
  const d = value as Record<string, unknown>;
  const str = (name: string): string => {
    const field = d[name];
    if (typeof field !== "string" || field === "") throw new Error(`${name} is missing`);
    return field;
  };
  const num = (name: string): number => {
    const field = d[name];
    if (typeof field !== "number" || !Number.isSafeInteger(field) || field < 0) throw new Error(`${name} is missing`);
    return field;
  };
  if (d["format"] !== DESCRIPTOR_FORMAT) throw new Error(`format ${String(d["format"])} is not ${DESCRIPTOR_FORMAT}`);
  const file = str("file");
  // The file is beside the descriptor: a name, not a path or another site.
  if (!/^[A-Za-z0-9._-]+$/.test(file) || file.startsWith(".")) throw new Error("file is not a plain name");
  const sha256 = str("sha256");
  if (!/^[0-9a-f]{64}$/.test(sha256)) throw new Error("sha256 is not 64 hex digits");
  const disks = d["disks"];
  if (!Array.isArray(disks)) throw new Error("disks is missing");
  let container: Descriptor["container"];
  const raw = d["container"];
  if (raw !== undefined) {
    const c = (raw ?? {}) as Record<string, unknown>;
    if (
      typeof c["name"] !== "string" ||
      typeof c["bundle"] !== "string" ||
      typeof c["session"] !== "number" ||
      typeof c["screen"] !== "string"
    ) {
      throw new Error("container is malformed");
    }
    container = { name: c["name"], bundle: c["bundle"], session: c["session"], screen: fromBase64(c["screen"]) };
  }
  return {
    format: DESCRIPTOR_FORMAT,
    ...(container ? { container } : {}),
    file,
    bytes: num("bytes"),
    sha256,
    emulator: str("emulator"),
    identity: str("identity"),
    ramMiB: num("ramMiB"),
    disks: disks.map((entry: unknown) => {
      const e = (entry ?? {}) as Record<string, unknown>;
      if (typeof e["id"] !== "string" || typeof e["slot"] !== "number" || typeof e["size"] !== "number") {
        throw new Error("a disk entry is malformed");
      }
      return {
        slot: e["slot"],
        id: e["id"],
        size: e["size"],
        overlayBlocks: typeof e["overlayBlocks"] === "number" ? e["overlayBlocks"] : 0,
      };
    }),
  };
}

/** What `WebVm.overlayState` returns. */
export type OverlayState = "empty" | "imported" | "used";

/** What the machine the worker has made looks like. */
export interface Machine {
  /** `stateIdentity()` of the wasm module. */
  identity: string;
  /** The root disk's manifest id, in hex. */
  diskId: string;
  /** The image disk's, if the machine has one. */
  imageId?: string;
  ramMiB: number;
  overlay: OverlayState;
}

/** A reason to cold boot, with the detail that goes with it. */
export interface Refusal {
  reason: ColdReason;
  detail: string;
}

/**
 * Whether a machine can restore `descriptor`'s snapshot: `undefined` if it
 * can, else the first reason it cannot, in the order identity, disk, RAM,
 * overlay.
 */
export function refusal(descriptor: Descriptor, machine: Machine): Refusal | undefined {
  if (descriptor.identity !== machine.identity) {
    return {
      reason: "identity",
      detail: `the snapshot is from another build of the emulator (${descriptor.identity}, this is ${machine.identity})`,
    };
  }
  // The root disk is the machine's first virtio-blk, in slot 0; an image
  // disk, if there is one, the second, in slot 1. Both are part of the layout.
  const wanted = machine.imageId === undefined ? 1 : 2;
  const disk = descriptor.disks.find((d) => d.slot === 0);
  if (descriptor.disks.length !== wanted || !disk) {
    return {
      reason: "disk",
      detail:
        wanted === 1
          ? "the snapshot is not of a machine with one root disk"
          : "the snapshot is not of a machine with a root disk and an image disk",
    };
  }
  if (disk.id !== machine.diskId) {
    return {
      reason: "disk",
      detail: `the snapshot was taken against another root disk (${disk.id.slice(0, 12)}…, this is ${machine.diskId.slice(0, 12)}…)`,
    };
  }
  if (machine.imageId !== undefined) {
    const image = descriptor.disks.find((d) => d.slot === 1);
    if (!image || image.id !== machine.imageId) {
      return {
        reason: "disk",
        detail: `the snapshot was taken against another image disk (${image?.id.slice(0, 12) ?? "none"}…, this is ${machine.imageId.slice(0, 12)}…)`,
      };
    }
  }
  if (descriptor.ramMiB !== machine.ramMiB) {
    return {
      reason: "ram",
      detail: `the snapshot was taken with ${descriptor.ramMiB} MiB of RAM, and this machine has ${machine.ramMiB} MiB`,
    };
  }
  if (machine.overlay === "used") {
    return {
      reason: "overlay-in-use",
      detail:
        "the disk holds changes from an earlier session, which a snapshot would discard: they are kept. " +
        "Reset starts from a clean disk, and restores",
    };
  }
  return undefined;
}

/** The note the page shows for a cold boot. */
export function coldNote(reason: ColdReason, detail?: string): string {
  const why: Record<ColdReason, string> = {
    disabled: "snapshots are turned off (?snapshot=off)",
    "no-disk": "no root disk, so no snapshot",
    unavailable: "no snapshot is published for this build",
    identity: "the snapshot is from another build of the emulator",
    disk: "the snapshot is of another root disk",
    ram: "the snapshot was taken with another amount of RAM",
    "overlay-in-use": "the disk holds changes from an earlier session, which are kept",
    damaged: "the snapshot is damaged",
    "restore-failed": "the snapshot could not be restored",
    "reseed-failed": "the restored guest could not be reseeded",
  };
  const base = `cold boot: ${why[reason]}`;
  return detail && detail !== why[reason] ? `${base} (${detail})` : base;
}

/** How a `?snapshotcheck=` value or the default maps to Rust's mode. */
export function ramCheckCode(check: RamCheck): number {
  return check === "two-pass" ? 0 : check === "retain" ? 1 : 2;
}

/** Maps the Rust failure kind (`RestoreKind::name`) to a reason. */
export function reasonOfKind(kind: string): ColdReason {
  switch (kind) {
    case "identity":
      return "identity";
    case "disk":
      return "disk";
    case "layout":
      return "ram";
    case "overlay-in-use":
      return "overlay-in-use";
    case "damaged":
      return "damaged";
    default:
      return "restore-failed";
  }
}

/** Lower-case hex of `bytes`. */
export function hex(bytes: ArrayBuffer): string {
  return Array.from(new Uint8Array(bytes), (b) => b.toString(16).padStart(2, "0")).join("");
}
