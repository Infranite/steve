/* The calendar part of a connection on the 接入 page: a calendar source (an ICS subscription or file, the demo
 * calendar, a connector plugin that declares calendar.v1) lists its calendars here. For each: on or off, whose it
 * is (yours, or a contact's), how much Steve keeps (everything, or only busy times — the default for someone
 * else's), and how fresh it is ("数据截至 hh:mm", the error when the last sync failed). Sync now; an ICS source
 * without a subscription address takes an .ics file. Renders nothing for a connection that is no calendar source. */
import { useEffect, useRef, useState } from "react"
import { CalendarIcon, CheckIcon, RefreshCwIcon, UploadIcon, UserRoundIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { Spinner } from "@/components/ui/spinner"
import { CommandMenu } from "@/components/affect/command-menu-clean"
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover"
import { Group, Notice, Row, SectionLabel } from "@/ui"
import { Select } from "@/view-shared"
import { useT } from "@/i18n"
import { ago } from "@/i18n/format"
import { toast } from "@/store"
import { useBusy } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { people, type ContactBrief } from "@/api/people"
import { calendarApi, type CalCalendar, type CalOwnershipPatch, type CalSource } from "@/api/calendar"
import { CalendarColorPicker } from "@/calendar/color-picker"
import { knownTz } from "@/calendar/data"
import { syncTimeLabel } from "@/calendar/format"
import { colorOf, isSourcePaused, isSourceReadOnly, lastSyncedAtOf } from "@/calendar/model"
import { useMinute } from "@/todos/data"

/** how fresh a calendar is, in one line */
function freshness(c: CalCalendar, paused: boolean, t: ReturnType<typeof useT>) {
  const asOf = c.synced_at ? ago(c.synced_at) : null
  if (!c.enabled) return t("integrations:calendar.off")
  if (paused) return asOf ? t("integrations:calendar.pausedAsOf", { asOf }) : t("integrations:calendar.pausedNotYet")
  if (c.sync_state === "error") return asOf ? t("integrations:calendar.failedAsOf", { error: c.sync_error ?? "", asOf }) : t("integrations:calendar.failed", { error: c.sync_error ?? "" })
  if (!asOf) return t("integrations:calendar.notYet")
  return t("integrations:calendar.asOf", { asOf })
}

/** how a calendar relates to you: managed by you, subscribed by you, or another contact's (for free/busy) */
function OwnershipPick({ c, onPick, disabled }: { c: CalCalendar; onPick: (next: CalOwnershipPatch) => void; disabled?: boolean }) {
  const t = useT()
  const [open, setOpen] = useState(false), [q, setQ] = useState(""), [found, setFound] = useState<ContactBrief[] | null>(null)
  useEffect(() => {
    if (!open) return
    let live = true
    const h = setTimeout(() => { people.contacts({ q: q.trim() || undefined, limit: 30 }).then((xs) => { if (live) setFound(xs) }, () => { if (live) setFound([]) }) }, q ? 150 : 0)
    return () => { live = false; clearTimeout(h) }
  }, [open, q])
  const label = c.scope === "mine"
    ? t("integrations:calendar.mine")
    : c.scope === "subscribed"
      ? t("integrations:calendar.subscribed")
      : c.scope === "person"
        ? (c.party_name ?? c.party_id ?? t("integrations:calendar.unassigned"))
        : t("integrations:calendar.unassigned")
  const xs = (found ?? []).filter((p) => p.kind !== "bot" && !p.is_me)
  const scopeContent = (title: string, desc: string) => (
    <span className="flex min-w-0 flex-1 flex-col leading-tight">
      <span className="truncate text-[13px] text-foreground">{title}</span>
      <span className="truncate text-[11px] text-muted-foreground">{desc}</span>
    </span>
  )
  const ownCommands = [
    {
      id: "__mine",
      label: t("integrations:calendar.mine"),
      content: scopeContent(t("integrations:calendar.mine"), t("integrations:calendar.mineHint")),
      trailing: c.scope === "mine" ? <CheckIcon className="size-4" /> : undefined,
      data: { "data-calendar-person-opt": "mine" },
    },
    ...(c.role !== "free_busy" ? [{
      id: "__subscribed",
      label: t("integrations:calendar.subscribed"),
      content: scopeContent(t("integrations:calendar.subscribed"), t("integrations:calendar.subscribedHint")),
      trailing: c.scope === "subscribed" ? <CheckIcon className="size-4" /> : undefined,
      data: { "data-calendar-person-opt": "subscribed" },
    }] : []),
  ]
  const peopleCommands = xs.map((p) => ({
    id: p.id,
    label: p.name,
    trailing: c.scope === "person" && c.party_id === p.id ? <CheckIcon className="size-4" /> : undefined,
    data: { "data-calendar-person-opt": p.name },
  }))
  return (
    <Popover open={open} onOpenChange={(o) => { setOpen(o); if (!o) setQ("") }}>
      <PopoverTrigger render={<Button variant="outline" size="xs" disabled={disabled} className="h-6 max-w-[200px] gap-1 rounded-full px-2 font-normal" aria-label={t("integrations:calendar.whoseAria", { name: c.name, who: label })} data-calendar-person={c.id} />}>
        <UserRoundIcon className="size-3.5 shrink-0 text-muted-foreground" /><span className="truncate">{label}</span>
      </PopoverTrigger>
      <PopoverContent align="start" className="w-[min(320px,calc(100vw-24px))] gap-0 rounded-2xl p-0">
        <div className="border-b px-3 py-2 type-footnote text-muted-foreground">{t("integrations:calendar.whoseOf", { name: c.name })}</div>
        <CommandMenu
          bare
          autoFocus
          showFooter={false}
          shouldFilter={false}
          onQueryChange={setQ}
          onClose={() => setOpen(false)}
          labels={{ placeholder: t("integrations:calendar.search"), empty: found ? t("integrations:calendar.noMatch") : t("integrations:calendar.loading") }}
          groups={[
            { id: "self", label: t("integrations:calendar.groupMine"), commands: ownCommands },
            ...(peopleCommands.length > 0 ? [{ id: "people", label: t("integrations:calendar.groupPeople"), commands: peopleCommands }] : []),
          ]}
          onRun={(id) => {
            setOpen(false)
            if (id === "__mine") { if (c.scope !== "mine") onPick({ kind: "mine" }) }
            else if (id === "__subscribed") { if (c.scope !== "subscribed") onPick({ kind: "subscribed" }) }
            else if (c.scope !== "person" || c.party_id !== id) onPick({ kind: "person", party_id: id })
          }}
        />
      </PopoverContent>
    </Popover>
  )
}

function CalendarRow({ c, index, paused, readOnly, onChange }: { c: CalCalendar; index: number; paused: boolean; readOnly: boolean; onChange: (x: CalCalendar) => void }) {
  const t = useT()
  const [busy, act] = useBusy()
  const locked = busy || readOnly
  const edit = async (e: Parameters<typeof calendarApi.edit>[1], ok?: string) => {
    if (readOnly) return
    const x = await act(() => calendarApi.edit(c.id, e), ok)
    if (x) onChange(x)
  }
  const busyOnly = c.role === "free_busy"
  const swatch = colorOf(c.color, index)
  const ownershipToast = (next: CalOwnershipPatch) =>
    next.kind === "mine" ? t("integrations:calendar.boundMine")
      : next.kind === "subscribed" ? t("integrations:calendar.boundSubscribed")
        : t("integrations:calendar.boundOther")
  return (
    <Row title={<span className="inline-flex min-w-0 items-center gap-1.5"><CalendarColorPicker id={c.id} name={c.name} color={swatch} colorSet={c.color_set} disabled={locked} onPick={(color) => void edit({ color })} /><span className="truncate">{c.name}</span></span>}
      sub={<span className="flex flex-col gap-1.5">
        <span className={c.enabled && !paused && c.sync_state === "error" ? "text-attention" : undefined} data-calendar-state={paused ? "paused" : c.sync_state}>{freshness(c, paused, t)}</span>
        {c.enabled && <span className="flex flex-wrap items-center gap-1.5">
          <OwnershipPick c={c} disabled={locked} onPick={(ownership) => void edit({ ownership }, ownershipToast(ownership))} />
          <Select value={c.detail} testId={"calendar-detail-" + c.id} disabled={locked} label={t("integrations:calendar.detailAria", { name: c.name })}
            onChange={(v) => void edit({ detail: v as "full" | "busy" })}
            options={[{ v: "full", l: t("integrations:calendar.detailFull"), disabled: busyOnly }, { v: "busy", l: t("integrations:calendar.detailBusy") }]} />
          {busy && <Spinner className="size-3" />}
        </span>}
      </span>}
      data-calendar={c.id} data-calendar-detail={c.detail} data-calendar-mine={c.mine} data-calendar-scope={c.scope}>
      <Switch checked={c.enabled} disabled={locked} onCheckedChange={(on) => void edit({ enabled: on })} aria-label={t("integrations:calendar.enableAria", { name: c.name })} />
    </Row>
  )
}

/** a connection's calendars; nothing when it is no calendar source */
export function CalendarSection({ conn, bare }: { conn: string; bare?: boolean }) {
  const t = useT(), now = useMinute(), tz = knownTz()
  // Config-plane subscription only: background calendar event sync emits `"calendar"` continuously.
  const L = useHubQuery(["calendar", "source", conn], () => calendarApi.source(conn), { events: ["connection"], refetchOnVisible: true })
  const [x, setX] = useState<CalSource | null>(null)
  const [busy, act] = useBusy()
  const file = useRef<HTMLInputElement>(null)
  useEffect(() => { if (L.data !== undefined) setX(L.data) }, [L.data])
  if (L.error) return <p role="alert" className="type-callout text-destructive">{L.error.message}</p>
  if (!x) return null
  const cals = x.calendars.filter((c) => !c.gone)
  const paused = isSourcePaused(x)
  const readOnly = isSourceReadOnly(x)
  const lastSync = lastSyncedAtOf([x])
  const needsFile = !!x.ics && !x.ics.subscribed
  const sync = async () => {
    if (readOnly) return
    const r = await act(() => calendarApi.sync(conn))
    if (!r) return
    setX(r)
    toast(r.report?.skipped ? t("integrations:calendar.justSynced") : r.report?.errors.length ? t("integrations:calendar.syncFailed") : t("integrations:calendar.synced"))
  }
  const upload = async (f: File) => {
    if (readOnly) return
    const text = await f.text()
    const r = await act(() => calendarApi.upload(conn, f.name, text), t("integrations:calendar.uploaded", { name: f.name }))
    if (r) setX(r)
  }
  return (
    <section data-calendar-section={conn} data-calendar-paused={paused ? "true" : undefined} data-calendar-readonly={readOnly ? "true" : undefined}>
      {!bare && <SectionLabel><span className="inline-flex items-center gap-1.5"><CalendarIcon className="size-3.5" aria-hidden />{t("integrations:calendar.title")}</span></SectionLabel>}
      {paused && (
        <Notice tone="attention" role="status" className="mb-2" data-calendar-paused-note>
          {lastSync != null ? t("integrations:calendar.pausedBanner", { when: syncTimeLabel(lastSync, tz, now) }) : t("integrations:calendar.pausedNeverSynced")}
        </Notice>
      )}
      {cals.length > 0
        ? <Group>{cals.map((c, i) => <CalendarRow key={c.id} c={c} index={i} paused={paused} readOnly={readOnly} onChange={(nc) => setX({ ...x, calendars: x.calendars.map((y) => (y.id === nc.id ? nc : y)) })} />)}</Group>
        : <div className="px-1 type-callout text-muted-foreground" data-calendar-empty>{needsFile ? t("integrations:calendar.noFile") : t("integrations:calendar.none")}</div>}
      <div className="mt-2 flex flex-wrap items-center gap-2">
        <Button size="sm" variant="outline" disabled={busy || readOnly} onClick={() => void sync()} data-calendar-sync><RefreshCwIcon />{t("integrations:calendar.syncNow")}</Button>
        {needsFile && <>
          <input ref={file} type="file" accept=".ics,text/calendar" className="hidden" onChange={(e) => { const f = e.target.files?.[0]; e.target.value = ""; if (f) void upload(f) }} data-calendar-file-input />
          <Button size="sm" variant="outline" disabled={busy || readOnly} onClick={() => file.current?.click()} data-calendar-upload><UploadIcon />{x.ics?.file ? t("integrations:calendar.replaceFile") : t("integrations:calendar.uploadFile")}</Button>
          {x.ics?.file && <span className="type-footnote text-muted-foreground" data-calendar-file>{x.ics.file}</span>}
        </>}
        {busy && <Spinner className="size-3" />}
      </div>
      {!bare && <div className="mt-2 px-1 type-footnote text-muted-foreground">{t("integrations:calendar.note")}</div>}
    </section>
  )
}
