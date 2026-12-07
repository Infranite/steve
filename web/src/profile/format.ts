/* Pure formatting and validation helpers for the owner's private profile (#1208).
 * Kept DOM-free so Node unit tests import it directly alongside Vite/React UI code. */
import type { DayWindow } from "../gen/DayWindow.ts"
import type { LangShare } from "../gen/LangShare.ts"
import type { ProfileSynthesizedLine } from "../gen/ProfileSynthesizedLine.ts"
import type { ProfileWorkLocation } from "../gen/ProfileWorkLocation.ts"

/** Matches `PROFILE_FIELD_MAX_BYTES` / text bounds enforced by `/api/me/profile/fields`. */
export const PROFILE_FIELD_MAX_CHARS = 128
/** Matches `PROFILE_COUNTRY_CODE_MAX_BYTES` enforced by `/api/me/profile/fields`. */
export const PROFILE_COUNTRY_CODE_MAX_CHARS = 8
/** Matches `PROFILE_DEPT_CHAIN_MAX_DEPTH` in `steve-types::profile`. */
export const PROFILE_DEPT_CHAIN_MAX_DEPTH = 8
/** Matches `PROFILE_OWNER_LINES_MAX` in `steve-types::profile`. */
export const PROFILE_OWNER_LINES_MAX = 20
/** Matches `PROFILE_OWNER_LINE_MAX_CHARS` in `steve-types::profile`. */
export const PROFILE_OWNER_LINE_MAX_CHARS = 200
/** Matches `PROFILE_SYNTHESIZED_LINE_MAX_CHARS` in `steve-types::profile`. */
export const PROFILE_SYNTHESIZED_LINE_MAX_CHARS = 1000
/** Matches `PROFILE_LANGUAGE_MAX_ENTRIES` in `steve-types::profile`. */
export const PROFILE_LANGUAGE_MAX_ENTRIES = 5
/** Bounds long evidence excerpts inside popovers so cards stay scannable on 390px screens. */
export const PROFILE_EVIDENCE_EXCERPT_MAX_CHARS = 160
/** Matches `RECENT_FOCUS_WINDOW_DAYS` in `steve-types::profile`. */
export const PROFILE_RECENT_FOCUS_WINDOW_DAYS = 14
/** Matches `ONLINE_HOURS_WINDOW_DAYS` fallback when not present on payload. */
export const PROFILE_ONLINE_HOURS_WINDOW_DAYS_FALLBACK = 28
/** Matches `ONLINE_HOURS_MIN_ACTIVE_DAYS` fallback when not present on payload. */
export const PROFILE_ONLINE_HOURS_MIN_DAYS_FALLBACK = 10
/** Standard office-day start placeholder (09:30 -> 570 min) shown when creating a first manual override. */
export const PROFILE_DEFAULT_WEEKDAY_START_MIN = 9 * 60 + 30
/** Standard office-day end placeholder (19:30 -> 1170 min) matching the issue prompt example. */
export const PROFILE_DEFAULT_WEEKDAY_END_MIN = 19 * 60 + 30

const MINUTES_PER_DAY = 1440

export function formatMinuteOfDay(minute: number): string {
  if (!Number.isInteger(minute) || minute < 0 || minute >= MINUTES_PER_DAY) return "--:--"
  const hh = String(Math.floor(minute / 60)).padStart(2, "0")
  const mm = String(minute % 60).padStart(2, "0")
  return `${hh}:${mm}`
}

export function parseMinuteOfDay(hhmm: string): number | null {
  const m = /^\s*([01]\d|2[0-3]):([0-5]\d)\s*$/.exec(hhmm)
  if (!m) return null
  return Number(m[1]) * 60 + Number(m[2])
}

export function isValidDayWindow(start: number | null, end: number | null): boolean {
  return (
    start !== null &&
    end !== null &&
    Number.isInteger(start) &&
    Number.isInteger(end) &&
    start >= 0 &&
    start < MINUTES_PER_DAY &&
    end >= 0 &&
    end < MINUTES_PER_DAY &&
    start <= end
  )
}

export function formatDayWindow(win: DayWindow | null | undefined): string | null {
  if (!win || !isValidDayWindow(win.start_minute, win.end_minute)) return null
  return `${formatMinuteOfDay(win.start_minute)}–${formatMinuteOfDay(win.end_minute)}`
}

export function formatWorkLocation(loc: ProfileWorkLocation | null | undefined): string {
  if (!loc) return ""
  return [loc.city, loc.region, loc.country_code, loc.site]
    .map((part) => part?.trim() ?? "")
    .filter(Boolean)
    .join(", ")
}

export function formatDeptChain(chain: readonly string[]): string {
  return chain
    .map((seg) => seg.trim())
    .filter(Boolean)
    .join(" › ")
}

export function parseDeptChainInput(raw: string): string[] {
  return raw
    .split(/[/›>,\uff0c]+/)
    .map((seg) => seg.trim())
    .filter(Boolean)
    .slice(0, PROFILE_DEPT_CHAIN_MAX_DEPTH)
}

/**
 * Parses comma-separated language entries such as `"zh 70%, en 30%"` or `"zh, en"`.
 * Returns `null` when empty, invalid, or exceeding `PROFILE_LANGUAGE_MAX_ENTRIES`.
 */
export function parseLanguageSharesInput(raw: string): LangShare[] | null {
  const tokens = raw
    .split(/[,;\uff0c\n]+/)
    .map((part) => part.trim())
    .filter(Boolean)
  if (tokens.length === 0 || tokens.length > PROFILE_LANGUAGE_MAX_ENTRIES) return null

  const seen = new Set<string>()
  const parsed: Array<{ code: string; pct: number | null }> = []
  let hasExplicitPct = false
  let hasMissingPct = false

  for (const token of tokens) {
    const match = /^([A-Za-z][A-Za-z0-9_-]{0,15})(?:\s+(\d{1,3})\s*%?)?$/.exec(token)
    if (!match) return null
    const code = match[1].toLowerCase()
    if (seen.has(code)) return null
    seen.add(code)
    const pct = match[2] === undefined ? null : Number(match[2])
    if (pct !== null) {
      if (!Number.isInteger(pct) || pct < 0 || pct > 100) return null
      hasExplicitPct = true
    } else {
      hasMissingPct = true
    }
    parsed.push({ code, pct })
  }

  if (hasExplicitPct && hasMissingPct) return null

  if (!hasExplicitPct) {
    const base = Math.floor(100 / parsed.length)
    let rem = 100 - base * parsed.length
    return parsed.map(({ code }) => {
      const share_pct = base + (rem > 0 ? 1 : 0)
      if (rem > 0) rem -= 1
      return { code, share_pct, message_count: 0 }
    })
  }

  return parsed.map(({ code, pct }) => ({
    code,
    share_pct: pct ?? 0,
    message_count: 0,
  }))
}

export function formatLanguageSharesInput(shares: readonly LangShare[]): string {
  return shares.map((s) => `${s.code} ${s.share_pct}%`).join(", ")
}

const OWNER_EDITED_ORIGINS = new Set(["owner_edited", "owner_rework", "owner_draft_diff"])
const OWNER_WRITTEN_ORIGINS = new Set(["owner_explicit", "owner_file"])

export type LineVisualClass = "owner_edited" | "owner_written" | "synthesized"

export function classifyLineVisual(
  line: Pick<ProfileSynthesizedLine, "origin_class" | "status" | "pinned" | "pending_proposals">,
): {
  visualClass: LineVisualClass
  isOwnerControlled: boolean
  provisional: boolean
  pinned: boolean
  hasPendingProposals: boolean
} {
  const visualClass: LineVisualClass = OWNER_EDITED_ORIGINS.has(line.origin_class)
    ? "owner_edited"
    : OWNER_WRITTEN_ORIGINS.has(line.origin_class)
      ? "owner_written"
      : "synthesized"
  return {
    visualClass,
    isOwnerControlled: visualClass !== "synthesized",
    provisional: line.status === "provisional",
    pinned: line.pinned,
    hasPendingProposals: line.pending_proposals.length > 0,
  }
}

export function truncateExcerpt(text: string, max = PROFILE_EVIDENCE_EXCERPT_MAX_CHARS): string {
  const clean = text.replace(/\s+/g, " ").trim()
  if (clean.length <= max) return clean
  return clean.slice(0, Math.max(0, max - 1)).trimEnd() + "…"
}
