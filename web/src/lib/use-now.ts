import { useEffect, useState } from "react"

const TICK_MS = 1000
const subscribers = new Set<(now: number) => void>()
let tickAt = 0
let tickTimer: ReturnType<typeof setInterval> | undefined

/** Current unix ms, ticking every second while `active` is true. */
export function useNow(active: boolean): number {
  const [now, setNow] = useState(Date.now)
  useEffect(() => {
    if (!active) return
    if (!tickTimer) {
      tickAt = Date.now()
      tickTimer = setInterval(() => {
        tickAt = Date.now()
        subscribers.forEach((fn) => fn(tickAt))
      }, TICK_MS)
    }
    setNow(tickAt)
    subscribers.add(setNow)
    return () => {
      subscribers.delete(setNow)
      if (!subscribers.size && tickTimer) {
        clearInterval(tickTimer)
        tickTimer = undefined
      }
    }
  }, [active])
  return now
}
