import { consumeArrival, hubNavigationAllowed } from "./hub.ts"

/* Single source of truth for the active SPA hash route so silent history.replaceState updates
 * (arrival stripping in hub.ts, permission redirects, list query preservation) and declined
 * hashchange guards never leave `routeHash` out of sync with `location.hash`. */
let routeHash = typeof location !== "undefined" ? location.hash : ""
const routeListeners = new Set<() => void>()
const flushRoute = () => { for (const cb of routeListeners) cb() }
let notifyImpl: (flush: () => void) => void = (flush) => flush()

export function setRouteNotifier(fn: (flush: () => void) => void) {
  notifyImpl = fn
}

export function handleHashChange(e: Pick<Event, "stopImmediatePropagation">) {
  if (!hubNavigationAllowed()) {
    e.stopImmediatePropagation()
    if (typeof location !== "undefined" && typeof history !== "undefined") {
      history.replaceState(null, "", location.pathname + location.search + routeHash)
    }
    return
  }
  consumeArrival()
  routeHash = typeof location !== "undefined" ? location.hash : ""
  notifyImpl(flushRoute)
}

if (typeof window !== "undefined") {
  window.addEventListener("hashchange", handleHashChange, true)
}

export const subscribeRoute = (cb: () => void) => {
  routeListeners.add(cb)
  return () => { routeListeners.delete(cb) }
}

export const getRouteHash = () => routeHash

export const go = (h: string) => { location.hash = h }

/** Rewrites the address bar silently without pushing history, while keeping `routeHash` synchronized. */
export function replaceRoute(h: string, { notify = true }: { notify?: boolean } = {}) {
  if (typeof location === "undefined" || typeof history === "undefined") return
  if (location.hash !== h) history.replaceState(null, "", location.pathname + location.search + h)
  if (routeHash !== location.hash) {
    routeHash = location.hash
    if (notify) flushRoute()
  }
}

export function syncRouteHashForTest() {
  routeHash = typeof location !== "undefined" ? location.hash : ""
}
