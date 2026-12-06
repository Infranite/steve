// Supervises the isolated browser-test web server child process and executes browser test suites.
// Probes server health, dumps server logs/memory/port diagnostics on stalls or crashes, aborts in-flight tests
// immediately instead of letting each hit the 180 s timeout, and restarts the server when remaining tests exist.
import { spawn } from "node:child_process"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { fileURLToPath } from "node:url"

export const TEST_LIMIT_MS = 180_000
export const SERVER_START_TIMEOUT_MS = 90_000
export const HEALTH_CHECK_INTERVAL_MS = 5_000
export const HEALTH_PROBE_TIMEOUT_MS = 5_000
export const HEALTH_FAILURE_THRESHOLD = 2
export const MAX_SERVER_RESTARTS = 2
export const SERVER_LOG_MAX_LINES = 200
export const CHILD_KILL_GRACE_MS = 2_000
export const HEALTH_PATH = "/__steve_test_health"

const DEFAULT_SERVER_SCRIPT = fileURLToPath(new URL("./web-server.mjs", import.meta.url))
const DEFAULT_WEB_ROOT = fileURLToPath(new URL("../..", import.meta.url))
const DETACH_CHILDREN = process.platform !== "win32"

function sendGroupOrChildSignal(child, signal) {
  if (!child?.pid) return
  if (DETACH_CHILDREN) {
    try {
      process.kill(-child.pid, signal)
      return
    } catch {
      // Child already exited its process group or was not group leader; fall back to direct child signal.
    }
  }
  try {
    child.kill(signal)
  } catch {
    // Process already exited.
  }
}

/** Terminates a spawned child and its detached process group (e.g., headless Chromium) by PID only. */
export function killProcessTree(child, graceMs = CHILD_KILL_GRACE_MS) {
  if (!child || child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve()
  }
  return new Promise((resolve) => {
    let settled = false
    const finish = () => {
      if (settled) return
      settled = true
      clearTimeout(killTimer)
      resolve()
    }
    child.once("close", finish)
    const killTimer = setTimeout(() => {
      sendGroupOrChildSignal(child, "SIGKILL")
    }, graceMs)
    killTimer.unref?.()
    sendGroupOrChildSignal(child, "SIGTERM")
    if (child.exitCode !== null || child.signalCode !== null) finish()
  })
}

function appendLogLines(buffer, chunk, pendingFragment, maxLines) {
  const combined = pendingFragment + String(chunk)
  const parts = combined.split(/\r?\n/)
  const remainder = parts.pop() ?? ""
  for (const line of parts) {
    if (!line) continue
    buffer.push(line)
    if (buffer.length > maxLines) buffer.shift()
  }
  return remainder
}

function flushLogFragment(buffer, fragment, maxLines) {
  if (!fragment) return ""
  buffer.push(fragment)
  if (buffer.length > maxLines) buffer.shift()
  return ""
}

export function createWebServerSupervisor({
  webRoot = DEFAULT_WEB_ROOT,
  serverScript = DEFAULT_SERVER_SCRIPT,
  healthIntervalMs = HEALTH_CHECK_INTERVAL_MS,
  healthProbeTimeoutMs = HEALTH_PROBE_TIMEOUT_MS,
  healthFailureThreshold = HEALTH_FAILURE_THRESHOLD,
  startTimeoutMs = SERVER_START_TIMEOUT_MS,
  maxRestarts = MAX_SERVER_RESTARTS,
  logMaxLines = SERVER_LOG_MAX_LINES,
  killGraceMs = CHILD_KILL_GRACE_MS,
  log = console.log,
  serverEnv = {},
} = {}) {
  let child = null
  let cacheDir = null
  let base = null
  let port = null
  let pid = null
  let generation = 0
  let lastHealth = null
  let closed = false
  let stoppingChild = false
  let watchdogTimer = null
  let probing = false
  let consecutiveFailures = 0
  let onUnhealthyHandler = null
  let recoverPromise = null
  let logLines = []
  let stdoutFragment = ""
  let stderrFragment = ""
  const restarts = []

  const cleanupCacheDir = () => {
    if (!cacheDir) return
    rmSync(cacheDir, { recursive: true, force: true })
    cacheDir = null
  }

  const stopWatchdog = () => {
    if (watchdogTimer) {
      clearInterval(watchdogTimer)
      watchdogTimer = null
    }
  }

  const formatDiagnostics = (reason) => {
    stdoutFragment = flushLogFragment(logLines, stdoutFragment, logMaxLines)
    stderrFragment = flushLogFragment(logLines, stderrFragment, logMaxLines)
    const health = lastHealth
    const memText = health
      ? `rss=${health.rssMb}MB heap=${health.heapUsedMb}/${health.heapTotalMb}MB inFlight=${health.inFlightCount}` +
        (health.oldestInFlight ? ` oldest=${health.oldestInFlight.method} ${health.oldestInFlight.url} (${health.oldestInFlight.ageMs} ms)` : "")
      : "unavailable"
    const lines = [
      `[web-server] UNHEALTHY (gen=${generation}, pid=${pid ?? "none"}, port=${port ?? "none"}, reason=${reason})`,
      `[web-server] last health: ${memText}`,
    ]
    if (logLines.length) {
      lines.push(`[web-server] buffered logs (last ${logLines.length} lines):`)
      for (const line of logLines) lines.push(`    ${line}`)
    } else {
      lines.push("[web-server] buffered logs: (empty)")
    }
    return lines.join("\n")
  }

  const onProcessExit = () => {
    if (child && child.exitCode === null && child.signalCode === null) {
      sendGroupOrChildSignal(child, "SIGTERM")
    }
  }

  const stopCurrentChild = async () => {
    stoppingChild = true
    process.off("exit", onProcessExit)
    const current = child
    child = null
    base = null
    port = null
    pid = null
    try {
      if (current && current.exitCode === null && current.signalCode === null) {
        try {
          if (current.connected) current.send({ type: "shutdown" }, () => {})
        } catch {
          // IPC channel may already be closed.
        }
        await killProcessTree(current, killGraceMs)
      }
    } finally {
      stoppingChild = false
      cleanupCacheDir()
    }
  }

  const start = async () => {
    generation++
    logLines = []
    stdoutFragment = ""
    stderrFragment = ""
    lastHealth = null
    consecutiveFailures = 0
    cacheDir = mkdtempSync(join(tmpdir(), "steve-browser-vite-"))

    const spawned = spawn(process.execPath, [serverScript], {
      env: {
        ...process.env,
        ...serverEnv,
        STEVE_WEB_SERVER_ROOT: webRoot,
        STEVE_WEB_SERVER_CACHE_DIR: cacheDir,
      },
      stdio: ["ignore", "pipe", "pipe", "ipc"],
      detached: DETACH_CHILDREN,
    })
    child = spawned
    pid = spawned.pid ?? null
    process.off("exit", onProcessExit)
    process.once("exit", onProcessExit)

    spawned.stdout?.on("data", (d) => {
      stdoutFragment = appendLogLines(logLines, d, stdoutFragment, logMaxLines)
    })
    spawned.stderr?.on("data", (d) => {
      stderrFragment = appendLogLines(logLines, d, stderrFragment, logMaxLines)
    })

    const ready = await new Promise((resolveReady, rejectReady) => {
      let settled = false
      const timer = setTimeout(() => {
        if (settled) return
        settled = true
        cleanupListeners()
        rejectReady(new Error(`web server did not become ready within ${startTimeoutMs} ms`))
      }, startTimeoutMs)
      timer.unref?.()

      const onMessage = (msg) => {
        if (settled || !msg || typeof msg !== "object" || msg.type !== "ready") return
        settled = true
        clearTimeout(timer)
        cleanupListeners()
        resolveReady(msg)
      }
      const onExit = (code, signal) => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        cleanupListeners()
        rejectReady(new Error(`web server exited during startup (code=${code}, signal=${signal})`))
      }
      const onError = (err) => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        cleanupListeners()
        rejectReady(err)
      }
      const cleanupListeners = () => {
        spawned.off("message", onMessage)
        spawned.off("exit", onExit)
        spawned.off("error", onError)
      }
      spawned.on("message", onMessage)
      spawned.once("exit", onExit)
      spawned.once("error", onError)
    }).catch(async (err) => {
      const diag = formatDiagnostics(err.message)
      await stopCurrentChild()
      throw new Error(`${err.message}\n${diag}`)
    })

    base = ready.base
    port = ready.port
    pid = ready.pid ?? pid
    lastHealth = ready.health ?? null

    spawned.once("close", (code, signal) => {
      if (child === spawned) process.off("exit", onProcessExit)
      if (stoppingChild || closed || child !== spawned) return
      const reason = `server exited unexpectedly (code=${code}, signal=${signal})`
      onUnhealthyHandler?.(reason)
    })

    return { base, port, pid, warmupMs: ready.warmupMs, health: ready.health }
  }

  const probeNow = async () => {
    if (closed || stoppingChild || !base || !child) {
      return { ok: false, reason: "server is not running" }
    }
    if (child.exitCode !== null || child.signalCode !== null) {
      return { ok: false, reason: `server exited (code=${child.exitCode}, signal=${child.signalCode})` }
    }
    try {
      const res = await fetch(`${base}${HEALTH_PATH}`, {
        signal: AbortSignal.timeout(healthProbeTimeoutMs),
      })
      if (!res.ok) {
        return { ok: false, reason: `HTTP ${res.status} on ${HEALTH_PATH}` }
      }
      const data = await res.json()
      if (!data?.ok) {
        return { ok: false, reason: `health check returned ok=${data?.ok}` }
      }
      lastHealth = data
      consecutiveFailures = 0
      return { ok: true, health: data }
    } catch (err) {
      return { ok: false, reason: err?.message || String(err) }
    }
  }

  const startWatchdog = (onUnhealthy) => {
    onUnhealthyHandler = onUnhealthy
    stopWatchdog()
    watchdogTimer = setInterval(async () => {
      if (probing || recoverPromise || closed || stoppingChild || !base) return
      probing = true
      try {
        const result = await probeNow()
        if (!result.ok) {
          consecutiveFailures++
          log(`[web-server] health check failed (${consecutiveFailures}/${healthFailureThreshold}): ${result.reason}`)
          if (consecutiveFailures >= healthFailureThreshold) {
            onUnhealthyHandler?.(`health check failed ${consecutiveFailures} times: ${result.reason}`)
          }
        }
      } finally {
        probing = false
      }
    }, healthIntervalMs)
    watchdogTimer.unref?.()
  }

  const recover = ({ reason, hasRemainingTests, abortActiveRuns }) => {
    if (recoverPromise) return recoverPromise
    recoverPromise = (async () => {
      stopWatchdog()
      const oldPort = port
      const oldPid = pid
      const previousHealth = lastHealth
      log(formatDiagnostics(reason))
      await abortActiveRuns(reason)
      await stopCurrentChild()

      if (closed || !hasRemainingTests()) {
        return { restarted: false, fatal: false, reason }
      }
      if (restarts.length >= maxRestarts) {
        const msg = `[web-server] restart limit reached (${maxRestarts}); aborting remaining tests`
        log(msg)
        return { restarted: false, fatal: true, reason: msg }
      }

      const attempt = restarts.length + 1
      try {
        const started = await start()
        const entry = {
          attempt,
          at: new Date().toISOString(),
          reason,
          oldPort,
          oldPid,
          newPort: started.port,
          newPid: started.pid,
          lastHealth: previousHealth,
        }
        restarts.push(entry)
        log(`[web-server] RESTART #${attempt}/${maxRestarts}: old_port=${oldPort ?? "none"} -> new_port=${started.port} (${started.base}), reason=${reason}; continuing remaining tests`)
        if (onUnhealthyHandler) startWatchdog(onUnhealthyHandler)
        return { restarted: true, fatal: false, base: started.base, entry }
      } catch (err) {
        const msg = `[web-server] restart #${attempt} failed: ${err?.message || err}`
        log(msg)
        return { restarted: false, fatal: true, reason: msg }
      }
    })().finally(() => {
      recoverPromise = null
    })
    return recoverPromise
  }

  const close = async () => {
    closed = true
    stopWatchdog()
    process.off("exit", onProcessExit)
    if (recoverPromise) await recoverPromise.catch(() => {})
    await stopCurrentChild()
  }

  return {
    get base() { return base },
    get port() { return port },
    get pid() { return pid },
    get generation() { return generation },
    get restarts() { return restarts },
    get lastHealth() { return lastHealth },
    getLogs: () => [...logLines],
    start,
    startWatchdog,
    stopWatchdog,
    probeNow,
    formatDiagnostics,
    recover,
    close,
  }
}

export async function runBrowserSuite({
  names,
  jobs,
  testFileFor,
  supervisor,
  testLimitMs = TEST_LIMIT_MS,
  killGraceMs = CHILD_KILL_GRACE_MS,
  log = console.log,
  env = process.env,
}) {
  const started = Date.now()
  const failed = []
  const aborted = []
  let next = 0
  let nextRunId = 0
  let fatalServerError = null
  let pendingRecovery = null
  const activeRuns = new Map()

  const triggerRecovery = (reason) => {
    if (pendingRecovery) return pendingRecovery
    pendingRecovery = supervisor.recover({
      reason,
      hasRemainingTests: () => !fatalServerError && next < names.length,
      abortActiveRuns: async (abortReason) => {
        const runs = [...activeRuns.values()]
        await Promise.all(runs.map((run) => run.abort(abortReason)))
      },
    }).then((result) => {
      if (result.fatal) fatalServerError = result.reason
      return result
    }).finally(() => {
      pendingRecovery = null
    })
    return pendingRecovery
  }

  supervisor.startWatchdog((reason) => {
    void triggerRecovery(reason)
  })

  const runOne = (name) => {
    const runId = ++nextRunId
    const start = Date.now()
    const child = spawn(process.execPath, [testFileFor(name)], {
      env: { ...env, STEVE_TEST_WEB: supervisor.base, STEVE_TEST_SHOTS: "" },
      stdio: ["ignore", "pipe", "pipe"],
      detached: DETACH_CHILDREN,
    })
    let out = ""
    let timedOut = false
    let abortedReason = null
    child.stdout?.on("data", (d) => { out += d })
    child.stderr?.on("data", (d) => { out += d })

    const timer = setTimeout(() => {
      if (abortedReason) return
      timedOut = true
      out += `\nstopped after ${(testLimitMs / 1000).toFixed(1)} s`
      void killProcessTree(child, killGraceMs)
    }, testLimitMs)
    timer.unref?.()

    let resolveDone
    const donePromise = new Promise((resolve) => { resolveDone = resolve })

    const abort = async (reason) => {
      if (abortedReason || timedOut) return donePromise
      abortedReason = reason
      out += `\naborted immediately: ${reason}`
      clearTimeout(timer)
      await killProcessTree(child, killGraceMs)
      return donePromise
    }

    activeRuns.set(runId, { name, child, abort, donePromise })
    child.on("close", (code) => {
      clearTimeout(timer)
      activeRuns.delete(runId)
      const result = {
        name,
        ok: code === 0 && !abortedReason && !timedOut,
        s: ((Date.now() - start) / 1000).toFixed(1),
        out,
        timedOut,
        abortedReason,
      }
      resolveDone(result)
    })
    return donePromise
  }

  const abortAllActive = async (reason) => {
    const runs = [...activeRuns.values()]
    await Promise.all(runs.map((run) => run.abort(reason)))
  }

  try {
    await Promise.all(Array.from({ length: jobs }, async () => {
      while (true) {
        if (pendingRecovery) await pendingRecovery
        if (fatalServerError || next >= names.length) break
        const name = names[next++]
        const r = await runOne(name)
        if (r.ok) {
          log(`ok   ${r.name} (${r.s} s)`)
          continue
        }
        failed.push(r.name)
        if (r.abortedReason) aborted.push(r.name)
        const note = r.timedOut
          ? `, timed out after ${(testLimitMs / 1000).toFixed(0)} s`
          : r.abortedReason
            ? `, aborted: ${r.abortedReason}`
            : ""
        log(`FAIL ${r.name} (${r.s} s${note})`)
        if (r.out.trim()) log(r.out.trimEnd().replace(/^/gm, "    "))
        if (!r.abortedReason) {
          if (pendingRecovery) {
            await pendingRecovery
          } else {
            const probe = await supervisor.probeNow()
            if (!probe.ok) {
              await triggerRecovery(`server unresponsive after ${r.name} failed: ${probe.reason}`)
            }
          }
        }
      }
    }))
  } finally {
    supervisor.stopWatchdog()
    await abortAllActive("suite shutdown")
  }

  return {
    failed,
    aborted,
    restarts: supervisor.restarts,
    fatalServerError,
    totalMs: Date.now() - started,
  }
}
