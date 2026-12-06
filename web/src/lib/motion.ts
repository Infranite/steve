/** Reduced motion preference from Settings → 外观, persisted per device in localStorage
 *  and falling back to OS `(prefers-reduced-motion: reduce)` when unset.
 *  Sets `reduce-motion` on <html> so index.css mirrors prefers-reduced-motion; script animations ask `reducedMotion()`. */

export const REDUCE_MOTION_STORAGE_KEY = "steve-look"

let memoryOverride: boolean | null = null
const listeners = new Set<() => void>()

const root = () => (typeof document !== "undefined" ? document.documentElement : null)

function notifyListeners() {
  for (const fn of listeners) fn()
}

export function systemReducedMotion(): boolean {
  return typeof window !== "undefined" && !!window.matchMedia?.("(prefers-reduced-motion: reduce)").matches
}

export function readStoredReducedMotion(): boolean | null {
  try {
    const raw = localStorage.getItem(REDUCE_MOTION_STORAGE_KEY)
    if (!raw) return null
    const parsed = JSON.parse(raw) as { reduceMotion?: unknown } | null
    return typeof parsed?.reduceMotion === "boolean" ? parsed.reduceMotion : null
  } catch {
    return memoryOverride
  }
}

/** True when html.reduce-motion is set, stored on this device as true, or (when unset) OS asks for less motion. */
export function reducedMotion(): boolean {
  if (root()?.classList.contains("reduce-motion")) return true
  const stored = readStoredReducedMotion()
  if (stored !== null) return stored
  return systemReducedMotion()
}

/** Persists the device's reduced-motion choice in localStorage and updates <html> immediately. */
export function setReducedMotion(calm: boolean): void {
  const el = root()
  if (el) el.classList.toggle("reduce-motion", calm)
  try {
    localStorage.setItem(REDUCE_MOTION_STORAGE_KEY, JSON.stringify({ reduceMotion: calm }))
    memoryOverride = null
  } catch {
    memoryOverride = calm
  }
  notifyListeners()
}

/** Applies only this device's stored reduced-motion choice before first paint (never writes when unset). */
export function applyStoredLook(): void {
  const el = root()
  if (!el) return
  el.classList.toggle("reduce-motion", readStoredReducedMotion() === true)
}

export function subscribeReducedMotion(onStoreChange: () => void): () => void {
  listeners.add(onStoreChange)
  const mq = typeof window !== "undefined" ? window.matchMedia?.("(prefers-reduced-motion: reduce)") : undefined
  const onMediaChange = () => onStoreChange()
  const onStorage = (e: StorageEvent) => {
    if (e.key !== REDUCE_MOTION_STORAGE_KEY && e.key !== null) return
    applyStoredLook()
    onStoreChange()
  }
  if (mq?.addEventListener) mq.addEventListener("change", onMediaChange)
  else if (mq?.addListener) mq.addListener(onMediaChange)
  if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
    window.addEventListener("storage", onStorage)
  }
  return () => {
    listeners.delete(onStoreChange)
    if (mq?.removeEventListener) mq.removeEventListener("change", onMediaChange)
    else if (mq?.removeListener) mq.removeListener(onMediaChange)
    if (typeof window !== "undefined" && typeof window.removeEventListener === "function") {
      window.removeEventListener("storage", onStorage)
    }
  }
}
