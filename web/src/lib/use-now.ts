import { useEffect, useState } from "react"

/** Shared 1-second cadence for live elapsed/drain displays (matches second-resolution `longDur`
 *  formatting without sub-second React re-render churn). */
export const LIVE_CLOCK_TICK_MS = 1_000

type TimerId = ReturnType<typeof globalThis.setInterval>

export type LiveClockEnv = {
  setInterval: (fn: () => void, ms: number) => TimerId
  clearInterval: (id: TimerId) => void
  doc?: Pick<Document, "hidden" | "addEventListener" | "removeEventListener">
}

const subscribers = new Set<() => void>()
let tickTimer: TimerId | undefined
let listeningVisibility = false
let activeEnv: LiveClockEnv | undefined

function defaultEnv(): LiveClockEnv {
  return {
    setInterval: (fn, ms) => globalThis.setInterval(fn, ms),
    clearInterval: (id) => globalThis.clearInterval(id),
    doc: typeof document !== "undefined" ? document : undefined,
  }
}

function broadcast() {
  subscribers.forEach((fn) => fn())
}

function stopTimer(env: LiveClockEnv) {
  if (tickTimer !== undefined) {
    env.clearInterval(tickTimer)
    tickTimer = undefined
  }
}

function startTimer(env: LiveClockEnv) {
  if (tickTimer !== undefined || env.doc?.hidden) return
  tickTimer = env.setInterval(broadcast, LIVE_CLOCK_TICK_MS)
}

function onVisibilityChange() {
  const env = activeEnv ?? defaultEnv()
  if (env.doc?.hidden) {
    stopTimer(env)
    return
  }
  if (subscribers.size > 0) {
    broadcast()
    startTimer(env)
  }
}

/** Subscribes to the shared live clock ticker (exposed for unit testing visibility/lifecycle). */
export function subscribeLiveClock(listener: () => void, env: LiveClockEnv = defaultEnv()): () => void {
  activeEnv = env
  subscribers.add(listener)
  if (!listeningVisibility && env.doc) {
    env.doc.addEventListener("visibilitychange", onVisibilityChange)
    listeningVisibility = true
  }
  startTimer(env)
  return () => {
    subscribers.delete(listener)
    if (subscribers.size === 0) {
      stopTimer(env)
      if (listeningVisibility && env.doc) {
        env.doc.removeEventListener("visibilitychange", onVisibilityChange)
        listeningVisibility = false
      }
      activeEnv = undefined
    }
  }
}

/** Current unix ms, ticking every second while `active` is true (pauses while hidden, snaps
 *  immediately on return, and returns fresh `Date.now()` on every render when `active` is false). */
export function useNow(active: boolean): number {
  const [, bump] = useState(0)
  useEffect(() => {
    if (!active) return
    return subscribeLiveClock(() => bump((n) => n + 1))
  }, [active])
  return Date.now()
}
