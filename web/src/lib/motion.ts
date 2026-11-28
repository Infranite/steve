/** Reduced motion preference from Settings → 外观 that applies app-wide (开 / 关).
 *  It lives in the Hub's settings; this device keeps the last one it saw so the first paint already uses it.
 *  It sets `reduce-motion` on <html> so index.css mirrors prefers-reduced-motion; code that animates from script asks `reducedMotion()`. */
import { WORKSPACE_SETTING_VALUES } from "@/gen"

const KEY = "steve-look"
const [MOTION_ON, MOTION_OFF] = WORKSPACE_SETTING_VALUES.reduceMotion
const root = () => (typeof document !== "undefined" ? document.documentElement : null)

/** true when the system asks for less motion or the reduced-motion setting is on */
export function reducedMotion(): boolean {
  if (root()?.classList.contains("reduce-motion")) return true
  return typeof window !== "undefined" && !!window.matchMedia?.("(prefers-reduced-motion: reduce)").matches
}

export type Look = { reduceMotion?: string }
/** put the class on <html> for this setting, and remember it on this device */
export function applyLook(s: Look) {
  const el = root(); if (!el) return
  const calm = s.reduceMotion === MOTION_ON
  el.classList.toggle("reduce-motion", calm)
  try { localStorage.setItem(KEY, JSON.stringify({ reduceMotion: calm ? MOTION_ON : MOTION_OFF })) } catch { /* private mode */ }
}
/** the choice this device saw last, before the Hub has answered */
export function applyStoredLook() {
  try { const v = localStorage.getItem(KEY); if (v) applyLook(JSON.parse(v) as Look) } catch { /* nothing stored */ }
}
