import { useSyncExternalStore } from "react"
import { qc, scopeKey } from "./sync"
import { EMPTY_SPACE_LIVE, type SpaceLiveState } from "@/channels/live-state"
import type { ThreadResearchStage } from "@/gen"
import type { Draft, Msg } from "@/store"
import type { LiveRun } from "@/thread/chat-progress"

export type ChatLive = {
  thinking: boolean
  thinkingStartedAt?: number
  thinkingAt?: number
  thinkingStage?: ThreadResearchStage
  phase: string
  draft: Draft | null
  live: LiveRun | null
  drafted: string
  draftedStart?: number
  sending: Msg[]
}

const idle: ChatLive = { thinking: false, thinkingStartedAt: undefined, thinkingAt: undefined, thinkingStage: undefined, phase: "", draft: null, live: null, drafted: "", sending: [] }
const key = () => ["live", scopeKey()] as const
const listeners = new Set<() => void>()
export const observeChatLive = (fn: () => void) => { listeners.add(fn); return () => { listeners.delete(fn) } }
export const chatLive = () => qc.getQueryData<ChatLive>(key()) ?? idle
let presented = idle, presentedScope = -1
export const REPLY_BATCH_MS = 100
type DeferredTiming = "frame" | "reply"
let pending: { scope: number; timing: DeferredTiming; timer?: ReturnType<typeof setTimeout> } | undefined

export const presentedChatLive = () => presentedScope === scopeKey() ? presented : idle

function cancelPending() {
  if (pending?.timer !== undefined) clearTimeout(pending.timer)
  pending = undefined
}

function present(scope: number) {
  cancelPending()
  const next = chatLive()
  if (presentedScope === scope && next === presented) return
  presented = next; presentedScope = scope
  listeners.forEach((fn) => fn())
}

/** Ingest deltas in order for Hub/stop/handoff logic. Only ordinary body
 * chunks wait for the batch; tool/phase changes and persistence can overtake it. */
export function updateChat(change: Partial<ChatLive>, timing: "now" | DeferredTiming = "now") {
  const scope = scopeKey()
  qc.setQueryData(key(), { ...chatLive(), ...change })
  if (timing === "now") { present(scope); return }
  if (pending?.scope === scope && (timing === "reply" || pending.timing === "frame")) return
  cancelPending()
  const batch: NonNullable<typeof pending> = pending = { scope, timing }
  const flush = () => {
    if (pending === batch && scope === scopeKey()) present(scope)
  }
  if (timing === "frame") requestAnimationFrame(flush)
  else batch.timer = setTimeout(flush, REPLY_BATCH_MS)
}
export function useChatLive<T>(select: (state: ChatLive) => T) {
  return useSyncExternalStore(observeChatLive, () => select(presentedChatLive()))
}

/* ───────── isolated per-channel live state (`chan:<space_id>`) ───────── */

const spaceLiveMap = new Map<string, SpaceLiveState>()
let spaceLiveScope = -1
const spaceListeners = new Map<string, Set<() => void>>()

function ensureSpaceScope() {
  const scope = scopeKey()
  if (spaceLiveScope !== scope) {
    spaceLiveScope = scope
    spaceLiveMap.clear()
  }
}

export function spaceLive(space: string): SpaceLiveState {
  ensureSpaceScope()
  return spaceLiveMap.get(space) ?? EMPTY_SPACE_LIVE
}

export function setSpaceLive(space: string, next: SpaceLiveState) {
  ensureSpaceScope()
  const prev = spaceLiveMap.get(space) ?? EMPTY_SPACE_LIVE
  if (prev === next) return
  if (next === EMPTY_SPACE_LIVE) spaceLiveMap.delete(space)
  else spaceLiveMap.set(space, next)
  spaceListeners.get(space)?.forEach((fn) => fn())
}

export function clearAllSpaceLive() {
  spaceLiveScope = scopeKey()
  if (spaceLiveMap.size === 0) return
  const affected = [...spaceLiveMap.keys()]
  spaceLiveMap.clear()
  for (const space of affected) spaceListeners.get(space)?.forEach((fn) => fn())
}

function observeSpaceLive(space: string, fn: () => void) {
  let set = spaceListeners.get(space)
  if (!set) { set = new Set(); spaceListeners.set(space, set) }
  set.add(fn)
  return () => {
    set.delete(fn)
    if (set.size === 0) spaceListeners.delete(space)
  }
}

export function useSpaceLive<T>(space: string, select: (state: SpaceLiveState) => T): T {
  return useSyncExternalStore(
    (cb) => observeSpaceLive(space, cb),
    () => select(spaceLive(space)),
  )
}
