import type { ThreadResearchStage, WorkLiveEvent } from "@/gen"
import { researchEvent, researchProgressEvent, type LiveRun } from "@/thread/chat-progress"

export type SpaceDraft = { mid: string; thought: string; text: string; t0: number; t1?: number }

export type SpaceLiveState = {
  thinking: boolean
  thinkingStartedAt?: number
  thinkingAt?: number
  thinkingStage?: ThreadResearchStage
  phase: string
  draft: SpaceDraft | null
  live: LiveRun | null
}

/** Delay before clearing finished thinking/draft state so the final reply has time to render. */
export const SPACE_LIVE_CLEAR_DELAY_MS = 1500

export const EMPTY_SPACE_LIVE: SpaceLiveState = Object.freeze({
  thinking: false,
  thinkingStartedAt: undefined,
  thinkingAt: undefined,
  thinkingStage: undefined,
  phase: "",
  draft: null,
  live: null,
})

/** Prefix identifying channel-scoped conversation spaces in `WorkLiveEvent.space`. */
export const CHANNEL_LIVE_PREFIX = "chan:"

/** True when a `WorkLiveEvent.space` targets a channel conversation (`chan:<space_id>`). */
export function isChannelLiveSpace(space?: string | null): space is string {
  return (
    typeof space === "string" &&
    space.startsWith(CHANNEL_LIVE_PREFIX) &&
    space.length > CHANNEL_LIVE_PREFIX.length
  )
}

export type ChannelWorkLiveEvent = Extract<
  WorkLiveEvent,
  { type: "steve.draft" | "steve.tool" | "steve.progress" | "steve.thinking" }
>

/** Pure reducer applying one channel-scoped `WorkLiveEvent` to a single space's live state. */
export function reduceSpaceLiveState(
  cur: SpaceLiveState,
  e: ChannelWorkLiveEvent,
  now = Date.now(),
): SpaceLiveState {
  if (e.type === "steve.draft") {
    const was = cur.draft?.mid === e.mid ? cur.draft : undefined
    return {
      ...cur,
      draft: {
        mid: e.mid,
        thought: e.thought,
        text: e.text,
        t0: was?.t0 ?? now,
        t1: was?.t1 ?? (e.text ? now : undefined),
      },
      thinkingAt: now,
      thinkingStage: e.text ? "writing" : e.thought ? "thinking" : cur.thinkingStage,
    }
  }
  if (e.type === "steve.tool") {
    const nextLive = researchEvent(cur.live, e)
    return {
      ...cur,
      live: nextLive,
      thinkingStartedAt: nextLive.startedAt ?? cur.thinkingStartedAt,
      thinkingAt: e.at ?? nextLive.at ?? cur.thinkingAt,
    }
  }
  if (e.type === "steve.progress") {
    const nextLive = researchProgressEvent(cur.live, e)
    return {
      ...cur,
      live: nextLive,
      thinkingStartedAt: nextLive.startedAt ?? cur.thinkingStartedAt,
      thinkingAt: e.at ?? nextLive.at ?? cur.thinkingAt,
    }
  }
  const staleLive =
    e.on
    && !cur.thinking
    && cur.live != null
    && e.started_at != null
    && cur.live.startedAt != null
    && e.started_at > cur.live.startedAt
  return {
    ...cur,
    thinking: e.on,
    phase: e.on ? e.phase ?? "" : "",
    thinkingStartedAt: e.on ? (e.started_at ?? cur.thinkingStartedAt ?? now) : undefined,
    thinkingAt: e.on ? (e.at ?? now) : undefined,
    thinkingStage: undefined,
    ...(staleLive ? { live: null } : {}),
  }
}

/** Routes a `WorkLiveEvent` into either `"main"` (leaving channel map untouched) or one isolated `chan:<space_id>` slot. */
export function routeSpaceLiveEvent(
  map: ReadonlyMap<string, SpaceLiveState>,
  e: ChannelWorkLiveEvent,
  now = Date.now(),
): { target: "main" | string; next: Map<string, SpaceLiveState> } {
  const next = new Map(map)
  if (!isChannelLiveSpace(e.space)) {
    return { target: "main", next }
  }
  const prev = next.get(e.space) ?? EMPTY_SPACE_LIVE
  next.set(e.space, reduceSpaceLiveState(prev, e, now))
  return { target: e.space, next }
}
