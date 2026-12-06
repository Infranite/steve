import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import { test } from "node:test"
import ts from "typescript"
import { matchesConfigSpaceEvent, matchesSpaceViewEvent } from "../src/channels/space-events.ts"

function loadPersonasModule(initialScope = 1) {
  const source = ts.transpileModule(
    readFileSync(new URL("../src/data/personas.ts", import.meta.url), "utf8"),
    { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } },
  ).outputText

  let scope = initialScope
  const cache = new Map()
  const entry = (k) => {
    const key = JSON.stringify(k)
    let row = cache.get(key)
    if (!row) {
      row = { data: undefined, status: "pending", fetchStatus: "idle", inFlight: null, invalidated: false }
      cache.set(key, row)
    }
    return row
  }

  const qc = {
    getQueryState: (k) => {
      const row = cache.get(JSON.stringify(k))
      return row ? { fetchStatus: row.fetchStatus, status: row.status, isInvalidated: row.invalidated } : undefined
    },
    getQueryData: (k) => cache.get(JSON.stringify(k))?.data,
    invalidateQueries: async ({ queryKey }) => {
      const row = cache.get(JSON.stringify(queryKey))
      if (row) row.invalidated = true
    },
    removeQueries: ({ queryKey }) => {
      cache.delete(JSON.stringify(queryKey))
    },
    fetchQuery: ({ queryKey, queryFn }) => {
      const row = entry(queryKey)
      if (row.inFlight) return row.inFlight
      row.fetchStatus = "fetching"
      row.invalidated = false
      let p
      try {
        p = Promise.resolve(queryFn())
      } catch (err) {
        p = Promise.reject(err)
      }
      row.inFlight = p.then(
        (data) => {
          row.data = data
          row.status = "success"
          row.fetchStatus = "idle"
          row.inFlight = null
          return data
        },
        (err) => {
          row.status = "error"
          row.fetchStatus = "idle"
          row.inFlight = null
          throw err
        },
      )
      return row.inFlight
    },
  }

  const hubSubs = new Set()
  const exports = {}
  runInNewContext(source, {
    exports,
    require: (id) => {
      if (id === "@/api") return { modReq: async () => [] }
      if (id === "@/channels/space-events") return { matchesConfigSpaceEvent }
      if (id === "@/data/sync") return { qc, scopeKey: () => scope }
      if (id === "@/data/use-hub-query") {
        return {
          hubQueryKey: (k, s = scope) => ["hub", s, ...k],
          useHubQuery: (k, fn, opts) => ({ k, fn, opts }),
        }
      }
      if (id === "@/store") return { hubSubs }
      throw new Error(`Unexpected require: ${id}`)
    },
  })
  return { ...exports, qc, hubSubs, setScope: (s) => { scope = s } }
}

test("SpaceView matches only its own space id for space and chan_message events", () => {
  assert.equal(matchesSpaceViewEvent({ type: "space", id: "sp_1", ws: "default", kind: "config" }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "space", id: "sp_1", ws: "default", kind: "data" }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "space", id: "sp_2", ws: "default", kind: "data" }, "sp_1"), false)
  assert.equal(matchesSpaceViewEvent({ type: "chan_message", id: "m1", space_id: "sp_1", ws: "default", rev: 3 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "chan_message", id: "m2", space_id: "sp_2", ws: "default", rev: 4 }, "sp_1"), false)
  assert.equal(matchesSpaceViewEvent({ type: "persona", id: "per_1", ws: "default", rev: 5 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "channel", id: "conn_1", ws: "default", rev: 6 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "resync", id: "" }, "sp_1"), true)
})

test("matchesConfigSpaceEvent filters out data-plane space events and passes config/non-space events", () => {
  assert.equal(matchesConfigSpaceEvent({ type: "space", id: "sp_1", ws: "default", kind: "config" }), true)
  assert.equal(matchesConfigSpaceEvent({ type: "space", id: "sp_1", ws: "default", kind: "data" }), false)
  assert.equal(matchesConfigSpaceEvent({ type: "persona", id: "per_1", ws: "default", rev: 1 }), true)
  assert.equal(matchesConfigSpaceEvent({ type: "resync", id: "" }), true)
})

test("shared personas helper caches [" + '"channels", "personas"' + "] and re-fetches on mid-flight invalidation or error", async () => {
  const { PERSONAS_QUERY_KEY, PERSONAS_EVENTS, fetchSharedPersonas, invalidatePersonas, resetSharedPersonasForTest, qc, hubSubs } =
    loadPersonasModule()

  assert.deepEqual([...PERSONAS_QUERY_KEY], ["channels", "personas"])
  assert.ok(PERSONAS_EVENTS.includes("space_cleanup"), "PERSONAS_EVENTS must include space_cleanup")
  resetSharedPersonasForTest()

  let calls = 0
  let releaseFirst
  const firstLoader = () => {
    calls++
    if (calls === 1) {
      return new Promise((resolve) => {
        releaseFirst = () => resolve([{ id: "per_1", name: "First" }])
      })
    }
    if (calls === 3) {
      return Promise.reject(new Error("transient hub error"))
    }
    return Promise.resolve([{ id: `per_${calls}`, name: `Fresh_${calls}` }])
  }

  // Concurrent callers deduplicate onto the single in-flight fetch.
  const p1 = fetchSharedPersonas(firstLoader)
  const p2 = fetchSharedPersonas(firstLoader)
  assert.equal(calls, 1)

  // Event invalidation arriving while #1 is in-flight must NOT be swallowed once #1 lands.
  invalidatePersonas()
  releaseFirst()
  const [r1, r2] = await Promise.all([p1, p2])
  assert.equal(r1[0].name, "First")
  assert.equal(r2[0].name, "First")

  const r3 = await fetchSharedPersonas(firstLoader)
  assert.equal(calls, 2, "mid-flight invalidation must force next read to refetch")
  assert.equal(r3[0].name, "Fresh_2")

  // Subsequent steady-state reads hit shared cache until next invalidation.
  const r4 = await fetchSharedPersonas(firstLoader)
  assert.equal(calls, 2)
  assert.equal(r4[0].name, "Fresh_2")

  // space_cleanup invalidates shared personas cache as well.
  for (const sub of hubSubs) sub({ type: "space_cleanup", id: "acc_1", ws: "default", rev: 1 })
  await assert.rejects(fetchSharedPersonas(firstLoader), /transient hub error/)
  assert.equal(calls, 3)
  assert.equal(qc.getQueryState(["hub", 1, ...PERSONAS_QUERY_KEY])?.status, "error")

  const r5 = await fetchSharedPersonas(firstLoader)
  assert.equal(calls, 4, "error status must bypass cached short-circuit so next caller retries")
  assert.equal(r5[0].name, "Fresh_4")
})

test("shared personas caller joining after mid-flight invalidation does not receive pre-invalidation data", async () => {
  const { fetchSharedPersonas, invalidatePersonas, resetSharedPersonasForTest } = loadPersonasModule()
  resetSharedPersonasForTest()

  let calls = 0
  let releaseFirst
  const loader = () => {
    calls++
    if (calls === 1) {
      return new Promise((resolve) => {
        releaseFirst = () => resolve([{ id: "per_1", name: "First" }])
      })
    }
    return Promise.resolve([{ id: `per_${calls}`, name: `Fresh_${calls}` }])
  }

  const p1 = fetchSharedPersonas(loader)
  assert.equal(calls, 1)
  invalidatePersonas()
  // Caller #3 arrives AFTER the invalidation while #1 is still in-flight: must not settle on #1's stale data.
  const p3 = fetchSharedPersonas(loader)
  releaseFirst()
  const [r1, r3] = await Promise.all([p1, p3])
  assert.equal(r1[0].name, "First")
  assert.equal(r3[0].name, "Fresh_2", "post-invalidation joiner must trigger and receive fresh fetch")
  assert.equal(calls, 2)
})

test("shared personas hubSubs ignores data-plane space events and invalidates on config space events", async () => {
  const { fetchSharedPersonas, resetSharedPersonasForTest, hubSubs, usePersonas } = loadPersonasModule()
  resetSharedPersonasForTest()

  let calls = 0
  const loader = async () => {
    calls++
    return [{ id: `per_${calls}`, name: `Run_${calls}` }]
  }

  const first = await fetchSharedPersonas(loader)
  assert.equal(calls, 1)
  assert.equal(first[0].name, "Run_1")

  for (const sub of hubSubs) sub({ type: "space", id: "sp_sync", ws: "default", kind: "data" })
  const afterData = await fetchSharedPersonas(loader)
  assert.equal(calls, 1, "data-plane space event must NOT invalidate shared personas")
  assert.equal(afterData[0].name, "Run_1")

  for (const sub of hubSubs) sub({ type: "space", id: "sp_sync", ws: "default", kind: "config" })
  const afterConfig = await fetchSharedPersonas(loader)
  assert.equal(calls, 2, "config-plane space event must invalidate shared personas")
  assert.equal(afterConfig[0].name, "Run_2")

  const hookRes = usePersonas(loader)
  assert.equal(hookRes.opts.filter({ type: "space", id: "sp_sync", ws: "default", kind: "data" }), false)
  assert.equal(hookRes.opts.filter({ type: "space", id: "sp_sync", ws: "default", kind: "config" }), true)
})
