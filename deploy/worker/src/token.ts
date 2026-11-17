/**
 * Short-lived relay tokens.
 *
 * `POST /relay/token` hands the page a token; the WebSocket presents it in
 * `Sec-WebSocket-Protocol`. A token is `<payload>.<signature>`, both base64url:
 * the payload is JSON `{v, exp, ip}` (version, expiry in seconds since the
 * epoch, and a keyed hash of the address it was issued to, so the address
 * itself is in no token) and the signature is HMAC-SHA256 over the payload's
 * text with the secret `RELAY_TOKEN_KEY`. Only characters a WebSocket
 * subprotocol may contain are used.
 *
 * A token does not authenticate anyone: the page is public. It bounds how
 * long a connection to the relay can be started for, ties it to the address
 * that asked, and lets a rate limit sit in front of the one place tokens
 * are made. What stops the relay being an open proxy is the allow-list and
 * the session limits, which apply to every connection.
 */

export const TOKEN_TTL_SECONDS = 3600;

const encoder = new TextEncoder();

function b64url(bytes: Uint8Array): string {
  let text = "";
  for (const byte of bytes) text += String.fromCharCode(byte);
  return btoa(text).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function unb64url(text: string): Uint8Array | null {
  if (!/^[A-Za-z0-9_-]*$/.test(text)) return null;
  try {
    const raw = atob(text.replace(/-/g, "+").replace(/_/g, "/"));
    return Uint8Array.from(raw, (c) => c.charCodeAt(0));
  } catch {
    return null;
  }
}

function hmacKey(secret: string, usage: "sign" | "verify"): Promise<CryptoKey> {
  return crypto.subtle.importKey("raw", encoder.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, [usage]);
}

/** A keyed hash of an address: 16 bytes, base64url. */
async function ipHash(secret: string, ip: string): Promise<string> {
  const mac = await crypto.subtle.sign("HMAC", await hmacKey(secret, "sign"), encoder.encode(`ip:${ip}`));
  return b64url(new Uint8Array(mac).slice(0, 16));
}

export async function issueToken(secret: string, ip: string, nowMs: number): Promise<{ token: string; expires: number }> {
  const expires = Math.floor(nowMs / 1000) + TOKEN_TTL_SECONDS;
  const payload = b64url(encoder.encode(JSON.stringify({ v: 1, exp: expires, ip: await ipHash(secret, ip) })));
  const mac = await crypto.subtle.sign("HMAC", await hmacKey(secret, "sign"), encoder.encode(payload));
  return { token: `${payload}.${b64url(new Uint8Array(mac))}`, expires };
}

/** Whether `token` is one this key signed, for `ip`, and has not expired. */
export async function verifyToken(secret: string, token: string, ip: string, nowMs: number): Promise<boolean> {
  if (token.length > 512) return false;
  const parts = token.split(".");
  if (parts.length !== 2) return false;
  const [payload = "", signature = ""] = parts;
  const mac = unb64url(signature);
  const json = unb64url(payload);
  if (!mac || !json) return false;
  // `verify` compares in constant time.
  const valid = await crypto.subtle.verify("HMAC", await hmacKey(secret, "verify"), mac, encoder.encode(payload));
  if (!valid) return false;
  let claims: unknown;
  try {
    claims = JSON.parse(new TextDecoder().decode(json));
  } catch {
    return false;
  }
  if (typeof claims !== "object" || claims === null) return false;
  const { v, exp, ip: bound } = claims as Record<string, unknown>;
  if (v !== 1 || typeof exp !== "number" || typeof bound !== "string") return false;
  if (exp * 1000 <= nowMs) return false;
  return bound === (await ipHash(secret, ip));
}
