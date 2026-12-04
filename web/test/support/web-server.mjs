// Dedicated child process hosting Vite dev server for browser tests.
// Disables file watching, disables optimizeDeps crawl blocking, warms critical entry assets before signaling ready,
// exposes /__steve_test_health with memory and in-flight telemetry, and emits timestamped Vite logs on stderr.
import { mkdtempSync, realpathSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { createServer } from "vite"

export const HEALTH_PATH = "/__steve_test_health"
/**
 * Maximum time to wait for Vite's `server.close()` during shutdown before forcing process exit.
 * Exceeds `CHILD_KILL_GRACE_MS` (2 s) so normal supervisor-managed teardown completes cleanly, while
 * bounding orphaned children whose `server.close()` hangs on open sockets or stuck middleware.
 */
export const SHUTDOWN_HARD_EXIT_MS = 3_000
const SLOW_REQUEST_LOG_MS = 10_000
const WARMUP_PATHS = ["/", "/src/main.tsx", "/src/index.css"]
const BROKEN_PIPE_CODES = new Set(["EPIPE", "ERR_STREAM_DESTROYED"])

function isBrokenPipeError(err) {
  return Boolean(err && typeof err === "object" && BROKEN_PIPE_CODES.has(err.code))
}

function isDirectExecution() {
  if (!process.argv[1]) return false
  const selfPath = fileURLToPath(import.meta.url)
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(selfPath)
  } catch {
    return resolve(process.argv[1]) === resolve(selfPath)
  }
}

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

async function main() {
  const root = resolve(process.env.STEVE_WEB_SERVER_ROOT || fileURLToPath(new URL("../..", import.meta.url)))
  const ownsCacheDir = !process.env.STEVE_WEB_SERVER_CACHE_DIR
  const cacheDir = process.env.STEVE_WEB_SERVER_CACHE_DIR || mkdtempSync(join(tmpdir(), "steve-browser-vite-"))
  process.env.STEVE_HUB = "http://127.0.0.1:9"

  let server
  let closing = false
  let crashing = false
  let stderrBroken = false
  let hardExitTimer = null

  function cleanupCacheDir() {
    if (!ownsCacheDir) return
    try {
      rmSync(cacheDir, { recursive: true, force: true })
    } catch {
      // Best-effort temp cache cleanup during shutdown; must not block process exit.
    }
  }

  const startedAt = Date.now()
  const inFlight = new Map()
  let nextRequestId = 0
  let requestCount = 0
  let error5xxCount = 0
  let listeningPort = 0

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

  const logLine = (level, message) => {
    if (stderrBroken || process.stderr.destroyed || !process.stderr.writable) return
    try {
      process.stderr.write(`${new Date().toISOString()} [${level}] ${String(message).trimEnd()}\n`)
    } catch (err) {
      if (isBrokenPipeError(err)) {
        stderrBroken = true
        if (!closing && !crashing) void shutdown(0)
        return
      }
      throw err
    }
  }

  async function shutdown(code = 0) {
    if (closing) return
    closing = true
    process.exitCode = code
    hardExitTimer = setTimeout(() => {
      cleanupCacheDir()
      process.exit(code)
    }, SHUTDOWN_HARD_EXIT_MS)
    hardExitTimer.unref?.()
    try {
      if (server) await server.close()
    } catch (err) {
      logLine("server:error", `close failed: ${err?.stack || err}`)
    } finally {
      if (hardExitTimer) {
        clearTimeout(hardExitTimer)
        hardExitTimer = null
      }
      cleanupCacheDir()
    }
    process.exit(code)
  }

  function crashWithSnapshot(label, err) {
    if (closing || crashing) {
      cleanupCacheDir()
      process.exit(1)
    }
    crashing = true
    try {
      logLine("server:fatal", `${label}: ${err?.stack || err}`)
      logLine("server:state", JSON.stringify({ ...buildHealth(), inFlight: [...inFlight.values()] }))
    } catch {
      cleanupCacheDir()
      process.exit(1)
    }
    void shutdown(1)
  }

  function handleStdioError(streamName, err) {
    if (isBrokenPipeError(err)) {
      if (streamName === "stderr") stderrBroken = true
      // Supervisor closed stdio or exited without close(); ignore EPIPE and shut down cleanly.
      if (!closing && !crashing) void shutdown(0)
      return
    }
    crashWithSnapshot(`${streamName} error`, err)
  }

  process.stdout.on("error", (err) => handleStdioError("stdout", err))
  process.stderr.on("error", (err) => handleStdioError("stderr", err))
  process.on("uncaughtException", (err) => crashWithSnapshot("uncaughtException", err))
  process.on("unhandledRejection", (err) => crashWithSnapshot("unhandledRejection", err))
  process.on("SIGTERM", () => { void shutdown(0) })
  process.on("SIGINT", () => { void shutdown(0) })
  process.on("disconnect", () => { void shutdown(0) })
  process.on("message", (msg) => {
    if (msg && typeof msg === "object" && msg.type === "shutdown") void shutdown(0)
  })

  if (typeof process.send === "function" && !process.connected) {
    await shutdown(0)
    return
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

  const telemetryPlugin = {
    name: "steve-test-server-telemetry",
    configureServer(srv) {
      // Register ahead of Vite's transform middlewares so health probes remain fast and observable.
      srv.middlewares.use((req, res, next) => {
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
    if (closing) {
      await server.close().catch(() => {})
      return
    }
    server.httpServer.on("error", (err) => crashWithSnapshot("httpServer error", err))
    await server.listen()
    if (closing) return
    listeningPort = server.httpServer.address().port
    const base = `http://127.0.0.1:${listeningPort}`
    const warmupStart = Date.now()
    const health = await warmup(base)
    if (closing) return
    const warmupMs = Date.now() - warmupStart
    logLine("server:ready", `listening on ${base} (pid=${process.pid}, cacheDir=${cacheDir}, warmupMs=${warmupMs}, rssMb=${health.rssMb})`)
    if (typeof process.send === "function") {
      if (!process.connected) {
        await shutdown(0)
        return
      }
      try {
        process.send(
          { type: "ready", base, port: listeningPort, pid: process.pid, warmupMs, health },
          (err) => {
            if (err) void shutdown(0)
          },
        )
      } catch {
        void shutdown(0)
      }
    }
  } catch (err) {
    crashWithSnapshot("startup failed", err)
  }
}

if (isDirectExecution()) {
  await main()
}
