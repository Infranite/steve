// Regression and contract tests for web/test/support/web-server.mjs orphan cleanup,
// broken stdout/stderr pipe handling (EPIPE), immediate re-entrant crash exit, and hard-exit timer bounds.
import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import test from "node:test"
import { fileURLToPath } from "node:url"
import { SHUTDOWN_HARD_EXIT_MS } from "./support/web-server.mjs"

const SERVER_SCRIPT = fileURLToPath(new URL("./support/web-server.mjs", import.meta.url))
const SUPERVISOR_MODULE = fileURLToPath(new URL("./support/web-server-supervisor.mjs", import.meta.url))

const EXPECTED_SHUTDOWN_HARD_EXIT_MS = 3_000
const EXIT_GRACE_MARGIN_MS = 1_500
const EXIT_WAIT_MS = SHUTDOWN_HARD_EXIT_MS + EXIT_GRACE_MARGIN_MS
const HARD_EXIT_LOWER_BOUND_MS = SHUTDOWN_HARD_EXIT_MS - 500
const IMMEDIATE_CRASH_EXIT_LIMIT_MS = 1_500

assert.equal(SHUTDOWN_HARD_EXIT_MS, EXPECTED_SHUTDOWN_HARD_EXIT_MS)
const READY_TIMEOUT_MS = 30_000
const POLL_INTERVAL_MS = 50
const POST_SHUTDOWN_DELAY_MS = 100
const SHUTDOWN_HOOK_DELAY_MS = 10

function forceKillPid(pid) {
  if (!pid || !Number.isInteger(pid) || pid <= 0) return
  if (process.platform !== "win32") {
    try {
      process.kill(-pid, "SIGKILL")
    } catch {
      // Process group may already be gone.
    }
  }
  try {
    process.kill(pid, "SIGKILL")
  } catch {
    // Process already exited.
  }
}

function isPidAlive(pid) {
  if (!pid || !Number.isInteger(pid) || pid <= 0) return false
  try {
    process.kill(pid, 0)
    return true
  } catch {
    return false
  }
}

async function waitForPidExit(pid, timeoutMs) {
  const started = Date.now()
  while (Date.now() - started <= timeoutMs) {
    if (!isPidAlive(pid)) {
      return { exited: true, elapsedMs: Date.now() - started }
    }
    await new Promise((resolve) => setTimeout(resolve, POLL_INTERVAL_MS))
  }
  return { exited: !isPidAlive(pid), elapsedMs: Date.now() - started }
}

function waitForStreamClose(stream) {
  if (!stream || stream.closed) return Promise.resolve()
  return new Promise((resolve) => {
    stream.once("close", resolve)
    stream.destroy()
  })
}

function waitForChildExit(child, timeoutMs) {
  if (child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve({ exited: true, code: child.exitCode, signal: child.signalCode, elapsedMs: 0 })
  }
  const started = Date.now()
  return new Promise((resolve) => {
    let settled = false
    const finish = (exited) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      child.off("exit", onExit)
      resolve({
        exited,
        code: child.exitCode,
        signal: child.signalCode,
        elapsedMs: Date.now() - started,
      })
    }
    const onExit = () => finish(true)
    const timer = setTimeout(() => finish(false), timeoutMs)
    child.once("exit", onExit)
  })
}

function createFixtureProject(dir, { hangClose = false } = {}) {
  const srcDir = join(dir, "src")
  const cacheDir = join(dir, "vite-cache")
  mkdirSync(srcDir, { recursive: true })
  writeFileSync(
    join(dir, "index.html"),
    "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/src/index.css\"></head><body><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>\n",
  )
  writeFileSync(join(srcDir, "main.tsx"), "export const ready = true\n")
  writeFileSync(join(srcDir, "index.css"), "body { margin: 0; }\n")
  writeFileSync(
    join(dir, "vite.config.ts"),
    `export default {
  plugins: [
    {
      name: "steve-web-server-test-hooks",
      configureServer(server) {
        if (${Boolean(hangClose)}) {
          server.close = () => new Promise(() => {})
        }
        server.middlewares.use((req, res, next) => {
          if (req.url === "/__trigger_write") {
            process.stdout.write("stdout-write-after-pipe-close\\n")
            server.config.logger.error("stderr-write-after-pipe-close")
            res.writeHead(200, { "content-type": "text/plain" })
            res.end("ok")
            return
          }
          if (req.url === "/__trigger_crash") {
            res.writeHead(200, { "content-type": "text/plain" })
            res.end("crashing")
            setTimeout(() => {
              throw new Error("forced uncaughtException while closing")
            }, ${SHUTDOWN_HOOK_DELAY_MS})
            return
          }
          next()
        })
      },
    },
  ],
}
`,
  )
  return { cacheDir }
}

async function spawnRealWebServer({ dir, cacheDir, detached = process.platform !== "win32" }) {
  const child = spawn(process.execPath, [SERVER_SCRIPT], {
    env: {
      ...process.env,
      STEVE_WEB_SERVER_ROOT: dir,
      STEVE_WEB_SERVER_CACHE_DIR: cacheDir,
    },
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    detached,
  })
  const logs = []
  child.stdout?.on("data", (d) => logs.push(String(d)))
  child.stderr?.on("data", (d) => logs.push(String(d)))

  const ready = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup()
      reject(new Error(`web-server did not emit ready within ${READY_TIMEOUT_MS} ms\nlogs:\n${logs.join("")}`))
    }, READY_TIMEOUT_MS)
    const onMessage = (msg) => {
      if (msg && typeof msg === "object" && msg.type === "ready") {
        cleanup()
        resolve(msg)
      }
    }
    const onExit = (code, signal) => {
      cleanup()
      reject(new Error(`web-server exited before ready (code=${code}, signal=${signal})\nlogs:\n${logs.join("")}`))
    }
    const onError = (err) => {
      cleanup()
      reject(err)
    }
    const cleanup = () => {
      clearTimeout(timer)
      child.off("message", onMessage)
      child.off("exit", onExit)
      child.off("error", onError)
    }
    child.on("message", onMessage)
    child.once("exit", onExit)
    child.once("error", onError)
  })

  return { child, ready, logs }
}

test(
  "SIGKILL on supervisor causes web-server child to exit within the hard-exit limit",
  { skip: process.platform === "win32" },
  async () => {
    const dir = mkdtempSync(join(tmpdir(), "steve-ws-sigkill-"))
    let supervisorProc = null
    let childPid = null
    const extraCacheDirs = []
    try {
      createFixtureProject(dir)
      const supervisorRunner = join(dir, "supervisor-runner.mjs")
      writeFileSync(
        supervisorRunner,
        `import { createWebServerSupervisor } from ${JSON.stringify(SUPERVISOR_MODULE)}
const supervisor = createWebServerSupervisor({
  webRoot: ${JSON.stringify(dir)},
  serverScript: ${JSON.stringify(SERVER_SCRIPT)},
  startTimeoutMs: ${READY_TIMEOUT_MS},
  log: () => {},
})
const started = await supervisor.start()
const cacheMatch = supervisor.getLogs().join("\\n").match(/cacheDir=([^,)]+)/)
if (typeof process.send === "function") {
  process.send({
    type: "started",
    pid: started.pid,
    base: started.base,
    cacheDir: cacheMatch ? cacheMatch[1] : null,
  })
}
setInterval(() => {}, 60_000)
`,
      )

      supervisorProc = spawn(process.execPath, [supervisorRunner], {
        stdio: ["ignore", "pipe", "pipe", "ipc"],
      })
      let supervisorErr = ""
      supervisorProc.stderr?.on("data", (d) => { supervisorErr += d })

      const started = await new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          cleanup()
          reject(new Error(`supervisor did not start server within ${READY_TIMEOUT_MS} ms\n${supervisorErr}`))
        }, READY_TIMEOUT_MS)
        const onMessage = (msg) => {
          if (msg && typeof msg === "object" && msg.type === "started") {
            cleanup()
            resolve(msg)
          }
        }
        const onExit = (code, signal) => {
          cleanup()
          reject(new Error(`supervisor exited prematurely (code=${code}, signal=${signal})\n${supervisorErr}`))
        }
        const cleanup = () => {
          clearTimeout(timer)
          supervisorProc.off("message", onMessage)
          supervisorProc.off("exit", onExit)
        }
        supervisorProc.on("message", onMessage)
        supervisorProc.once("exit", onExit)
      })

      childPid = started.pid
      if (started.cacheDir) extraCacheDirs.push(started.cacheDir)
      assert.ok(Number.isInteger(childPid) && childPid > 0, `expected valid child PID, got ${childPid}`)
      assert.equal(isPidAlive(childPid), true, `child PID ${childPid} should be running before SIGKILL`)

      const healthRes = await fetch(`${started.base}/__steve_test_health`)
      assert.equal(healthRes.status, 200)

      // Kill the supervisor without reaching close() — reproduces terminal/CI killer SIGKILL.
      process.kill(supervisorProc.pid, "SIGKILL")
      const supExit = await waitForChildExit(supervisorProc, EXIT_WAIT_MS)
      assert.equal(supExit.exited, true, "supervisor should terminate after SIGKILL")

      const childExit = await waitForPidExit(childPid, EXIT_WAIT_MS)
      assert.equal(
        childExit.exited,
        true,
        `orphaned web-server child PID ${childPid} survived supervisor SIGKILL past ${EXIT_WAIT_MS} ms`,
      )
    } finally {
      forceKillPid(childPid)
      forceKillPid(supervisorProc?.pid)
      for (const extraDir of extraCacheDirs) rmSync(extraDir, { recursive: true, force: true })
      rmSync(dir, { recursive: true, force: true })
    }
  },
)

test(
  "writing to closed stdout/stderr pipes causes web-server child to exit instead of busy-looping",
  async () => {
    const dir = mkdtempSync(join(tmpdir(), "steve-ws-epipe-"))
    let child = null
    try {
      const { cacheDir } = createFixtureProject(dir)
      const spawned = await spawnRealWebServer({ dir, cacheDir })
      child = spawned.child

      await Promise.all([waitForStreamClose(child.stdout), waitForStreamClose(child.stderr)])

      // Hold a slow request / keep-alive or trigger writes directly while stdout/stderr pipes have no reader.
      const res = await fetch(`${spawned.ready.base}/__trigger_write`)
      assert.equal(res.status, 200)
      await res.text()

      const exit = await waitForChildExit(child, EXIT_WAIT_MS)
      assert.equal(
        exit.exited,
        true,
        `web-server child PID ${child.pid} failed to exit within ${EXIT_WAIT_MS} ms after writing to closed pipes`,
      )
      assert.equal(exit.code, 0, `expected clean exit code 0 after broken pipe, got code=${exit.code}, signal=${exit.signal}`)
    } finally {
      forceKillPid(child?.pid)
      rmSync(dir, { recursive: true, force: true })
    }
  },
)

test(
  "hung server.close() is bounded by the shutdown hard-exit timer",
  async () => {
    const dir = mkdtempSync(join(tmpdir(), "steve-ws-hard-exit-"))
    let child = null
    try {
      const { cacheDir } = createFixtureProject(dir, { hangClose: true })
      const spawned = await spawnRealWebServer({ dir, cacheDir })
      child = spawned.child

      child.disconnect()
      const exit = await waitForChildExit(child, EXIT_WAIT_MS)
      assert.equal(
        exit.exited,
        true,
        `web-server PID ${child.pid} hung past hard-exit limit (${EXIT_WAIT_MS} ms) when server.close() never resolves`,
      )
      assert.equal(exit.code, 0, `expected exit code 0 on disconnect hard-exit, got code=${exit.code}`)
      assert.ok(
        exit.elapsedMs >= HARD_EXIT_LOWER_BOUND_MS,
        `expected hard-exit timer (~${EXPECTED_SHUTDOWN_HARD_EXIT_MS} ms), exited too early at ${exit.elapsedMs} ms`,
      )
    } finally {
      forceKillPid(child?.pid)
      rmSync(dir, { recursive: true, force: true })
    }
  },
)

test(
  "crashWithSnapshot exits immediately with code 1 when shutdown is already closing",
  async () => {
    const dir = mkdtempSync(join(tmpdir(), "steve-ws-reentrant-crash-"))
    let child = null
    try {
      const { cacheDir } = createFixtureProject(dir, { hangClose: true })
      const spawned = await spawnRealWebServer({ dir, cacheDir })
      child = spawned.child

      await Promise.all([waitForStreamClose(child.stdout), waitForStreamClose(child.stderr)])

      // Enter closing=true inside a hung server.close(), then provoke an uncaughtException.
      child.send({ type: "shutdown" })
      await new Promise((resolve) => setTimeout(resolve, POST_SHUTDOWN_DELAY_MS))

      const res = await fetch(`${spawned.ready.base}/__trigger_crash`)
      assert.equal(res.status, 200)
      await res.text()

      const exit = await waitForChildExit(child, IMMEDIATE_CRASH_EXIT_LIMIT_MS)
      assert.equal(
        exit.exited,
        true,
        `web-server PID ${child.pid} did not exit immediately on uncaughtException while closing (>${IMMEDIATE_CRASH_EXIT_LIMIT_MS} ms)`,
      )
      assert.equal(exit.code, 1, `expected crash exit code 1 while closing, got code=${exit.code}, signal=${exit.signal}`)
    } finally {
      forceKillPid(child?.pid)
      rmSync(dir, { recursive: true, force: true })
    }
  },
)
