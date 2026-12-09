/* Personal reply reading and away tracking use server state, never a client-only timestamp. */
import { modReq, qs } from "@/api"
import type {
  AttentionNotedBucket,
  AttentionSeenResponse,
  AttentionSinceResponse,
  AttentionSourceSettingView,
} from "@/gen"
import { currentHub } from "@/hub"

export type AttentionKind = "replies" | "pending" | "feed" | "channels"
export type AttentionEntry = {
  id: string; event_id: string; created: number; order?: number
  target: { route: string; entity_id: string }; source_id?: string; group_key?: string; notify: boolean
}
export type AttentionCategory = {
  kind: AttentionKind; count: number; unit: "messages" | "cards" | "entries" | "conversations"
  available: boolean; revision: string; unchanged: boolean; entries: AttentionEntry[]
  next_cursor?: string | null; snapshot?: string | null
}
export type AttentionPage = {
  v: number; epoch: string; user_id: string; workspace_id: string; history_policy: string
  categories: AttentionCategory[]
}
export const attentionApi = {
  forWorkspace(workspace: string) {
    const scope = { workspace, hub: currentHub() }
    const req = <T>(
      method: string,
      path: string,
      body: unknown,
      signal?: AbortSignal,
      opts?: { keepalive?: boolean },
    ) => {
      // keepalive requests outlive document teardown; attaching AbortSignal.timeout
      // aborts the in-flight request when the page unloads.
      const effSignal = opts?.keepalive
        ? signal
        : signal
          ? AbortSignal.any([signal, AbortSignal.timeout(30_000)])
          : AbortSignal.timeout(30_000)
      return modReq<T>(method, path, body, effSignal, scope, opts)
    }
    return {
      replies: (cursor: string | undefined, signal: AbortSignal) => req<AttentionPage>("GET", "/me/attention" + qs({ kind: "replies", limit: 100, cursor }), undefined, signal),
      reply: (id: string, signal: AbortSignal) => req<{ id: string; created: number }>("GET", `/me/attention/replies/${encodeURIComponent(id)}`, undefined, signal),
      read: (snapshot: string, through_id: string, signal: AbortSignal) => req<unknown>("POST", "/me/attention/read", { snapshot, through_id }, signal),
      seen: (signal?: AbortSignal, opts?: { keepalive?: boolean }) => req<AttentionSeenResponse>("PUT", "/me/attention/seen", {}, signal, opts),
      since: (signal?: AbortSignal) => req<AttentionSinceResponse>("GET", "/me/attention/since", undefined, signal),
      sources: (signal?: AbortSignal) => req<AttentionSourceSettingView[]>("GET", "/me/attention/sources", undefined, signal),
      updateSourceType: (
        sourceId: string,
        candidateType: string,
        patch: { enabled?: boolean; complete_upstream?: boolean },
        signal?: AbortSignal,
      ) => req<AttentionSourceSettingView>(
        "PUT",
        `/me/attention/sources/${encodeURIComponent(sourceId)}/types/${encodeURIComponent(candidateType)}`,
        patch,
        signal,
      ),
      noted: (signal?: AbortSignal) => req<AttentionNotedBucket[]>("GET", "/me/attention/noted", undefined, signal),
      dismissNoted: (sourceKey: string, signal?: AbortSignal) => req<{ ok: true; dismissed: number }>("POST", "/me/attention/noted/dismiss", { source_key: sourceKey }, signal),
    }
  },
}
export type AttentionClient = ReturnType<typeof attentionApi.forWorkspace>
