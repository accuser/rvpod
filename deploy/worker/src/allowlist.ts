/**
 * The relay's allow-list: which names, on which ports, a guest may reach.
 *
 * This is a copy of `crates/rvpod-relay-protocol/allowlist.txt`, which the
 * Rust crates read and which is the reference. `test/relay.test.ts` parses
 * that file and fails if this list differs from it in any rule, so change both
 * together. (A Worker cannot read a file outside its bundle at run time, and
 * bundling the text would make the list a thing the build could silently
 * change; a copy that a test pins is the plainer thing.)
 */

export interface Rule {
  /** An exact name, or `.suffix`: every name below the suffix, never the suffix itself. */
  pattern: string;
  ports: number[];
}

export const RULES: readonly Rule[] = [
  { pattern: "pypi.org", ports: [443] },
  { pattern: "files.pythonhosted.org", ports: [443] },
  { pattern: "github.com", ports: [443] },
  { pattern: "codeload.github.com", ports: [443] },
  { pattern: "objects.githubusercontent.com", ports: [443] },
  { pattern: "dl-cdn.alpinelinux.org", ports: [443] },
];

/**
 * True when `name` is a hostname in the one canonical spelling the relay
 * accepts (the same rules as `canonical_name` in `rvpod-relay-protocol`):
 * lower case ASCII letters, digits and hyphens in labels of 1 to 63
 * characters that neither start nor end with a hyphen, single dots between
 * them, at most 253 characters, no trailing dot, at least two labels, and a
 * last label that is neither all digits nor hexadecimal (`0x7f`), so that no
 * address, in any notation, is a name.
 */
export function isCanonicalName(name: string): boolean {
  if (name.length === 0 || name.length > 253) return false;
  const labels = name.split(".");
  for (const label of labels) {
    if (label.length === 0 || label.length > 63) return false;
    if (label.startsWith("-") || label.endsWith("-")) return false;
    if (!/^[a-z0-9-]+$/.test(label)) return false;
  }
  const last = labels[labels.length - 1] ?? "";
  const numeric = /^[0-9]+$/.test(last) || /^0x[0-9a-fA-F]*$/.test(last);
  return labels.length >= 2 && !numeric;
}

function covers(rule: Rule, name: string): boolean {
  if (!rule.pattern.startsWith(".")) return rule.pattern === name;
  const suffix = rule.pattern.slice(1);
  return name.length > suffix.length + 1 && name.endsWith(`.${suffix}`);
}

/** Whether a connection to `name` on `port` is allowed. */
export function allows(name: string, port: number, rules: readonly Rule[] = RULES): boolean {
  return isCanonicalName(name) && rules.some((rule) => covers(rule, name) && rule.ports.includes(port));
}
