// Dedicated child process hosting Vite dev server for browser tests.
// Disables file watching, disables optimizeDeps crawl blocking, warms critical entry assets before signaling ready,
// exposes /__steve_test_health with memory and in-flight telemetry, and emits timestamped Vite logs on stderr.
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { createServer } from "vite"

export const HEALTH_PATH = "/__steve_test_health"
const SLOW_REQUEST_LOG_MS = 10_000
const WARMUP_PATHS = ["/", "/src/main.tsx", "/src/index.css"]

const root = resolve(process.env.STEVE_WEB_SERVER_ROOT || fileURLToPath(new URL("../..", import.meta.url)))
const ownsCacheDir = !process.env.STEVE_WEB_SERVER_CACHE_DIR
const cacheDir = process.env.STEVE_WEB_SERVER_CACHE_DIR || mkdtempSync(join(tmpdir(), "steve-browser-vite-"))
process.env.STEVE_HUB = "http://127.0.0.1:9"

const logLine = (level, message) => {
  process.stderr.write(`${new Date().toISOString()} [${level}] ${String(message).trimEnd()}\n`)
}

const seenWarnings = new Set()
const loggedErrors = new WeakSet()
const customLogger = {
  hasWarned: false,
  info(msg) { logLine("vite:info", msg) },
  warn(msg) { this.hasWarned = true; logLine("vite:warn", msg) },
  warnOnce(msg) {
    this.hasWarned = true
    if (seenWarnings.has(msg)) return
    seenWarnings.add(msg)
    logLine("vite:warn", msg)
  },
  error(msg, options) {
    if (options?.error) loggedErrors.add(options.error)
    logLine("vite:error", options?.error?.stack || msg)
  },
  clearScreen() {},
  hasErrorLogged(error) { return loggedErrors.has(error) },
}

const startedAt = Date.now()
const inFlight = new Map()
let nextRequestId = 0
let requestCount = 0
let error5xxCount = 0
let listeningPort = 0

function memorySnapshotMb() {
  const mem = process.memoryUsage()
  const mb = (bytes) => Math.round((bytes / 1_048_576) * 10) / 10
  return {
    rssMb: mb(mem.rss),
    heapUsedMb: mb(mem.heapUsed),
    heapTotalMb: mb(mem.heapTotal),
    externalMb: mb(mem.external),
  }
}

function buildHealth() {
  const now = Date.now()
  let oldest = null
  for (const entry of inFlight.values()) {
    if (!oldest || entry.startedAt < oldest.startedAt) oldest = entry
  }
  return {
    ok: true,
    pid: process.pid,
    port: listeningPort,
    uptimeMs: now - startedAt,
    ...memorySnapshotMb(),
    requests: requestCount,
    error5xx: error5xxCount,
    inFlightCount: inFlight.size,
    oldestInFlight: oldest ? { method: oldest.method, url: oldest.url, ageMs: now - oldest.startedAt } : null,
  }
}

const telemetryPlugin = {
  name: "steve-test-server-telemetry",
  configureServer(server) {
    // Register ahead of Vite's transform middlewares so health probes remain fast and observable.
    server.middlewares.use((req, res, next) => {
      const path = (req.url || "/").split("?")[0]
      if (req.method === "GET" && path === HEALTH_PATH) {
        const body = JSON.stringify(buildHealth())
        res.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" })
        res.end(body)
        return
      }
      const reqId = ++nextRequestId
      const entry = { method: req.method || "GET", url: req.url || "/", startedAt: Date.now() }
      inFlight.set(reqId, entry)
      requestCount++
      let finished = false
      const done = () => {
        if (finished) return
        finished = true
        inFlight.delete(reqId)
        const elapsedMs = Date.now() - entry.startedAt
        if (res.statusCode >= 500) {
          error5xxCount++
          logLine("vite:http", `${res.statusCode} ${entry.method} ${entry.url} (${elapsedMs} ms)`)
        } else if (elapsedMs > SLOW_REQUEST_LOG_MS) {
          logLine("vite:slow", `${res.statusCode} ${entry.method} ${entry.url} (${elapsedMs} ms)`)
        }
      }
      res.once("finish", done)
      res.once("close", done)
      next()
    })
  },
}

let server
let closing = false

async function shutdown(code = 0) {
  if (closing) return
  closing = true
  try {
    if (server) await server.close()
  } catch (err) {
    logLine("server:error", `close failed: ${err?.stack || err}`)
  } finally {
    if (ownsCacheDir) rmSync(cacheDir, { recursive: true, force: true })
  }
  process.exit(code)
}

function crashWithSnapshot(label, err) {
  logLine("server:fatal", `${label}: ${err?.stack || err}`)
  logLine("server:state", JSON.stringify({ ...buildHealth(), inFlight: [...inFlight.values()] }))
  void shutdown(1)
}

process.on("uncaughtException", (err) => crashWithSnapshot("uncaughtException", err))
process.on("unhandledRejection", (err) => crashWithSnapshot("unhandledRejection", err))
process.on("SIGTERM", () => { void shutdown(0) })
process.on("SIGINT", () => { void shutdown(0) })
process.on("message", (msg) => {
  if (msg && typeof msg === "object" && msg.type === "shutdown") void shutdown(0)
})

async function warmup(base) {
  await server.environments?.client?.depsOptimizer?.scanProcessing
  const indexRes = await fetch(`${base}${WARMUP_PATHS[0]}`)
  await indexRes.text()
  if (!indexRes.ok) throw new Error(`warmup ${WARMUP_PATHS[0]} failed with HTTP ${indexRes.status}`)

  for (const path of WARMUP_PATHS.slice(1)) {
    await server.warmupRequest(path)
  }
  await server.waitForRequestsIdle()

  for (const path of WARMUP_PATHS.slice(1)) {
    const res = await fetch(`${base}${path}`)
    await res.text()
    if (!res.ok) throw new Error(`warmup ${path} failed with HTTP ${res.status}`)
  }

  const healthRes = await fetch(`${base}${HEALTH_PATH}`)
  const health = await healthRes.json()
  if (!healthRes.ok || !health?.ok) {
    throw new Error(`warmup health probe failed with HTTP ${healthRes.status}`)
  }
  return health
}

try {
  server = await createServer({
    root,
    configFile: join(root, "vite.config.ts"),
    cacheDir,
    logLevel: "info",
    customLogger,
    optimizeDeps: { holdUntilCrawlEnd: false },
    plugins: [telemetryPlugin],
    server: {
      host: "127.0.0.1",
      port: 0,
      strictPort: true,
      hmr: false,
      forwardConsole: false,
      watch: null,
    },
  })
  server.httpServer.on("error", (err) => crashWithSnapshot("httpServer error", err))
  await server.listen()
  listeningPort = server.httpServer.address().port
  const base = `http://127.0.0.1:${listeningPort}`
  const warmupStart = Date.now()
  const health = await warmup(base)
  const warmupMs = Date.now() - warmupStart
  logLine("server:ready", `listening on ${base} (pid=${process.pid}, cacheDir=${cacheDir}, warmupMs=${warmupMs}, rssMb=${health.rssMb})`)
  if (typeof process.send === "function") {
    process.send({ type: "ready", base, port: listeningPort, pid: process.pid, warmupMs, health })
  }
} catch (err) {
  crashWithSnapshot("startup failed", err)
}
