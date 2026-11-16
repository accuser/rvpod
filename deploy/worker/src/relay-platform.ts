/**
 * The relay's dependencies in the Workers runtime: Cloudflare's `connect()`
 * for the far ends and a `WebSocketPair` for the guest's side. Loaded only
 * when a `/relay` request arrives (see `index.ts`), because `cloudflare:sockets`
 * exists only there, and the tests run the rest under Node.
 */

import { connect } from "cloudflare:sockets";

import type { RelayDeps, WebSocketLike } from "./relay-route.ts";

export function workerDeps(): RelayDeps {
  return {
    connect: (hostname, port) =>
      // The guest's TLS runs end to end, so the connection is plain TCP here:
      // `secureTransport: "off"`. Half-close is kept, as the protocol has it.
      connect({ hostname, port }, { secureTransport: "off", allowHalfOpen: true }) as unknown as ReturnType<RelayDeps["connect"]>,
    accept: (_request, protocol) => {
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair) as [WebSocket, WebSocket];
      server.accept();
      const response = new Response(null, {
        status: 101,
        webSocket: client,
        headers: { "Sec-WebSocket-Protocol": protocol },
      } as ResponseInit);
      return { response, socket: server as unknown as WebSocketLike };
    },
  };
}
