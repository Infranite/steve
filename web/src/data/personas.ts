/* Shared cached reader & subscription coordinator for GET /personas under key ["channels", "personas"].
 * Tracks explicit event/mutation sequence numbers so invalidations arriving while a fetch is still in-flight
 * are never swallowed by TanStack Query settling the stale response. */
import { modReq } from "@/api"
import type { Persona } from "@/api/channels"
import { qc, scopeKey } from "@/data/sync"
import { hubQueryKey, useHubQuery } from "@/data/use-hub-query"
import { hubSubs } from "@/store"

export const PERSONAS_QUERY_KEY = ["channels", "personas"] as const
export const PERSONAS_EVENTS = ["persona", "space", "space_cleanup", "channel"] as const
const PERSONAS_INVALIDATION_EVENTS = new Set(["persona", "space", "space_cleanup", "channel", "connection", "resync"])

let syncedScope = -1
let invalidatedSeq = 0
let fetchStartedSeq = -1
let subscribed = false

function syncScope(): void {
  const scope = scopeKey()
  if (scope !== syncedScope) {
    syncedScope = scope
    invalidatedSeq = 0
    fetchStartedSeq = -1
  }
}

function ensurePersonasSub(): void {
  if (subscribed) return
  subscribed = true
  hubSubs.add((e) => {
    if (PERSONAS_INVALIDATION_EVENTS.has(e.type)) invalidatePersonas()
  })
}

export function invalidatePersonas(): void {
  syncScope()
  invalidatedSeq += 1
  void qc.invalidateQueries({ queryKey: hubQueryKey(PERSONAS_QUERY_KEY), refetchType: "none" })
}

export async function fetchSharedPersonas(
  load: () => Promise<Persona[]> = () => modReq<Persona[]>("GET", "/personas"),
): Promise<Persona[]> {
  ensurePersonasSub()
  syncScope()
  const fullKey = hubQueryKey(PERSONAS_QUERY_KEY)
  const state = qc.getQueryState<Persona[]>(fullKey)
  const cached = qc.getQueryData<Persona[]>(fullKey)
  if (state?.fetchStatus !== "fetching" && state?.status !== "error" && cached !== undefined && fetchStartedSeq >= invalidatedSeq) {
    return cached
  }
  return qc.fetchQuery({
    queryKey: fullKey,
    staleTime: 0,
    queryFn: () => {
      syncScope()
      const seq = invalidatedSeq
      fetchStartedSeq = Math.max(fetchStartedSeq, seq)
      return load()
    },
  })
}

export function usePersonas(
  load: () => Promise<Persona[]> = () => modReq<Persona[]>("GET", "/personas"),
) {
  ensurePersonasSub()
  syncScope()
  return useHubQuery(
    PERSONAS_QUERY_KEY,
    () => {
      syncScope()
      const seq = invalidatedSeq
      fetchStartedSeq = Math.max(fetchStartedSeq, seq)
      return load()
    },
    { events: PERSONAS_EVENTS, staleTimeMs: Infinity },
  )
}

export function resetSharedPersonasForTest(): void {
  syncedScope = -1
  invalidatedSeq = 0
  fetchStartedSeq = -1
}
