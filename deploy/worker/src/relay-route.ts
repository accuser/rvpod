/**
 * The relay's two routes:
 *
 * - `POST /relay/token`: a short-lived token (see `token.ts`), as JSON
 *   `{token, expires}`. Same-origin pages only (`Origin` must be this site's).
 * - `GET /relay`: the WebSocket upgrade. `Origin` must be this site's, and
 *   `Sec-WebSocket-Protocol` must offer `rvpod.relay.1` and a token that is
 *   valid, unexpired and was issued to the same address. Then the connection
 *   is a `Session` (see `relay.ts`).
 *
 * With no `RELAY_TOKEN_KEY` configured the relay is off: both routes answer
 * 503, and the page carries on with networking off.
 */

import { Session, type Connect, type Limits } from "./relay.ts";
import { MAX_MESSAGE } from "./protocol.ts";
import { issueToken, verifyToken } from "./token.ts";

export const SUBPROTOCOL = "rvpod.relay.1";

/** What the Worker's platform gives the relay, so that tests can supply fakes. */
export interface RelayEnv {
  /** The secret the tokens are signed with. Unset: the relay is off. */
  RELAY_TOKEN_KEY?: string;
  /** Cloudflare's rate-limiting binding, if one is configured: see "Deploying" in the README. */
  RELAY_LIMITER?: { limit(options: { key: string }): Promise<{ success: boolean }> };
}

export interface WebSocketLike {
  addEventListener(type: "message", listener: (event: { data: unknown }) => void): void;
  addEventListener(type: "close" | "error", listener: () => void): void;
  send(data: ArrayBuffer | Uint8Array): void;
  close(code?: number, reason?: string): void;
}

export interface RelayDeps {
  connect: Connect;
  /** Accepts the upgrade, answering with `protocol` selected. */
  accept(request: Request, protocol: string): { response: Response; socket: WebSocketLike };
  now?: () => number;
  limits?: Partial<Limits>;
  /** The timer that ends silent sessions. */
  setInterval?: (fn: () => void, ms: number) => unknown;
  clearInterval?: (handle: unknown) => void;
}

const TICK_MS = 5000;

function refuse(status: number, text: string, headers: Record<string, string> = {}): Response {
  return new Response(`${text}\n`, {
    status,
    headers: { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store", ...headers },
  });
}

/** The address a request came from, as Cloudflare says. */
function addressOf(request: Request): string {
  return request.headers.get("CF-Connecting-IP") ?? "unknown";
}

/** Only this site's own pages may use the relay: a browser always sends `Origin` on these. */
function sameOrigin(request: Request): boolean {
  return request.headers.get("Origin") === new URL(request.url).origin;
}

async function limited(env: RelayEnv, request: Request): Promise<boolean> {
  if (!env.RELAY_LIMITER) return false;
  try {
    return !(await env.RELAY_LIMITER.limit({ key: addressOf(request) })).success;
  } catch {
    return false; // a failing limiter does not take the relay down
  }
}

/** Offered subprotocols, in order. */
function offered(request: Request): string[] {
  return (request.headers.get("Sec-WebSocket-Protocol") ?? "")
    .split(",")
    .map((p) => p.trim())
    .filter((p) => p !== "");
}

/** The `/relay` routes' answer, or `null` if the path is not one of them. */
export async function relayRoute(request: Request, env: RelayEnv, deps: RelayDeps): Promise<Response | null> {
  const path = new URL(request.url).pathname;
  if (path !== "/relay" && path !== "/relay/token") return null;

  const key = env.RELAY_TOKEN_KEY;
  if (!key) return refuse(503, "the relay is not configured");
  const now = deps.now ?? Date.now;

  if (path === "/relay/token") {
    if (request.method !== "POST") return refuse(405, "method not allowed", { Allow: "POST" });
    if (!sameOrigin(request)) return refuse(403, "forbidden");
    if (await limited(env, request)) return refuse(429, "too many requests", { "Retry-After": "60" });
    const { token, expires } = await issueToken(key, addressOf(request), now());
    return new Response(JSON.stringify({ token, expires }), {
      headers: { "Content-Type": "application/json", "Cache-Control": "no-store" },
    });
  }

  if (request.method !== "GET") return refuse(405, "method not allowed", { Allow: "GET" });
  if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") return refuse(426, "a WebSocket is needed", { Upgrade: "websocket" });
  if (!sameOrigin(request)) return refuse(403, "forbidden");
  const protocols = offered(request);
  const token = protocols.find((p) => p !== SUBPROTOCOL);
  if (!protocols.includes(SUBPROTOCOL) || token === undefined || protocols.length !== 2) {
    return refuse(401, "a token is needed");
  }
  if (!(await verifyToken(key, token, addressOf(request), now()))) return refuse(401, "the token is not valid");
  if (await limited(env, request)) return refuse(429, "too many requests", { "Retry-After": "60" });

  const { response, socket } = deps.accept(request, SUBPROTOCOL);
  const session = new Session({
    send: (bytes) => socket.send(bytes),
    close: (code, reason) => {
      try {
        socket.close(code, reason);
      } catch {
        // already closed
      }
    },
    connect: deps.connect,
    limits: deps.limits,
    now,
  });
  const timer = (deps.setInterval ?? ((fn, ms) => setInterval(fn, ms)))(() => session.tick(), TICK_MS);
  const stop = () => {
    (deps.clearInterval ?? ((h) => clearInterval(h as ReturnType<typeof setInterval>)))(timer);
    session.closed();
  };
  // Messages are handled in the order they arrive, even when one needs a
  // conversion first (`session.message` itself never waits).
  let queue: Promise<void> = Promise.resolve();
  socket.addEventListener("message", (event) => {
    queue = queue.then(async () => {
      const data = event.data;
      let bytes: Uint8Array | null = null;
      if (data instanceof ArrayBuffer) bytes = new Uint8Array(data);
      else if (ArrayBuffer.isView(data)) bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
      else if (typeof Blob !== "undefined" && data instanceof Blob && data.size <= MAX_MESSAGE) {
        bytes = new Uint8Array(await data.arrayBuffer());
      }
      if (bytes === null) {
        // Text, or something too big to be a message.
        socket.close(1003, "binary messages only");
        return;
      }
      session.message(bytes);
      if (session.isEnded) stop();
    });
  });
  socket.addEventListener("close", stop);
  socket.addEventListener("error", stop);
  session.start();
  return response;
}
