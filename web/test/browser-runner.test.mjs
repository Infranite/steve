// Contract tests for web-server-supervisor: fail-fast on hung/crashed test server, log/memory diagnostics,
// automatic restart without retrying interrupted tests, restart cap, and process-group cleanup on test timeout.
import assert from "node:assert/strict"
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import test from "node:test"
import { createWebServerSupervisor, runBrowserSuite } from "./support/web-server-supervisor.mjs"

function createTempHarness(dir) {
  const serverScript = join(dir, "fake-server.mjs")
  const genFile = join(dir, "gen.txt")
  writeFileSync(genFile, "0")

  writeFileSync(
    serverScript,
    `import { createServer } from "node:http"
import { readFileSync, writeFileSync } from "node:fs"
const gen = Number(readFileSync(${JSON.stringify(genFile)}, "utf8")) + 1
writeFileSync(${JSON.stringify(genFile)}, String(gen))
const mode = process.env.FAKE_SERVER_MODE || "hang-once"
let hung = false
const server = createServer((req, res) => {
  if (req.url === "/__steve_test_health") {
    if (hung) return
    res.writeHead(200, { "content-type": "application/json" })
    res.end(JSON.stringify({ ok: true, pid: process.pid, port: server.address().port, uptimeMs: 10, rssMb: 42, heapUsedMb: 18, heapTotalMb: 32, externalMb: 2, requests: 1, error5xx: 0, inFlightCount: 0, oldestInFlight: null }))
    return
  }
  if (req.url === "/trigger-hang") {
    const shouldHang = mode === "always-hang" || (mode === "hang-once" && gen === 1)
    if (shouldHang) {
      hung = true
      process.stderr.write("[fake-server] diagnostic log before stall (gen=" + gen + ")\\n")
    }
    res.writeHead(200); res.end("ok"); return
  }
  if (req.url === "/trigger-crash" && gen === 1) {
    process.stderr.write("[fake-server] fatal OOM marker\\n")
    res.writeHead(200); res.end("crashing")
    setTimeout(() => process.exit(137), 30)
    return
  }
  res.writeHead(200); res.end("ok:" + gen)
})
server.listen(0, "127.0.0.1", () => {
  const port = server.address().port
  const base = "http://127.0.0.1:" + port
  process.stderr.write("[fake-server] ready gen=" + gen + " on " + base + "\\n")
  process.send({ type: "ready", base, port, pid: process.pid, warmupMs: 1, health: { ok: true, rssMb: 42, heapUsedMb: 18, heapTotalMb: 32, inFlightCount: 0, oldestInFlight: null } })
})
process.on("message", (m) => { if (m?.type === "shutdown") server.close(() => process.exit(0)) })
process.on("SIGTERM", () => server.close(() => process.exit(0)))
`,
  )
  return { serverScript, genFile }
}

function writeTestScript(dir, name, body) {
  const file = join(dir, `${name}.mjs`)
  writeFileSync(file, body)
  return file
}

test("hung web server aborts active test immediately, prints diagnostics, restarts once, and continues queue without retrying aborted test", async () => {
  const dir = mkdtempSync(join(tmpdir(), "steve-runner-hang-"))
  const logs = []
  try {
    const { serverScript } = createTempHarness(dir)
    const files = {
      "test-hang": writeTestScript(
        dir,
        "test-hang",
        `await fetch(process.env.STEVE_TEST_WEB + "/trigger-hang")
setInterval(() => {}, 1000)`,
      ),
      "test-pass": writeTestScript(
        dir,
        "test-pass",
        `const res = await fetch(process.env.STEVE_TEST_WEB + "/ok")
const body = await res.text()
if (!res.ok || body !== "ok:2") throw new Error("unexpected response: " + body)`,
      ),
    }

    const supervisor = createWebServerSupervisor({
      webRoot: dir,
      serverScript,
      healthIntervalMs: 80,
      healthProbeTimeoutMs: 120,
      healthFailureThreshold: 2,
      startTimeoutMs: 5_000,
      maxRestarts: 2,
      killGraceMs: 200,
      log: (line) => logs.push(line),
      serverEnv: { FAKE_SERVER_MODE: "hang-once" },
    })

    const started = Date.now()
    let result
    try {
      await supervisor.start()
      result = await runBrowserSuite({
        names: ["test-hang", "test-pass"],
        jobs: 1,
        testFileFor: (name) => files[name],
        supervisor,
        testLimitMs: 30_000,
        killGraceMs: 200,
        log: (line) => logs.push(line),
      })
    } finally {
      await supervisor.close()
    }

    const elapsedMs = Date.now() - started
    assert.ok(elapsedMs < 10_000, `hung test should abort fast, took ${elapsedMs} ms`)
    assert.deepEqual(result.failed, ["test-hang"])
    assert.deepEqual(result.aborted, ["test-hang"])
    assert.equal(result.fatalServerError, null)
    assert.equal(result.restarts.length, 1)
    assert.notEqual(result.restarts[0].oldPort, result.restarts[0].newPort)

    const output = logs.join("\n")
    assert.match(output, /\[fake-server\] diagnostic log before stall \(gen=1\)/)
    assert.match(output, /rss=42MB heap=18\/32MB/)
    assert.match(output, /\[web-server\] RESTART #1\/2:/)
    assert.match(output, /ok\s+test-pass/)
    assert.equal(output.match(/ok\s+test-hang/g), null, "interrupted test must not be retried")
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test("crashed web server triggers immediate abort, log dump, restart, and remaining tests pass", async () => {
  const dir = mkdtempSync(join(tmpdir(), "steve-runner-crash-"))
  const logs = []
  try {
    const { serverScript } = createTempHarness(dir)
    const files = {
      "test-crash": writeTestScript(
        dir,
        "test-crash",
        `await fetch(process.env.STEVE_TEST_WEB + "/trigger-crash")
setInterval(() => {}, 1000)`,
      ),
      "test-after": writeTestScript(
        dir,
        "test-after",
        `const res = await fetch(process.env.STEVE_TEST_WEB + "/ok")
if (await res.text() !== "ok:2") process.exit(1)`,
      ),
    }

    const supervisor = createWebServerSupervisor({
      webRoot: dir,
      serverScript,
      healthIntervalMs: 10_000,
      healthProbeTimeoutMs: 500,
      healthFailureThreshold: 2,
      startTimeoutMs: 5_000,
      maxRestarts: 2,
      killGraceMs: 200,
      log: (line) => logs.push(line),
    })

    const started = Date.now()
    let result
    try {
      await supervisor.start()
      result = await runBrowserSuite({
        names: ["test-crash", "test-after"],
        jobs: 1,
        testFileFor: (name) => files[name],
        supervisor,
        testLimitMs: 30_000,
        killGraceMs: 200,
        log: (line) => logs.push(line),
      })
    } finally {
      await supervisor.close()
    }

    assert.ok(Date.now() - started < 10_000, "crash should abort test immediately without waiting for health interval")
    assert.deepEqual(result.failed, ["test-crash"])
    assert.equal(result.restarts.length, 1)
    assert.equal(result.fatalServerError, null)

    const output = logs.join("\n")
    assert.match(output, /\[fake-server\] fatal OOM marker/)
    assert.match(output, /server exited unexpectedly \(code=137/)
    assert.match(output, /ok\s+test-after/)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test("restart limit caps repeated server failures instead of looping indefinitely", async () => {
  const dir = mkdtempSync(join(tmpdir(), "steve-runner-cap-"))
  const logs = []
  try {
    const { serverScript } = createTempHarness(dir)
    const files = {
      "test-hang-1": writeTestScript(dir, "test-hang-1", `await fetch(process.env.STEVE_TEST_WEB + "/trigger-hang"); setInterval(() => {}, 1000)`),
      "test-hang-2": writeTestScript(dir, "test-hang-2", `await fetch(process.env.STEVE_TEST_WEB + "/trigger-hang"); setInterval(() => {}, 1000)`),
      "test-queued": writeTestScript(dir, "test-queued", `process.exit(0)`),
    }

    const supervisor = createWebServerSupervisor({
      webRoot: dir,
      serverScript,
      healthIntervalMs: 80,
      healthProbeTimeoutMs: 120,
      healthFailureThreshold: 2,
      startTimeoutMs: 5_000,
      maxRestarts: 1,
      killGraceMs: 200,
      log: (line) => logs.push(line),
      serverEnv: { FAKE_SERVER_MODE: "always-hang" },
    })

    let result
    try {
      await supervisor.start()
      result = await runBrowserSuite({
        names: ["test-hang-1", "test-hang-2", "test-queued"],
        jobs: 1,
        testFileFor: (name) => files[name],
        supervisor,
        testLimitMs: 30_000,
        killGraceMs: 200,
        log: (line) => logs.push(line),
      })
    } finally {
      await supervisor.close()
    }

    assert.equal(result.restarts.length, 1)
    assert.match(result.fatalServerError ?? "", /restart limit reached \(1\)/)
    assert.deepEqual(result.failed, ["test-hang-1", "test-hang-2"])
    assert.doesNotMatch(logs.join("\n"), /test-queued/)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test("test timeout terminates both the test process and its child processes", { skip: process.platform === "win32" }, async () => {
  const dir = mkdtempSync(join(tmpdir(), "steve-runner-pgid-"))
  const pidFile = join(dir, "grandchild.pid")
  try {
    const { serverScript } = createTempHarness(dir)
    const testFile = writeTestScript(
      dir,
      "test-orphan",
      `import { spawn } from "node:child_process"
import { writeFileSync } from "node:fs"
const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" })
writeFileSync(${JSON.stringify(pidFile)}, String(child.pid))
setInterval(() => {}, 1000)`,
    )

    const supervisor = createWebServerSupervisor({
      webRoot: dir,
      serverScript,
      healthIntervalMs: 5_000,
      healthProbeTimeoutMs: 500,
      startTimeoutMs: 5_000,
      killGraceMs: 200,
      log: () => {},
    })

    let result
    try {
      await supervisor.start()
      result = await runBrowserSuite({
        names: ["test-orphan"],
        jobs: 1,
        testFileFor: () => testFile,
        supervisor,
        testLimitMs: 1200,
        killGraceMs: 200,
        log: () => {},
      })
    } finally {
      await supervisor.close()
    }

    assert.deepEqual(result.failed, ["test-orphan"])
    const grandchildPid = Number(readFileSync(pidFile, "utf8").trim())
    assert.ok(Number.isInteger(grandchildPid) && grandchildPid > 0)

    let alive = true
    for (let i = 0; i < 20; i++) {
      try {
        process.kill(grandchildPid, 0)
        await new Promise((r) => setTimeout(r, 50))
      } catch {
        alive = false
        break
      }
    }
    assert.equal(alive, false, `grandchild PID ${grandchildPid} should have been terminated with test process group`)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})
