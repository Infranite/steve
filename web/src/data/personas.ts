/* Shared cached reader & subscription coordinator for GET /personas under key ["channels", "personas"].
 * `hubSubs` invalidates only on config-plane `space` (`kind === "config"`), `persona`, `space_cleanup`, `channel`,
 * `connection`, and `resync`, while `fetchSharedPersonas` retries (up to `MAX_STALE_JOIN_RETRIES`) when a caller
 * joins an in-flight fetch started before a recorded invalidation (`fetchStartedSeq < want`, where `want` is
 * `invalidatedSeq` at attempt start) so post-invalidation joiners never settle on pre-invalidation responses. */
import { modReq } from "@/api"
import type { Persona } from "@/api/channels"
import { matchesConfigSpaceEvent } from "@/channels/space-events"
import { qc, scopeKey } from "@/data/sync"
import { hubQueryKey, useHubQuery } from "@/data/use-hub-query"
import { hubSubs } from "@/store"

export const PERSONAS_QUERY_KEY = ["channels", "personas"] as const
export const PERSONAS_EVENTS = ["persona", "space", "space_cleanup", "channel"] as const
const PERSONAS_INVALIDATION_EVENTS = new Set(["persona", "space", "space_cleanup", "channel", "connection", "resync"])
// Bounds re-fetch retries if config invalidations arrive back-to-back while joining an in-flight fetch.
const MAX_STALE_JOIN_RETRIES = 3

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
    if (PERSONAS_INVALIDATION_EVENTS.has(e.type) && matchesConfigSpaceEvent(e)) invalidatePersonas()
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
  const startScope = scopeKey()
  let data!: Persona[]
  for (let attempt = 0; attempt <= MAX_STALE_JOIN_RETRIES; attempt++) {
    const want = invalidatedSeq
    data = await qc.fetchQuery({
      queryKey: fullKey,
      staleTime: 0,
      queryFn: () => {
        syncScope()
        const seq = invalidatedSeq
        fetchStartedSeq = Math.max(fetchStartedSeq, seq)
        return load()
      },
    })
    if (scopeKey() !== startScope || fetchStartedSeq >= want) {
      return data
    }
  }
  return data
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
    { events: PERSONAS_EVENTS, filter: matchesConfigSpaceEvent, staleTimeMs: Infinity },
  )
}

export function resetSharedPersonasForTest(): void {
  syncedScope = -1
  invalidatedSeq = 0
  fetchStartedSeq = -1
}
