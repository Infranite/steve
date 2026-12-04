/* Calendars as data sources (the Hub's steve-calendar, `/api/calendar/*`): the caller's calendar sources with
 * their calendars — whose each is, how much Steve keeps, on or off, how fresh — sync now, an .ics file for an ICS
 * source; and what is cached of them: the agenda over a range, one event with everyone in it, free time. */
import { modReq, qs } from "@/api"
import type { Agenda, CalendarScope, EventDetail, FreeTime } from "@/calendar/model"

export type { CalendarScope }
export type CalSyncState = "new" | "ok" | "error"
export type CalOwnershipPatch =
  | { kind: "mine" }
  | { kind: "subscribed" }
  | { kind: "person"; party_id: string }
export type CalCalendar = {
  id: string; connection_id: string; name: string; color: string | null; color_set: boolean
  kind: string; role: "free_busy" | "reader" | "writer" | "owner" | string; share: string
  /** the person whose calendar it is; `mine`: managed by viewer; `scope`: full classification */
  party_id: string | null; party_name: string | null; party_set: boolean; mine: boolean; scope: CalendarScope
  /** what Steve keeps: everything, or only busy times */
  detail: "full" | "busy"
  enabled: boolean; tz: string | null
  synced_at: number | null; sync_state: CalSyncState; sync_error: string | null; gone: boolean
}
export type CalSourceErrorKind = "missing_permission" | "auth" | "unsupported" | "invalid" | "transient"
export type CalSourceError = {
  kind: CalSourceErrorKind; message: string; scope?: string; at_ms: number
}
export type CalSource = {
  connection_id: string; adapter: string; status: string; features: string[]; calendars: CalCalendar[]
  /** true when the connection is paused and its cached calendars are read-only */
  read_only?: boolean
  /** latest calendar sync timestamp (Unix ms) across this source's non-gone calendars, or null before first sync */
  last_synced_at?: number | null
  /** an ICS source: reads a subscription address, or the uploaded file (its name) */
  ics: { subscribed: boolean; file: string | null } | null
  last_error?: CalSourceError | null
  report?: { changed: number; deleted: number; errors: [string, string][]; skipped: boolean }
}
export type CalEdit = {
  enabled?: boolean
  ownership?: CalOwnershipPatch
  detail?: "full" | "busy"
  color?: string | null
}

const enc = encodeURIComponent
export const calendarApi = {
  sources: () => modReq<CalSource[]>("GET", "/calendar/sources"),
  source: (conn: string) => modReq<CalSource>("GET", `/calendar/sources/${enc(conn)}`),
  sync: (conn: string) => modReq<CalSource>("POST", `/calendar/sources/${enc(conn)}/sync`),
  upload: (conn: string, name: string, text: string) => modReq<CalSource>("PUT", `/calendar/sources/${enc(conn)}/ics`, { name, text }),
  edit: (id: string, e: CalEdit) => modReq<CalCalendar>("PATCH", `/calendar/calendars/${enc(id)}`, e),
  /** the caller's own meetings over whole local days (`to` a date: the end of that day); none given: today */
  events: (q: { from?: string; to?: string } = {}) => modReq<Agenda>("GET", "/calendar/events" + qs(q)),
  event: (id: string) => modReq<EventDetail>("GET", `/calendar/events/${enc(id)}`),
  findTime: (b: { duration_min: number; people?: string[]; from?: string; to?: string }) => modReq<FreeTime>("POST", "/calendar/find-time", b),
}
