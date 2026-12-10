import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import { test } from "node:test"
import ts from "typescript"

const source = ts.transpileModule(
  readFileSync(new URL("../src/data/use-hub-query.ts", import.meta.url), "utf8"),
  { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } },
).outputText

class HubError extends Error {
  status
  constructor(status, msg) { super(msg); this.status = status }
}
class Unauthenticated extends Error {
  login
  constructor(login) { super("unauthenticated"); this.login = login }
}

function harness(queryResult, initialScope = 1, extra = {}) {
  let scope = initialScope, emitted = 0, lastQueryOpts = null, lastEvents = null, lastSet = null
  const hooks = []
  const st = { login: null }
  const qc = {
    setQueryData: (key, v) => { lastSet = { key, v } },
    ...(extra.invalidateQueries ? { invalidateQueries: extra.invalidateQueries } : {}),
    ...(extra.getQueryState ? { getQueryState: extra.getQueryState } : {}),
  }
  const exports = {}
  runInNewContext(source, {
    exports,
    ...(extra.globals ?? {}),
    require: (id) => {
      if (id === "react") return {
        useCallback: (fn) => fn,
        useEffect: (fn) => { hooks.push(fn()) },
        useRef: (initial) => ({ current: initial }),
      }
      if (id === "@tanstack/react-query") return {
        hashKey: (k) => JSON.stringify(k),
        useQuery: (opts) => { lastQueryOpts = opts; return typeof queryResult === "function" ? queryResult() : queryResult },
      }
      if (id === "@/api") return { HubError, Unauthenticated }
      if (id === "@/data/sync") return { qc, scopeKey: () => scope }
      if (id === "@/store") return {
        st,
        emit: () => { emitted++ },
        useHubEvents: (events, fn, ms, opts = {}) => { lastEvents = { events, fn, ms, filter: opts.filter } },
      }
      throw new Error(`unexpected require: ${id}`)
    },
  })
  const triggerEvent = (ev = { type: lastEvents?.events?.[0] ?? "space", id: "e1", ws: "default" }) => {
    if (!lastEvents) return
    if (!lastEvents.filter || lastEvents.filter(ev)) lastEvents.fn()
  }
  const cleanup = () => { for (const c of hooks) if (typeof c === "function") c() }
  return {
    exports,
    st,
    get emitted() { return emitted },
    get lastQueryOpts() { return lastQueryOpts },
    get lastEvents() { return lastEvents },
    get lastSet() { return lastSet },
    setScope(n) { scope = n },
    triggerEvent,
    cleanup,
  }
}

test("useHubQuery scopes keys by workspace, surfaces HubError status, and wires reload/set", async () => {
  let refetches = 0
  const h = harness({
    data: { items: [1] },
    error: new HubError(404, "missing"),
    isPending: false,
    dataUpdatedAt: 12345,
    refetch: async () => { refetches++ },
  }, 7)
  const q = h.exports.useHubQuery(["mail", "thread", "t1"], async () => ({ items: [1] }), { events: ["mail"], debounceMs: 200 })
  assert.deepEqual([...h.lastQueryOpts.queryKey], ["hub", 7, "mail", "thread", "t1"])
  assert.equal(h.lastQueryOpts.staleTime, 0)
  assert.equal(q.status, 404)
  assert.equal(q.updatedAt, 12345)
  assert.deepEqual([...h.lastEvents.events], ["mail"])
  assert.equal(h.lastEvents.ms, 200)
  await q.reload()
  assert.equal(refetches, 1)
  h.lastEvents.fn()
  assert.equal(refetches, 2)
  q.set({ items: [2] })
  assert.deepEqual(JSON.parse(JSON.stringify(h.lastSet)), { key: ["hub", 7, "mail", "thread", "t1"], v: { items: [2] } })
})

test("useHubQuery routes Unauthenticated to sign-in without exposing an error state", async () => {
  const unauth = new Unauthenticated("/auth/dev")
  const h = harness({
    data: undefined,
    error: unauth,
    isPending: false,
    dataUpdatedAt: 0,
    refetch: async () => {},
  }, 2)
  const q = h.exports.useHubQuery(["stats", "summary"], async () => { throw unauth }, { events: ["stats"], live: false })
  assert.equal(q.error, null)
  assert.equal(q.loading, true)
  assert.deepEqual([...h.lastEvents.events], [])
  await assert.rejects(() => h.lastQueryOpts.queryFn({ signal: new AbortController().signal }), (e) => e === unauth)
  assert.equal(h.st.login, "/auth/dev")
  assert.equal(h.emitted, 1)
})

test("useHubQuery only reads lazy ctx.signal when abortable is explicitly enabled", async () => {
  const baseQuery = {
    data: undefined,
    error: null,
    isPending: false,
    dataUpdatedAt: 0,
    refetch: async () => {},
  }
  const ac = new AbortController()
  let reads = 0
  const makeCtx = () => {
    const ctx = {}
    Object.defineProperty(ctx, "signal", {
      enumerable: true,
      get() {
        reads++
        return ac.signal
      },
    })
    return ctx
  }

  // Default (abortable omitted / false): never reads ctx.signal even if fn accepts an argument.
  const h0 = harness(baseQuery, 1)
  h0.exports.useHubQuery(["no-signal"], async (sig) => sig ?? "ok")
  assert.equal(await h0.lastQueryOpts.queryFn(makeCtx()), "ok")
  assert.equal(reads, 0)

  const hFalse = harness(baseQuery, 1)
  hFalse.exports.useHubQuery(["abort-false"], async (sig) => sig ?? "ok", { abortable: false })
  assert.equal(await hFalse.lastQueryOpts.queryFn(makeCtx()), "ok")
  assert.equal(reads, 0)

  const h1 = harness(baseQuery, 1)
  h1.exports.useHubQuery(["with-signal"], async (signal) => signal, { abortable: true })
  assert.equal(await h1.lastQueryOpts.queryFn(makeCtx()), ac.signal)
  assert.equal(reads, 1)
})

const flush = () => new Promise((r) => setTimeout(r, 0))

test("useHubQuery keeps max 1 in-flight with cancelRefetch:false and runs 1 trailing dirty refetch after SSE bursts", async () => {
  const calls = []
  const deferreds = []
  let inFlight = 0, maxInFlight = 0
  const h = harness({
    data: undefined,
    error: null,
    isPending: false,
    dataUpdatedAt: 0,
    refetch: async (opts) => {
      calls.push(opts)
      inFlight++
      maxInFlight = Math.max(maxInFlight, inFlight)
      return new Promise((resolve) => deferreds.push(() => {
        inFlight--
        resolve()
      }))
    },
  }, 11)
  try {
    h.exports.useHubQuery(["channels", "personas"], async () => [], { events: ["space"] })
    assert.deepEqual([...h.lastEvents.events], ["space"])

    // Burst 3 SSE events while refetch #1 stays unresolved: must NOT cancel or start #2 concurrently.
    h.triggerEvent({ type: "space", id: "sp_1", kind: "config" })
    h.triggerEvent({ type: "space", id: "sp_2", kind: "config" })
    h.triggerEvent({ type: "space", id: "sp_3", kind: "config" })
    await flush()

    assert.equal(calls.length, 1, "must start at most one refetch while first is in-flight")
    assert.equal(calls[0]?.cancelRefetch, false, "must pass cancelRefetch: false")
    assert.equal(maxInFlight, 1, "max concurrent in-flight refetch must be 1")

    // Settle refetch #1 -> trailing dirty refetch #2 runs once covering sp_2 & sp_3.
    deferreds.shift()()
    await flush()
    assert.equal(calls.length, 2, "must run one trailing dirty refetch after settlement")
    assert.equal(calls[1]?.cancelRefetch, false)
    assert.equal(maxInFlight, 1)

    deferreds.shift()()
    await flush()
    assert.equal(calls.length, 2, "no third refetch without new events")
  } finally {
    h.cleanup()
  }
})

test("useHubQuery joins an active initial load and performs 1 trailing dirty refetch when events arrive mid-load", async () => {
  let fetchStatus = "fetching"
  const refetchCalls = []
  let resolveInitial, resolveTrailing
  const initialPromise = new Promise((r) => { resolveInitial = () => { fetchStatus = "idle"; r() } })
  const trailingPromise = new Promise((r) => { resolveTrailing = r })
  const h = harness({
    data: undefined,
    error: null,
    isPending: true,
    dataUpdatedAt: 0,
    refetch: async (opts) => {
      refetchCalls.push(opts)
      return refetchCalls.length === 1 ? initialPromise : trailingPromise
    },
  }, 12, { getQueryState: () => ({ fetchStatus }) })
  try {
    h.exports.useHubQuery(["integrations", "channels"], async () => [], { events: ["space"] })
    h.triggerEvent({ type: "space", id: "sp_during_init", kind: "config" })
    await flush()
    assert.equal(refetchCalls.length, 1)
    assert.equal(refetchCalls[0]?.cancelRefetch, false)

    resolveInitial()
    await flush()
    assert.equal(refetchCalls.length, 2, "event during initial fetch must not be dropped")
    resolveTrailing()
    await flush()
  } finally {
    h.cleanup()
  }
})

test("useHubQuery deduplicates identical SSE event across sibling hooks sharing the same queryKey and does not loop on rejection", async () => {
  const sharedSubs = []
  let refetches = 0, shouldReject = true
  const exportsA = {}, exportsB = {}
  const sharedQc = { setQueryData: () => {}, getQueryState: () => ({ fetchStatus: "idle" }) }
  const makeReq = (exportsTarget) => (id) => {
    if (id === "react") return {
      useCallback: (fn) => fn,
      useEffect: (fn) => { fn() },
      useRef: (initial) => ({ current: initial }),
    }
    if (id === "@tanstack/react-query") return {
      hashKey: (k) => JSON.stringify(k),
      useQuery: () => ({
        data: undefined,
        error: null,
        isPending: false,
        dataUpdatedAt: 0,
        refetch: async () => {
          refetches++
          if (shouldReject) throw new Error("transient fail")
        },
      }),
    }
    if (id === "@/api") return { HubError, Unauthenticated }
    if (id === "@/data/sync") return { qc: sharedQc, scopeKey: () => 99 }
    if (id === "@/store") return {
      st: { login: null },
      emit: () => {},
      useHubEvents: (events, fn, _ms, opts = {}) => { sharedSubs.push({ events, fn, filter: opts.filter, target: exportsTarget }) },
    }
    throw new Error(`unexpected require: ${id}`)
  }
  runInNewContext(source, { exports: exportsA, require: makeReq(exportsA) })
  // Load second module consumer via same shared module state? Test two hooks inside same module instance!
  const multiExports = {}
  const multiSubs = []
  runInNewContext(source, {
    exports: multiExports,
    require: (id) => {
      if (id === "react") return {
        useCallback: (fn) => fn,
        useEffect: (fn) => { fn() },
        useRef: (initial) => ({ current: initial }),
      }
      if (id === "@tanstack/react-query") return {
        hashKey: (k) => JSON.stringify(k),
        useQuery: () => ({
          data: undefined,
          error: null,
          isPending: false,
          dataUpdatedAt: 0,
          refetch: async () => {
            refetches++
            if (shouldReject) return Promise.reject(new Error("boom"))
          },
        }),
      }
      if (id === "@/api") return { HubError, Unauthenticated }
      if (id === "@/data/sync") return { qc: sharedQc, scopeKey: () => 99 }
      if (id === "@/store") return {
        st: { login: null },
        emit: () => {},
        useHubEvents: (_events, fn, _ms, opts = {}) => { multiSubs.push({ fn, filter: opts.filter }) },
      }
      throw new Error(`unexpected require: ${id}`)
    },
  })

  multiExports.useHubQuery(["channels", "personas"], async () => [], { events: ["space"] })
  multiExports.useHubQuery(["channels", "personas"], async () => [], { events: ["space"] })
  assert.equal(multiSubs.length, 2)

  const sameEvent = { type: "space", id: "sp_shared", kind: "config" }
  for (const s of multiSubs) if (!s.filter || s.filter(sameEvent)) s.fn()
  await flush()
  assert.equal(refetches, 1, "same SSE event across two hooks sharing a queryKey must trigger 1 fetch, not 2, and rejection must not loop")

  shouldReject = false
  const nextEvent = { type: "space", id: "sp_next", kind: "config" }
  if (!multiSubs[0].filter || multiSubs[0].filter(nextEvent)) multiSubs[0].fn()
  await flush()
  assert.equal(refetches, 2)
})

test("useHubQuery cleans coalescer map on unmount, avoids unmounted drain refetch, and invalidates instead", async () => {
  const invalidated = []
  const deferreds = []
  let refetches = 0
  const h = harness({
    data: [],
    error: null,
    isPending: false,
    dataUpdatedAt: 1,
    refetch: async () => {
      refetches++
      return new Promise((resolve) => deferreds.push(resolve))
    },
  }, 21, {
    invalidateQueries: (arg) => { invalidated.push(arg) },
  })
  assert.equal(typeof h.exports.coalescerCountForTest, "function", "coalescerCountForTest must be exported")
  assert.equal(h.exports.coalescerCountForTest(), 0)

  // Unsubscribed queries must not leave coalescer entries behind.
  h.exports.useHubQuery(["idle", "no-events"], async () => [])
  await h.lastQueryOpts.queryFn({ signal: new AbortController().signal })
  assert.equal(h.exports.coalescerCountForTest(), 0)

  // Subscribed query registers a coalescer and cleans up on unmount when idle.
  h.exports.useHubQuery(["channels", "personas"], async () => [], { events: ["space"] })
  assert.equal(h.exports.coalescerCountForTest(), 1)

  // Start an in-flight refetch, deliver a newer event, then unmount BEFORE the first refetch resolves.
  h.triggerEvent({ type: "space", id: "sp_1", kind: "config" })
  await flush()
  assert.equal(refetches, 1)
  h.triggerEvent({ type: "space", id: "sp_2", kind: "config" })
  h.cleanup()

  // Settling the first refetch after unmount must NOT call the unmounted runner again;
  // instead it must mark the query invalidated without refetching and delete the coalescer.
  deferreds.shift()()
  await flush()
  assert.equal(refetches, 1, "unmounted drain must not fire a trailing refetch through an unmounted runner")
  assert.equal(invalidated.length, 1, "unmounted dirty drain must call qc.invalidateQueries")
  assert.equal(invalidated[0]?.refetchType, "none")
  assert.equal(h.exports.coalescerCountForTest(), 0, "coalescer entry must be deleted after unmount settles")
})

test("useHubQuery refetchOnVisible refreshes once after cooldown on visibility/focus transitions only", async () => {
  const docListeners = new Map()
  const winListeners = new Map()
  let visibilityState = "visible"
  let now = 100_000
  let refetches = 0
  const addTo = (map) => (ev, fn) => {
    let set = map.get(ev)
    if (!set) { set = new Set(); map.set(ev, set) }
    set.add(fn)
  }
  const removeFrom = (map) => (ev, fn) => { map.get(ev)?.delete(fn) }
  const fireDoc = (ev) => { for (const fn of [...(docListeners.get(ev) ?? [])]) fn() }
  const fireWin = (ev) => { for (const fn of [...(winListeners.get(ev) ?? [])]) fn() }

  const h = harness({
    data: { ok: true },
    error: null,
    isPending: false,
    dataUpdatedAt: now,
    refetch: async () => { refetches++ },
  }, 22, {
    globals: {
      Date: Object.assign(function (...a) { return new Date(...a) }, { now: () => now }),
      document: {
        get visibilityState() { return visibilityState },
        addEventListener: addTo(docListeners),
        removeEventListener: removeFrom(docListeners),
      },
      window: {
        addEventListener: addTo(winListeners),
        removeEventListener: removeFrom(winListeners),
      },
    },
  })

  try {
    h.exports.useHubQuery(["integrations", "all"], async () => ({ ok: true }), {
      events: ["connection"],
      refetchOnVisible: true,
    })
    await h.lastQueryOpts.queryFn({ signal: new AbortController().signal })

    // Idle tab: 0 refetches.
    await flush()
    assert.equal(refetches, 0)

    // Quick switch within 30s cooldown: 0 refetches.
    visibilityState = "hidden"
    fireDoc("visibilitychange")
    now += 5_000
    visibilityState = "visible"
    fireDoc("visibilitychange")
    await flush()
    assert.equal(refetches, 0, "switch within cooldown must not refetch")

    // Transition hidden -> visible after 30s cooldown: 1 refetch.
    visibilityState = "hidden"
    fireDoc("visibilitychange")
    now += 31_000
    visibilityState = "visible"
    fireDoc("visibilitychange")
    await flush()
    assert.equal(refetches, 1, "returning visible after cooldown must refetch once")

    // Window focus without prior blur, or focus within cooldown: 0 refetches.
    fireWin("focus")
    await flush()
    assert.equal(refetches, 1)

    fireWin("blur")
    now += 10_000
    fireWin("focus")
    await flush()
    assert.equal(refetches, 1, "focus within cooldown must not refetch")

    // Blur -> focus after cooldown while visible: 1 refetch.
    fireWin("blur")
    now += 31_000
    fireWin("focus")
    await flush()
    assert.equal(refetches, 2, "window refocus after blur and cooldown must refetch once")
  } finally {
    h.cleanup()
  }
  assert.equal(docListeners.get("visibilitychange")?.size ?? 0, 0, "cleanup removes visibilitychange listener")
  assert.equal(winListeners.get("focus")?.size ?? 0, 0, "cleanup removes focus listener")
  assert.equal(winListeners.get("blur")?.size ?? 0, 0, "cleanup removes blur listener")
})

test("useHubQuery invalidates the drained key instead of a newer switched queryKey", async () => {
  const invalidated = []
  const deferreds = []
  const refSlots = []
  const prevEffects = new Map()
  let refIdx = 0
  let effectIdx = 0
  let activeSub = null
  const exports = {}
  const qc = {
    setQueryData: () => {},
    getQueryState: () => ({ fetchStatus: "idle" }),
    invalidateQueries: (arg) => { invalidated.push(arg) },
  }
  runInNewContext(source, {
    exports,
    require: (id) => {
      if (id === "react") return {
        useCallback: (fn) => fn,
        useEffect: (fn, deps) => {
          const i = effectIdx++
          const prev = prevEffects.get(i)
          const changed = !prev || !deps || deps.length !== prev.deps.length || deps.some((d, j) => !Object.is(d, prev.deps[j]))
          if (changed) {
            if (typeof prev?.cleanup === "function") prev.cleanup()
            prevEffects.set(i, { deps, cleanup: fn() })
          }
        },
        useRef: (initial) => {
          const i = refIdx++
          if (i >= refSlots.length) refSlots.push({ current: initial })
          return refSlots[i]
        },
      }
      if (id === "@tanstack/react-query") return {
        hashKey: (k) => JSON.stringify(k),
        useQuery: () => ({
          data: [],
          error: null,
          isPending: false,
          dataUpdatedAt: 1,
          refetch: async () => new Promise((resolve) => deferreds.push(resolve)),
        }),
      }
      if (id === "@/api") return { HubError, Unauthenticated }
      if (id === "@/data/sync") return { qc, scopeKey: () => 23 }
      if (id === "@/store") return {
        st: { login: null },
        emit: () => {},
        useHubEvents: (_events, fn, _ms, opts = {}) => { activeSub = { fn, filter: opts.filter } },
      }
      throw new Error(`unexpected require: ${id}`)
    },
  })

  const renderWith = (conn) => {
    refIdx = 0
    effectIdx = 0
    exports.useHubQuery(["conn", conn], async () => [], { events: ["connection"] })
  }

  try {
    renderWith("con_a")
    assert.equal(exports.coalescerCountForTest(), 1)

    // Start refetch for con_a, enqueue another dirty event on con_a, then switch the hook to con_b.
    activeSub.fn()
    await flush()
    assert.equal(deferreds.length, 1)
    activeSub.fn()
    renderWith("con_b")
    assert.equal(exports.coalescerCountForTest(), 2)

    // Settling con_a's in-flight refetch must invalidate con_a (not con_b) and remove con_a's coalescer.
    deferreds.shift()()
    await flush()
    assert.equal(invalidated.length, 1)
    assert.deepEqual([...invalidated[0].queryKey], ["hub", 23, "conn", "con_a"])
    assert.equal(invalidated[0]?.refetchType, "none")
    assert.equal(exports.coalescerCountForTest(), 1)
  } finally {
    for (const entry of prevEffects.values()) {
      if (typeof entry.cleanup === "function") entry.cleanup()
    }
  }
})
