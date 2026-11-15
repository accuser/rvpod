/**
 * What the page takes from its address, and from whom.
 *
 * A link is written by someone else. If `?base=https://elsewhere/` could point
 * the page at another origin's kernel, disk and snapshot, then a link to the
 * real site would boot a machine the link's author built, inside a page that
 * looks like the site's. So on a deployment the page is configured only by
 * the page itself, through `<meta>` tags the deploy controls, and the address
 * is read only in two cases:
 *
 * - the page is served from this machine (`localhost`, `127.0.0.1`, `[::1]`),
 *   which is a developer's and the tests' case; or
 * - the page's own `<meta name="rvpod-dev" content="1">` says it is a
 *   development page.
 *
 * Even then a URL that names assets (`base`, `kernel`, `disk`, `snapshot`)
 * must be on the page's own origin or one listed in
 * `<meta name="rvpod-base-allow" content="https://a.example https://b.example">`.
 *
 * The one parameter that is always read is `?snapshot=off`: it can only turn
 * the optimisation off for the visitor who follows the link, it names no
 * asset and it changes nothing the user has kept. Nothing else is public.
 *
 * This is a pure function of its inputs so that the rule is tested without a
 * browser (`tests/params.unit.ts`).
 */

/** The page, as far as the rule needs to know it. */
export interface PageFacts {
  /** `location.search`. */
  search: string;
  /** `location.hostname`. */
  hostname: string;
  /** `location.origin`, and the base for relative URLs. */
  origin: string;
  /** `location.href`. */
  href: string;
  /** The content of the `<meta>` tags, by name (missing: `undefined`). */
  meta: (name: string) => string | undefined;
}

/** The parameters, after the rule has been applied. */
export interface PageParams {
  /** Reads any other parameter: `null` unless the rule allows it. */
  get(name: string): string | null;
  has(name: string): boolean;
  /** Why the address is or is not honoured, for the page to show. */
  mode: "dev-host" | "dev-meta" | "deployed";
  /** Parameters that were present and ignored, in order, for the page to say so. */
  ignored: string[];
}

const LOOPBACK = new Set(["localhost", "127.0.0.1", "[::1]", "::1"]);

/** The asset parameters, which must name allowed origins even in dev mode. */
export const ASSET_PARAMS = ["base", "kernel", "disk", "snapshot", "image"] as const;

/** Parameters that stay public whatever the mode, with the only value each takes. */
const PUBLIC: Record<string, string> = { snapshot: "off" };

export function resolveParams(page: PageFacts): PageParams {
  const raw = new URLSearchParams(page.search);
  const dev = LOOPBACK.has(page.hostname) ? "dev-host" : page.meta("rvpod-dev") === "1" ? "dev-meta" : undefined;
  const allowed = new Set(
    [page.origin, ...(page.meta("rvpod-base-allow") ?? "").split(/[\s,]+/)]
      .filter((s) => s !== "")
      .map((s) => {
        try {
          return new URL(s).origin;
        } catch {
          return "";
        }
      }),
  );
  const onAllowedOrigin = (value: string): boolean => {
    try {
      return allowed.has(new URL(value, page.href).origin);
    } catch {
      return false;
    }
  };

  const ignored: string[] = [];
  const honoured = new Map<string, string>();
  for (const [name, value] of raw) {
    if (honoured.has(name)) continue;
    if (!dev) {
      if (PUBLIC[name] === value) honoured.set(name, value);
      else ignored.push(name);
    } else if ((ASSET_PARAMS as readonly string[]).includes(name) && value !== "off" && !onAllowedOrigin(value)) {
      ignored.push(name);
    } else {
      honoured.set(name, value);
    }
  }
  return {
    get: (name) => honoured.get(name) ?? null,
    has: (name) => honoured.has(name),
    mode: dev ?? "deployed",
    ignored,
  };
}
