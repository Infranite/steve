/* Single TanStack Query hook for Hub data reads across all views and modules.
 * Scopes cache entries by workspace/Hub (`scopeKey()`), refetches on Hub SSE
 * events (debounced), and routes expired sessions (`Unauthenticated`) to sign-in. */
import { useCallback, useEffect, useRef } from "react"
import { hashKey, useQuery, type QueryKey } from "@tanstack/react-query"
import { HubError, Unauthenticated, type HubEvent } from "@/api"
import { qc, scopeKey } from "@/data/sync"
import { emit, st, useHubEvents, type ModuleEvent } from "@/store"

export type HubQueryOptions = {
  /** Hub SSE event types that trigger a refetch. */
  events?: readonly string[]
  /** Optional predicate narrowing which SSE events trigger a refetch (e.g. scoped to one item id). */
  filter?: (e: HubEvent | ModuleEvent) => boolean
  /** Debounce window (ms) for SSE-triggered refetches; defaults to 150ms. */
  debounceMs?: number
  /** Disable SSE refetching without changing the events array (e.g. historical stats ranges). */
  live?: boolean
  /** Periodic polling interval in ms (e.g. node probe refresh). */
  pollMs?: number
  /** How long (ms) fetched data remains fresh before remount/tab switch triggers a refetch (defaults to 0). */
  staleTimeMs?: number
  /** When false, the query does not execute. Defaults to true. */
  enabled?: boolean
  /** Pass TanStack Query's AbortSignal to `fn` so unmount/refetch cancels in-flight HTTP calls.
   * Defaults to `false` so non-abortable fetchers preserve in-flight requests across React StrictMode double-mounts. */
  abortable?: boolean
  /** Re-run once (throttled by `visibleRefetchCooldownMs`) when the user returns to a hidden/blurred tab. */
  refetchOnVisible?: boolean
  /** Minimum cooldown (ms) between automatic visibility/focus refreshes; defaults to 30s. */
  visibleRefetchCooldownMs?: number
}

export type HubQuery<T> = {
  data: T | undefined
  error: (Error & { status?: number }) | null
  /** HTTP status code when `error` is a `HubError`, otherwise 0. */
  status: number
  /** True while the first load for the current key is pending (or redirecting to sign-in). */
  loading: boolean
  /** Epoch ms when `data` was last updated (0 before first success). */
  updatedAt: number
  /** Re-run the query now. */
  reload: () => Promise<void>
  /** Replace or update cached data for the current query key without refetching. */
  set: (v: T | ((prev: T | undefined) => T)) => void
}

const EMPTY_EVENTS: readonly string[] = []
const QUERY_GC_MS = 5 * 60_000
export const VISIBLE_REFETCH_COOLDOWN_MS = 30_000

/** Builds the workspace-scoped TanStack Query key for a Hub query. */
export const hubQueryKey = (key: readonly unknown[], scope = scopeKey()): QueryKey => ["hub", scope, ...key]

type QueryCoalescer = {
  inFlight: boolean
  dirtySeq: number
  fetchStartedSeq: number
  activeRefetchers: Set<() => Promise<unknown>>
}

let globalEventSeq = 0
const eventSeqs = new WeakMap<object, number>()
const queryCoalescers = new Map<string, QueryCoalescer>()

export const coalescerCountForTest = (): number => queryCoalescers.size

function seqOfEvent(e: HubEvent | ModuleEvent): number {
  let seq = eventSeqs.get(e)
  if (seq === undefined) {
    seq = ++globalEventSeq
    eventSeqs.set(e, seq)
  }
  return seq
}

function coalescerFor(keyHash: string): QueryCoalescer {
  let state = queryCoalescers.get(keyHash)
  if (!state) {
    state = { inFlight: false, dirtySeq: 0, fetchStartedSeq: 0, activeRefetchers: new Set() }
    queryCoalescers.set(keyHash, state)
  }
  return state
}

function deleteCoalescerIfIdle(keyHash: string, state: QueryCoalescer): void {
  if (!state.inFlight && state.activeRefetchers.size === 0) {
    queryCoalescers.delete(keyHash)
  }
}

export function useHubQuery<T>(
  key: readonly unknown[],
  fn: (signal: AbortSignal) => Promise<T>,
  options: HubQueryOptions = {},
): HubQuery<T> {
  const {
    events = EMPTY_EVENTS,
    filter,
    debounceMs = 150,
    live = true,
    pollMs,
    staleTimeMs = 0,
    enabled = true,
    abortable = false,
    refetchOnVisible = false,
    visibleRefetchCooldownMs = VISIBLE_REFETCH_COOLDOWN_MS,
  } = options
  const fullKey = hubQueryKey(key)
  const keyHash = hashKey(fullKey)
  const fnRef = useRef(fn)
  fnRef.current = fn
  const keyRef = useRef(fullKey)
  keyRef.current = fullKey
  const keyHashRef = useRef(keyHash)
  keyHashRef.current = keyHash
  const lastFetchedAtRef = useRef(0)

  const q = useQuery<T, Error>({
    queryKey: fullKey,
    queryFn: async (ctx) => {
      lastFetchedAtRef.current = Date.now()
      const state = queryCoalescers.get(keyHash)
      if (state) {
        state.fetchStartedSeq = Math.max(state.fetchStartedSeq, globalEventSeq, state.dirtySeq)
      }
      try {
        return await (abortable ? fnRef.current(ctx.signal) : (fnRef.current as () => Promise<T>)())
      } catch (e) {
        if (e instanceof Unauthenticated) {
          st.login = e.login ?? "/auth/login"
          emit()
        }
        throw e
      }
    },
    enabled,
    staleTime: staleTimeMs,
    gcTime: QUERY_GC_MS,
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: pollMs && pollMs > 0 ? pollMs : false,
  }, qc)

  if (q.dataUpdatedAt > lastFetchedAtRef.current) {
    lastFetchedAtRef.current = q.dataUpdatedAt
  }

  const refetchRef = useRef(q.refetch)
  refetchRef.current = q.refetch

  const runEventRefetch = useCallback(() => Promise.resolve(refetchRef.current({ cancelRefetch: false })), [])

  const reload = useCallback(async () => {
    await refetchRef.current()
  }, [])

  const set = useCallback((v: T | ((prev: T | undefined) => T)) => {
    qc.setQueryData<T>(keyRef.current, v as T | ((old: T | undefined) => T))
  }, [])

  const subscribed = live && enabled && events.length > 0
  const visibleEnabled = enabled && refetchOnVisible
  const tracksCoalescer = subscribed || visibleEnabled
  useEffect(() => {
    if (!tracksCoalescer) return
    const state = coalescerFor(keyHash)
    state.activeRefetchers.add(runEventRefetch)
    return () => {
      state.activeRefetchers.delete(runEventRefetch)
      deleteCoalescerIfIdle(keyHash, state)
    }
  }, [keyHash, runEventRefetch, tracksCoalescer])

  const scheduleCoalescedRefetch = useCallback((eventSeq: number) => {
    const activeKey = keyRef.current
    const activeHash = keyHashRef.current
    const state = coalescerFor(activeHash)
    state.dirtySeq = Math.max(state.dirtySeq, eventSeq)
    if (state.inFlight || state.dirtySeq <= state.fetchStartedSeq) return

    const alreadyFetching = qc.getQueryState?.(activeKey)?.fetchStatus === "fetching"
    state.inFlight = true
    if (!alreadyFetching) {
      state.fetchStartedSeq = Math.max(state.fetchStartedSeq, state.dirtySeq)
    }

    const drain = () => {
      if (state.dirtySeq > state.fetchStartedSeq) {
        const nextRunner = state.activeRefetchers.values().next().value
        if (!nextRunner) {
          state.inFlight = false
          deleteCoalescerIfIdle(activeHash, state)
          void qc.invalidateQueries?.({ queryKey: activeKey, refetchType: "none" })
          return
        }
        state.fetchStartedSeq = state.dirtySeq
        Promise.resolve(nextRunner()).catch(() => {}).finally(drain)
        return
      }
      state.inFlight = false
      deleteCoalescerIfIdle(activeHash, state)
    }

    const runner = state.activeRefetchers.values().next().value ?? runEventRefetch
    Promise.resolve(runner()).catch(() => {}).finally(drain)
  }, [runEventRefetch])

  useEffect(() => {
    if (!visibleEnabled || typeof document === "undefined" || typeof window === "undefined") return
    let wasHidden = document.visibilityState !== "visible"
    let wasBlurred = false
    const maybeRefetch = () => {
      if (Date.now() - lastFetchedAtRef.current < visibleRefetchCooldownMs) return
      lastFetchedAtRef.current = Date.now()
      scheduleCoalescedRefetch(++globalEventSeq)
    }
    const onVisibility = () => {
      if (document.visibilityState === "visible") {
        if (wasHidden) {
          wasHidden = false
          wasBlurred = false
          maybeRefetch()
        }
      } else {
        wasHidden = true
      }
    }
    const onBlur = () => { wasBlurred = true }
    const onFocus = () => {
      if (wasBlurred && document.visibilityState === "visible") {
        wasBlurred = false
        wasHidden = false
        maybeRefetch()
      }
    }
    document.addEventListener("visibilitychange", onVisibility)
    window.addEventListener("blur", onBlur)
    window.addEventListener("focus", onFocus)
    return () => {
      document.removeEventListener("visibilitychange", onVisibility)
      window.removeEventListener("blur", onBlur)
      window.removeEventListener("focus", onFocus)
    }
  }, [scheduleCoalescedRefetch, visibleEnabled, visibleRefetchCooldownMs])

  const pendingSeqRef = useRef(0)
  const wrappedFilter = (e: HubEvent | ModuleEvent): boolean => {
    if (filter && !filter(e)) return false
    const seq = seqOfEvent(e)
    if (seq > pendingSeqRef.current) pendingSeqRef.current = seq
    return true
  }

  // `debounceMs` (150ms, maxWait 1000ms) only coalesces bursty back-to-back SSE frames into fewer wakeups;
  // overlap safety and zero dropped events are guaranteed deterministically via `{ cancelRefetch: false }` + `dirtySeq`.
  useHubEvents(subscribed ? events : EMPTY_EVENTS, () => {
    if (!subscribed) return
    const eventSeq = pendingSeqRef.current > 0 ? pendingSeqRef.current : ++globalEventSeq
    pendingSeqRef.current = 0
    scheduleCoalescedRefetch(eventSeq)
  }, debounceMs, { filter: wrappedFilter })

  const unauth = q.error instanceof Unauthenticated
  const error = unauth ? null : (q.error as (Error & { status?: number }) | null)
  const status = error instanceof HubError ? error.status : error?.status ?? 0

  return {
    data: q.data,
    error,
    status,
    loading: enabled && (q.isPending || unauth),
    updatedAt: q.dataUpdatedAt,
    reload,
    set,
  }
}
