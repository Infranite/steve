/* Pure, framework-free user timezone helpers shared across Me preferences, Notifications,
 * Stats, Automations, and Calendar. Tested directly under `node --test`. */
import type { UserTimezone } from "./gen/UserTimezone.ts"

/** Curated common IANA time zones offered in the single "我" timezone picker. */
export const COMMON_TIMEZONES = [
  "Asia/Shanghai",
  "Asia/Taipei",
  "Asia/Hong_Kong",
  "Asia/Tokyo",
  "Asia/Seoul",
  "Asia/Singapore",
  "Asia/Bangkok",
  "Asia/Kolkata",
  "Asia/Dubai",
  "Europe/London",
  "Europe/Paris",
  "Europe/Berlin",
  "Europe/Amsterdam",
  "America/New_York",
  "America/Chicago",
  "America/Denver",
  "America/Los_Angeles",
  "America/Toronto",
  "Australia/Sydney",
  "Pacific/Auckland",
  "UTC",
] as const

/** Validates an IANA time zone name (rejects empty strings, "system", and bare numeric offsets). */
export function isValidIanaTimezone(raw: string): boolean {
  const s = raw.trim()
  if (!s || s.toLowerCase() === "system" || /^[+-]/.test(s)) return false
  try {
    new Intl.DateTimeFormat("en", { timeZone: s }).format()
    return true
  } catch {
    return false
  }
}

/** Browser's resolved IANA time zone, or `null` when unavailable/invalid. */
export function browserTimezone(): string | null {
  try {
    const z = Intl.DateTimeFormat().resolvedOptions().timeZone
    return z && isValidIanaTimezone(z) ? z : null
  } catch {
    return null
  }
}

const clockFmt = new Map<string, Intl.DateTimeFormat>()
function wallClockKey(ms: number, tz: string): string | null {
  try {
    let f = clockFmt.get(tz)
    if (!f) {
      f = new Intl.DateTimeFormat("en-US", {
        timeZone: tz,
        year: "numeric",
        month: "2-digit",
        day: "2-digit",
        hour: "2-digit",
        minute: "2-digit",
        hourCycle: "h23",
      })
      clockFmt.set(tz, f)
    }
    return f.format(ms)
  } catch {
    return null
  }
}

/** Whether two IANA time zones currently display the exact same wall-clock date and minute. */
export function sameClockNow(zoneA: string, zoneB: string, now = Date.now()): boolean {
  if (zoneA === zoneB) return true
  const a = wallClockKey(now, zoneA)
  const b = wallClockKey(now, zoneB)
  return a !== null && a === b
}

/** Deduplicated IANA zone choices for the picker, prioritizing Hub / explicit / browser zones. */
export function timezoneSelectOptions(
  tz: Pick<UserTimezone, "explicit" | "hub" | "effective"> | null | undefined,
  browserTz: string | null,
): string[] {
  const seen = new Set<string>()
  const out: string[] = []
  const add = (z?: string | null) => {
    const s = z?.trim()
    if (!s || seen.has(s) || !isValidIanaTimezone(s)) return
    seen.add(s)
    out.push(s)
  }
  add(tz?.explicit)
  add(tz?.hub)
  add(browserTz)
  for (const z of COMMON_TIMEZONES) add(z)
  return out
}

/** Returns the browser IANA zone to suggest as a one-click action when its wall clock differs
 *  from the user's current effective time zone; `null` when they already agree. */
export function shouldSuggestBrowserTimezone(
  tz: Pick<UserTimezone, "effective"> | null | undefined,
  browserTz: string | null,
  now = Date.now(),
): string | null {
  if (!tz?.effective || !browserTz || !isValidIanaTimezone(browserTz)) return null
  return sameClockNow(tz.effective, browserTz, now) ? null : browserTz
}

/** Whether the Calendar page should display its "Showing in <tz>" banner.
 *  Preserves existing rule: shown ONLY when Calendar's resolved clock differs from the browser's. */
export function shouldShowCalendarZoneBadge(
  calendarTz: string,
  browserTz: string | null,
  now = Date.now(),
): boolean {
  if (!browserTz || !calendarTz) return false
  return !sameClockNow(calendarTz, browserTz, now)
}
