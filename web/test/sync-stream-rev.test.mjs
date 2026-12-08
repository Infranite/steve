import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { runInNewContext } from "node:vm"
import { QueryClient, timeoutManager } from "@tanstack/react-query"
import ts from "typescript"
import * as tbl from "../src/data/table.ts"

timeoutManager.setTimeoutProvider({
  setTimeout: (fn, ms) => setTimeout(fn, ms).unref(),
  clearTimeout,
  setInterval: (fn, ms) => setInterval(fn, ms).unref(),
  clearInterval,
})

const syncSource = readFileSync(new URL("../src/data/sync.ts", import.meta.url), "utf8")
const syncCode = ts.transpileModule(syncSource, {
  compilerOptions: {
    module: ts.ModuleKind.CommonJS,
    target: ts.ScriptTarget.ES2022,
    isolatedModules: true,
    esModuleInterop: true,
  },
}).outputText

const flushMicrotasks = () => new Promise((r) => setImmediate(r))

function loadSync() {
  const revs = new WeakMap()
  const timers = []
  const fallbackCalls = []
  let nextSnap = null
  const api = {
    snapshot: async () => {
      if (nextSnap instanceof Error) throw nextSnap
      return nextSnap
    },
    views: async (kind, ids) => {
      fallbackCalls.push({ kind, ids })
      return { rev: 0, views: [], missing: [] }
    },
    messagePage: async () => ({ rev: 0, views: [], next: null }),
    settledDecisions: async () => ({ rev: 0, views: [], next: null }),
  }
  const exports = {}
  runInNewContext(syncCode, {
    exports,
    require: (id) => {
      if (id === "@tanstack/react-query") return { QueryClient, useInfiniteQuery: () => ({}) }
      if (id === "react") return { useCallback: (fn) => fn, useEffect: () => {}, useSyncExternalStore: () => null }
      if (id === "@/api") return { api, revOf: (v) => (v && typeof v === "object" ? revs.get(v) ?? 0 : 0) }
      if (id === "@/i18n/decision") return { decisionText: () => "" }
      if (id === "./table") return tbl
      throw new Error(`unexpected import: ${id}`)
    },
    performance: { now: () => 0 },
    Date,
    setTimeout: (fn, ms) => {
      const t = { fn, ms, cancelled: false }
      timers.push(t)
      return t
    },
    clearTimeout: (t) => {
      if (t) t.cancelled = true
    },
  })
  const answerAt = (rev) => {
    const obj = { ok: true }
    revs.set(obj, rev)
    return obj
  }
  const setSnapshot = (epoch, rev, cursor = `${epoch}:${rev}`) => {
    nextSnap = {
      etag: `"${epoch}-${rev}"`,
      snapshot: {
        epoch,
        rev,
        cursor,
        views: { decision: [], item: [], session: [], message: { views: [], next: null } },
      },
    }
  }
  const fireTimers = async () => {
    const due = timers.splice(0)
    for (const t of due) {
      if (!t.cancelled) t.fn()
    }
    await flushMicrotasks()
  }
  return { sync: exports, answerAt, setSnapshot, setSnapshotError: (e) => { nextSnap = e }, fallbackCalls, fireTimers }
}

const mkItem = (id, rev) => ({ id, ws: "default", state: { kind: "active" }, archived: false, detail_stamp: rev })

test("multi-frame patch sharing one rev does not advance streamRev until trailing !more frame", async () => {
  const { sync, answerAt, setSnapshot, fallbackCalls } = loadSync()
  setSnapshot("ep-1", 10)
  await sync.loadViews()

  let settled = false
  const p = sync.settle(answerAt(12), "item", ["ST-1", "ST-2"], { allowStreamRev: true }).then(() => {
    settled = true
  })

  // First chunk of rev 12 updates only ST-1 and flags `more: true`: must NOT resolve early.
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 12,
    more: true,
    ops: [{ type: "item", op: "upsert", id: "ST-1", view: mkItem("ST-1", 12) }],
  })
  await flushMicrotasks()
  assert.equal(settled, false, "non-final `more: true` chunk must not resolve settle early")

  // Intermediate second chunk also carries `more: true`: still waiting.
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 12,
    more: true,
    ops: [{ type: "item", op: "upsert", id: "ST-9", view: mkItem("ST-9", 12) }],
  })
  await flushMicrotasks()
  assert.equal(settled, false, "second `more: true` chunk must not resolve settle early")

  // Final chunk omits `more` (even when ST-2 was hash-deduped / updated in an earlier commit): resolves now.
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 12,
    ops: [{ type: "item", op: "upsert", id: "ST-10", view: mkItem("ST-10", 12) }],
  })
  await p
  assert.equal(settled, true)
  assert.deepEqual(fallbackCalls, [])
})

test("loadViews resets streamRev when snapshot epoch changes across restarts without resetViews", async () => {
  const { sync, answerAt, setSnapshot, setSnapshotError, fallbackCalls } = loadSync()

  // (a) Initial snapshot fails (snapshotEpoch stays null), live patch raises streamRev to 5000.
  setSnapshotError(new Error("offline"))
  await assert.rejects(() => sync.loadViews(), /offline/)
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 5000,
    ops: [{ type: "item", op: "upsert", id: "ST-1", view: mkItem("ST-1", 5000) }],
  })

  // Hub restarts into epoch ep-2 at rev 1; reconnect reloads snapshot without resetViews().
  setSnapshot("ep-2", 1)
  await sync.loadViews()

  let settled = false
  const p = sync.settle(answerAt(2), "item", ["ST-2"], { allowStreamRev: true }).then(() => {
    settled = true
  })
  await flushMicrotasks()
  assert.equal(settled, false, "stale rev=5000 from before initial snapshot must not short-circuit ep-2 rev=2")

  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 2,
    ops: [{ type: "item", op: "upsert", id: "ST-other", view: mkItem("ST-other", 2) }],
  })
  await p
  assert.equal(settled, true)

  // Same-epoch reload preserves streamRev (2).
  setSnapshot("ep-2", 2)
  await sync.loadViews()
  await sync.settle(answerAt(2), "item", ["ST-dedup"], { allowStreamRev: true })

  // (b) Subsequent Hub restart ep-2 -> ep-3 resets streamRev again.
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 900,
    ops: [{ type: "item", op: "upsert", id: "ST-other", view: mkItem("ST-other", 900) }],
  })
  setSnapshot("ep-3", 1)
  await sync.loadViews()
  let settledEp3 = false
  const p3 = sync.settle(answerAt(5), "item", ["ST-3"], { allowStreamRev: true }).then(() => {
    settledEp3 = true
  })
  await flushMicrotasks()
  assert.equal(settledEp3, false, "ep-2 rev=900 must be cleared on ep-3 snapshot")
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 5,
    ops: [{ type: "item", op: "upsert", id: "ST-3", view: mkItem("ST-3", 5) }],
  })
  await p3
  assert.equal(settledEp3, true)
  assert.deepEqual(fallbackCalls, [])
})

test("default settle (without allowStreamRev) requires target entity rev and still falls back after 1s", async () => {
  const { sync, answerAt, setSnapshot, fallbackCalls, fireTimers } = loadSync()
  setSnapshot("ep-1", 1)
  await sync.loadViews()

  let settled = false
  const p = sync.settle(answerAt(5), "item", ["ST-new"]).then(() => {
    settled = true
  })

  // Unrelated final patch reaches rev 5; non-opt-in settle must NOT resolve early.
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 5,
    ops: [{ type: "item", op: "upsert", id: "ST-unrelated", view: mkItem("ST-unrelated", 5) }],
  })
  await flushMicrotasks()
  assert.equal(settled, false, "default settle must ignore unrelated streamRev advancement")

  await fireTimers()
  await p
  assert.equal(settled, true)
  assert.deepEqual(fallbackCalls, [{ kind: "item", ids: ["ST-new"] }])
})

test("resetViews clears snapshotEpoch and streamRev and cancels pending opt-in settle cleanly", async () => {
  const { sync, answerAt, setSnapshot, fallbackCalls } = loadSync()
  setSnapshot("ep-1", 1)
  await sync.loadViews()
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 50,
    ops: [{ type: "item", op: "upsert", id: "ST-1", view: mkItem("ST-1", 50) }],
  })

  const pending = sync.settle(answerAt(60), "item", ["ST-2"], { allowStreamRev: true })
  sync.resetViews()
  await pending

  let afterReset = false
  const p2 = sync.settle(answerAt(10), "item", ["ST-3"], { allowStreamRev: true }).then(() => {
    afterReset = true
  })
  await flushMicrotasks()
  assert.equal(afterReset, false, "streamRev must be reset to 0 by resetViews()")
  sync.applyPatch({
    type: "patch",
    ws: "default",
    rev: 10,
    ops: [{ type: "item", op: "upsert", id: "ST-3", view: mkItem("ST-3", 10) }],
  })
  await p2
  assert.equal(afterReset, true)
  assert.deepEqual(fallbackCalls, [])
})
