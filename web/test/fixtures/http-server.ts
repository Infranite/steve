/* Loopback HTTP test server helper: Playwright's APIRequestContext pools keep-alive sockets
 * with `new http.Agent({ keepAlive: true })` and no client idle timeout, while Node's default
 * `http.Server.keepAliveTimeout` is 5 s. Multi-second UI checks between `context.request` calls
 * race with that 5 s close and fail with `read ECONNRESET`; responding to POST/PATCH/PUT
 * requests without draining their body can also trigger TCP RST on Linux loopback. */
import { createServer } from "node:http"
import type { IncomingMessage, RequestListener, Server } from "node:http"

/** Exceeds any single browser test's inter-request UI gap so the server never closes an idle
 *  keep-alive socket underneath Playwright's pooled `http.Agent`. */
export const TEST_HTTP_KEEP_ALIVE_TIMEOUT_MS = 120_000
/** Node requires `headersTimeout > keepAliveTimeout`. */
export const TEST_HTTP_HEADERS_TIMEOUT_MS = 125_000

export function configureTestHttpServer(server: Server): Server {
  server.keepAliveTimeout = TEST_HTTP_KEEP_ALIVE_TIMEOUT_MS
  server.headersTimeout = TEST_HTTP_HEADERS_TIMEOUT_MS
  return server
}

export function createTestHttpServer(listener?: RequestListener): Server {
  return configureTestHttpServer(listener ? createServer(listener) : createServer())
}

/** Drain unread request body bytes before ending a response on a keep-alive connection. */
export async function drainRequest(req: IncomingMessage): Promise<void> {
  if (req.complete || req.readableEnded) return
  await new Promise<void>((resolve) => {
    const done = () => {
      req.off("end", done)
      req.off("close", done)
      req.off("error", done)
      resolve()
    }
    req.once("end", done)
    req.once("close", done)
    req.once("error", done)
    req.resume()
  })
}
