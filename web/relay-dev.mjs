// A relay for the dev server and the tests: the Worker's own `Session`
// (deploy/worker/src/relay.ts, run by Node's type stripping) behind a
// WebSocket server, with the Worker's token check. It is the real relay logic
// and the real protocol; only the far end differs. Nothing leaves this
// machine: the one name that is connectable, `fetch.test` port 80, is this
// server's own port, which serves /nettest/ (a small file and a 3 MiB one), and
// every other allowed name is refused as unreachable.
//
// So the tests exercise everything between the guest and the Worker's
// session (the stack, the WebSocket, the token, the allow-list, flow control)
// with no internet. The live site's own smoke tests (deploy-tests/) cover
// the real far ends.

import { createHash } from "node:crypto";
import net from "node:net";
import { Readable, Writable } from "node:stream";

import { WebSocketServer } from "ws";

import { RULES } from "../deploy/worker/src/allowlist.ts";
import { Session } from "../deploy/worker/src/relay.ts";
import { issueToken, verifyToken } from "../deploy/worker/src/token.ts";

const KEY = "rvpod-dev-relay-key-not-a-secret";
const SUBPROTOCOL = "rvpod.relay.1";

/** The test name the guest may reach, and the file it can fetch from it. */
export const TEST_NAME = "fetch.test";
export const SMALL = "hello from the relay test\n";
const BIG_BYTES = 3 << 20;

/** The 3 MiB file's bytes: a pattern, so the guest and the test can both know its hash. */
export function bigFile() {
  const bytes = Buffer.alloc(BIG_BYTES);
  for (let i = 0; i < bytes.length; i++) bytes[i] = (i * 31 + (i >> 8)) & 0xff;
  return bytes;
}
export const BIG_SHA256 = createHash("sha256").update(bigFile()).digest("hex");

/** Answers `/nettest/*`, or says it is not one. */
export function serveNetTest(url, response, headers) {
  if (url.pathname === "/nettest/hello.txt") {
    response.writeHead(200, { ...headers, "Content-Type": "text/plain", "Content-Length": Buffer.byteLength(SMALL) }).end(SMALL);
    return true;
  }
  if (url.pathname === "/nettest/big") {
    const body = bigFile();
    response.writeHead(200, { ...headers, "Content-Type": "application/octet-stream", "Content-Length": body.length }).end(body);
    return true;
  }
  return false;
}

/** `POST /relay/token`, for a same-origin page. Returns whether it answered. */
export async function handleToken(request, response, headers) {
  const url = new URL(request.url ?? "/", "http://localhost");
  if (url.pathname !== "/relay/token") return false;
  if (request.method !== "POST" || request.headers.origin !== `http://${request.headers.host}`) {
    response.writeHead(403, headers).end("forbidden\n");
    return true;
  }
  const { token, expires } = await issueToken(KEY, request.socket.remoteAddress ?? "unknown", Date.now());
  response.writeHead(200, { ...headers, "Content-Type": "application/json" }).end(JSON.stringify({ token, expires }));
  return true;
}

/** Puts `/relay` on `server`: `port` is the server's own, which `fetch.test` is. */
export function attachRelay(server, port) {
  const sockets = new WebSocketServer({ noServer: true, handleProtocols: (protocols) => (protocols.has(SUBPROTOCOL) ? SUBPROTOCOL : false) });
  const rules = [...RULES, { pattern: TEST_NAME, ports: [80] }];

  server.on("upgrade", (request, socket, head) => {
    void (async () => {
      const refuse = (status) => {
        socket.write(`HTTP/1.1 ${status}\r\nConnection: close\r\n\r\n`);
        socket.destroy();
      };
      if (new URL(request.url ?? "/", "http://localhost").pathname !== "/relay") return refuse("404 Not Found");
      if (request.headers.origin !== `http://${request.headers.host}`) return refuse("403 Forbidden");
      const offered = String(request.headers["sec-websocket-protocol"] ?? "")
        .split(",")
        .map((p) => p.trim());
      const token = offered.find((p) => p !== SUBPROTOCOL);
      if (!offered.includes(SUBPROTOCOL) || !token || !(await verifyToken(KEY, token, request.socket.remoteAddress ?? "unknown", Date.now()))) {
        return refuse("401 Unauthorized");
      }
      sockets.handleUpgrade(request, socket, head, (ws) => {
        const session = new Session({
          send: (bytes) => ws.send(bytes),
          close: (code, reason) => ws.close(code, reason),
          rules,
          connect: (name, targetPort) => {
            // Only the test name is connectable, and only to this server.
            if (name !== TEST_NAME || targetPort !== 80) throw new Error("unreachable");
            const tcp = net.connect({ host: "127.0.0.1", port, allowHalfOpen: true });
            const opened = new Promise((resolve, reject) => {
              tcp.once("connect", resolve);
              tcp.once("error", reject);
            });
            opened.catch(() => {});
            tcp.on("error", () => {});
            return {
              readable: Readable.toWeb(tcp),
              writable: Writable.toWeb(tcp),
              opened,
              close: () => void tcp.destroy(),
            };
          },
        });
        ws.on("message", (data, isBinary) => {
          if (!isBinary) return ws.close(1003, "binary messages only");
          session.message(new Uint8Array(Buffer.concat(Array.isArray(data) ? data : [data])));
        });
        ws.on("close", () => session.closed());
        ws.on("error", () => session.closed());
        const timer = setInterval(() => session.tick(), 5000);
        ws.on("close", () => clearInterval(timer));
        session.start();
      });
    })();
  });
}
