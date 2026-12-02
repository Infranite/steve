/* #/auto/schedules — 定时任务 (schedules.md §9, prototype Schedules / NewScheduleDialog) */
import { useEffect, useState, type ReactNode } from "react"
import { ChevronRightIcon, ClockIcon, HistoryIcon, PlayIcon, PlusIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { Input } from "@/components/ui/input"
import { NumberField } from "@/components/ui/pickers"
import { Textarea } from "@/components/ui/textarea"
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog"
import { Empty, StatusDot, go, Panel, Tile, Pill, Notice } from "@/ui"
import { ActorAvatar } from "@/components/actor-avatar"
import { cn } from "@/lib/utils"
import { st, botName, toast, useUserTimezone } from "@/store"
import { TimezoneFollowInline } from "@/timezone"
import { flowApi, errText, type Parsed, type Schedule, type ScheduleBody, type ScheduleMode, type ScheduleRun } from "@/api/flow"
import type { HubQuery } from "@/data/use-hub-query"
import { HubError } from "@/api"
import { useRuntimeSetupHref } from "@/runtime-access"
import { Modal, Pick, Failed, Clamp, when, botOptions, mainBot, RUN_STATUS } from "@/auto/common"
import { t, useT } from "@/i18n"
import { date, num } from "@/i18n/format"

const MODES: ScheduleMode[] = ["item_auto", "item", "propose", "report"]
/** how a schedule runs, in the current language */
export const modeLabel = (m: ScheduleMode) => t(`auto:schedule.mode.${m}`)
const TRIGGERS = ["time", "manual", "catch_up"] as const
const triggerLabel = (x: string) => ((TRIGGERS as readonly string[]).includes(x) ? t(`auto:schedule.trigger.${x as (typeof TRIGGERS)[number]}`) : x)
const TZS = ["Asia/Taipei", "Asia/Shanghai", "Asia/Tokyo", "UTC", "Europe/London", "America/Los_Angeles", "America/New_York"]
const usd = (n: number) => (n ? t("auto:schedule.usd", { n: num(n, { minimumFractionDigits: 2, maximumFractionDigits: 2, useGrouping: false }) }) : t("auto:schedule.unlimited"))

export function Schedules({ L, onNew }: { L: HubQuery<Schedule[]>; onNew: () => void }) {
  const [open, setOpen] = useState<string | null>(null), [del, setDel] = useState<Schedule | null>(null), [edit, setEdit] = useState<Schedule | null>(null), [busy, setBusy] = useState<string | null>(null)
  const t = useT()
  if (L.error && !L.data) return <Failed title="" msg={errText(L.error)} retry={() => void L.reload()} />
  if (!L.data) return null
  const act = async (key: string, f: () => Promise<unknown>, ok: string) => {
    setBusy(key)
    try { await f(); toast(ok); await L.reload() } catch (e) { toast(errText(e)) } finally { setBusy(null) }
  }
  return (<>
    <AlertDialog open={!!del} onOpenChange={(o) => !o && setDel(null)}><AlertDialogContent>
      <AlertDialogHeader><AlertDialogTitle>{t("auto:schedule.deleteTitle", { name: del?.name ?? "" })}</AlertDialogTitle><AlertDialogDescription>{t("auto:schedule.deleteDesc")}</AlertDialogDescription></AlertDialogHeader>
      <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel><AlertDialogAction variant="destructive" onClick={() => { const d = del!; setDel(null); setOpen(null); void act("del", () => flowApi.deleteSchedule(d.id), t("auto:schedule.deleted")) }} data-del-schedule-confirm>{t("common:action.delete")}</AlertDialogAction></AlertDialogFooter>
    </AlertDialogContent></AlertDialog>
    {edit && <NewScheduleDialog edit={edit} onClose={() => setEdit(null)} onSaved={() => void L.reload()} />}
    {!L.data.length ? <Empty title={t("auto:schedule.emptyTitle")} sub={t("auto:schedule.emptySub")} action={<Button variant="outline" onClick={onNew}><PlusIcon />{t("auto:newSchedule")}</Button>} />
    : <Panel>{L.data.map((s) => (
      <Collapsible key={s.id} open={open === s.id} onOpenChange={(o) => setOpen(o ? s.id : null)}>
        <div className="flex items-center gap-3 rounded-lg px-3 py-3 transition-colors hover:bg-accent">
          <Tile I={ClockIcon} className={cn(!s.enabled && "opacity-60")} />
          <CollapsibleTrigger className="min-w-0 flex-1 text-left" data-schedule-row={s.id}>
            <div className={cn("truncate type-body font-medium", !s.enabled && "text-muted-foreground")}>{s.name}</div>
            <div className="mt-0.5 truncate type-footnote text-muted-foreground">{[s.describe, s.enabled ? (s.next_at ? t("auto:schedule.next", { time: when(s.next_at) }) : t("auto:schedule.onPlan")) : t("auto:disabled")].join(" · ")}</div>
          </CollapsibleTrigger>
          {s.enabled && s.blocked ? <Pill tone="attention" data-schedule-blocked>{t("auto:schedule.blocked")}</Pill>
            : s.last?.status === "failed" && <Pill tone="destructive" data-schedule-failed>{t("auto:schedule.lastFailed")}</Pill>}
          <Switch checked={s.enabled} disabled={busy === "on" + s.id} onCheckedChange={(v) => void act("on" + s.id, () => flowApi.patchSchedule(s.id, { enabled: v }), v ? t("auto:enabled") : t("auto:schedule.disabledToast"))} aria-label={t("auto:enableName", { name: s.name })} />
        </div>
        <CollapsibleContent>
          {open === s.id && <ScheduleDetail s={s} busy={busy} onRun={() => void act("run" + s.id, () => flowApi.runSchedule(s.id), t("auto:schedule.started", { name: s.name }))} onEdit={() => setEdit(s)} onDelete={() => setDel(s)} />}
        </CollapsibleContent>
      </Collapsible>
    ))}</Panel>}
  </>)
}

function ScheduleDetail({ s, busy, onRun, onEdit, onDelete }: { s: Schedule; busy: string | null; onRun: () => void; onEdit: () => void; onDelete: () => void }) {
  const runtimeSetupHref = useRuntimeSetupHref(s.enabled && !!s.blocked)
  const [runs, setRuns] = useState<ScheduleRun[] | null>(null), [more, setMore] = useState(true)
  const t = useT()
  const load = async (before?: number) => {
    try { const xs = await flowApi.scheduleRuns(s.id, before, 20); setRuns((r) => (before ? [...(r ?? []), ...xs] : xs)); setMore(xs.length === 20) } catch (e) { toast(errText(e)) }
  }
  useEffect(() => { void load() }, [s.id, s.last?.at, busy])
  /* a morning brief: made by rule for you alone, no Bot; its time follows your own time zone */
  const brief = s.mode === "brief"
  const rows: [string, ReactNode][] = [
    [t("auto:schedule.rowWhat"), <span className="whitespace-pre-wrap [overflow-wrap:anywhere]">{brief ? t("auto:schedule.briefWhat") : s.what}</span>],
    [t("auto:schedule.rowTime"), brief ? <>{s.describe} <TimezoneFollowInline tzOverride={s.tz} className="type-footnote text-muted-foreground" /></> : <>{s.describe} <span className="type-footnote text-muted-foreground">{s.tz} · <span className="font-mono">{s.cron}</span></span></>],
    [t("auto:schedule.rowRun"), brief ? <span>{modeLabel(s.mode)}</span> : <span className="inline-flex items-center gap-1.5"><ActorAvatar actorId={s.bot} size={16} />{botName(s.bot)} · {modeLabel(s.mode)}</span>],
    [t("auto:schedule.rowRules"), <span className="text-muted-foreground">{brief ? t("auto:schedule.briefRules") : t("auto:schedule.rules", { missed: t(`auto:schedule.missed.${s.missed}`), overlap: t(`auto:schedule.overlap.${s.overlap}`), budget: usd(s.budget_usd) })}</span>],
  ]
  return (
    <div className="flex flex-col gap-4 px-3 pb-4 sm:pl-14" data-schedule-detail={s.id}>
      {s.enabled && s.blocked && <Notice tone="attention" data-schedule-blocked-reason action={<a href={runtimeSetupHref} className="whitespace-nowrap steve-link">{t("auto:schedule.blockedFix")}</a>}>{s.blocked}</Notice>}
      {s.last?.status === "failed" && s.last.text && <Notice tone="destructive" data-schedule-error><Clamp text={s.last.text} /></Notice>}
      <div className="grid gap-x-6 gap-y-4 sm:grid-cols-2">
        <dl className="grid grid-cols-[64px_1fr] content-start gap-x-3 gap-y-2 type-callout">
          {rows.map(([k, v]) => <div key={k} className="contents"><dt className="text-muted-foreground">{k}</dt><dd className="min-w-0">{v}</dd></div>)}
        </dl>
        <div className="min-w-0">
          <div className="mb-1.5 flex items-center gap-1.5 type-label text-tertiary"><HistoryIcon className="size-3.5" aria-hidden />{t("auto:schedule.runs")}</div>
          {!runs ? <div className="type-footnote text-muted-foreground">{t("auto:loading")}</div> : !runs.length ? <div className="type-footnote text-muted-foreground">{t("auto:noRuns")}</div> : <ul className="flex max-h-64 flex-col overflow-y-auto" data-schedule-runs>
            {runs.map((r) => <RunRow key={r.id} r={r} />)}
            {more && <li><button type="button" className="px-1 py-1 type-footnote steve-link" onClick={() => void load(runs[runs.length - 1]?.started)}>{t("auto:schedule.earlier")}</button></li>}
          </ul>}
        </div>
      </div>
      <div className="flex flex-wrap gap-2">{!brief && <Button size="sm" variant="outline" disabled={busy === "run" + s.id} onClick={onRun} data-run-now><PlayIcon />{t("auto:schedule.runNow")}</Button>}<Button size="sm" variant="ghost" className="text-muted-foreground" onClick={onEdit} data-edit-schedule>{t("common:action.edit")}</Button><span className="flex-1" /><Button size="sm" variant="ghost" className="text-destructive" onClick={onDelete} data-del-schedule>{t("common:action.delete")}</Button></div>
    </div>
  )
}

/** one run: its time, what came of it, how it was triggered; an error opens in place, an item opens the item */
function RunRow({ r }: { r: ScheduleRun }) {
  const [open, setOpen] = useState(false)
  const t = useT(), startup = r.startup
  const on = r.item_id ? () => go("#/items/" + r.item_id) : r.error ? () => setOpen(!open) : undefined
  const counted = r.start_failures != null
  const stamp = (ts: number) => <time dateTime={new Date(ts).toISOString()} title={date(ts, { dateStyle: "medium", timeStyle: "medium" })}>{when(ts)}</time>
  return (
    <li>
      <button type="button" disabled={!on} onClick={on} aria-expanded={r.error && !r.item_id ? open : undefined} className="flex w-full items-start gap-2 rounded-md px-1 py-1.5 text-left type-footnote enabled:hover:bg-accent" data-schedule-run={r.id}>
        <span className="mt-1 shrink-0"><StatusDot s={RUN_STATUS[r.status]?.[1] ?? "idle"} /></span>
        <span className="min-w-0 flex-1">
          <span className="flex items-center gap-2">
            <span className={cn("min-w-0 flex-1 truncate", r.error && "text-destructive")}>{r.error || r.outcome_label || RUN_STATUS[r.status]?.[0]}</span>
            <span className="shrink-0 text-muted-foreground">{startup?.source === "digest.bot" ? t("auto:schedule.digestQueue") : triggerLabel(r.trigger)}{r.cost_usd ? " · " + usd(r.cost_usd) : ""}</span>
            {r.item_id && <ChevronRightIcon className="size-3.5 shrink-0 text-tertiary" aria-hidden />}
          </span>
          {counted ? <span className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-muted-foreground" data-run-failures>
            <Badge variant="secondary" size="sm">{t("auto:schedule.sameError", { count: r.start_failures })}</Badge>
            {r.first_at != null && <span data-run-first>{t("auto:schedule.firstFailure")} {stamp(r.first_at)}</span>}
            <span data-run-latest>{t("auto:schedule.latestFailure")} {stamp(r.at)}</span>
          </span> : <span className="text-muted-foreground">{stamp(r.at)}</span>}
          {startup?.state === "started" && <span className="ml-2 text-muted-foreground" data-run-started>{t("auto:schedule.startupStarted")}</span>}
        </span>
      </button>
      {open && r.error && <div className="mb-1 ml-5 space-y-2 rounded-md bg-destructive/8 px-2 py-1.5 type-footnote [overflow-wrap:anywhere] text-foreground/85">
        {startup && <div className="space-y-1 border-b border-border pb-2" data-run-startup={startup.state}>
          <div className="font-medium" data-run-budget>{t("auto:schedule.startupBudget", { attempts: num(startup.attempts), limit: num(startup.limit) })}</div>
          {startup.source === "digest.bot" && startup.state !== "started" && <p>{t(startup.state === "dead" ? "auto:schedule.startupDead" : "auto:schedule.startupRetrying")}</p>}
        </div>}
        <div className="whitespace-pre-wrap" data-run-error>{r.error}</div>
      </div>}
    </li>
  )
}

/* the prototype's four templates; they only fill the form. `when` stays in Chinese: it is the phrase the hub's
 * rule parser reads (anything else goes to the slower model fallback). */
const TEMPLATES = (): { n: string; when: string; what: string; mode: ScheduleMode; bot: string; show: boolean }[] => [
  { n: t("auto:schedule.tplReport"), when: "每天 08:30", what: t("auto:schedule.tplReportWhat"), mode: "report", bot: mainBot(), show: true },
  { n: t("auto:schedule.tplWeekly"), when: "每周五 09:00", what: t("auto:schedule.tplWeeklyWhat"), mode: "item_auto", bot: mainBot(), show: true },
  { n: t("auto:schedule.tplCleanup"), when: "每天 23:00", what: t("auto:schedule.tplCleanupWhat"), mode: "item", bot: Object.keys(st.bots).find((k) => /运维|ops/i.test(st.bots[k].n + k)) ?? mainBot(), show: true },
  { n: t("auto:schedule.tplBills"), when: "每月 1 日 10:00", what: t("auto:schedule.tplBillsWhat"), mode: "report", bot: Object.keys(st.bots).find((k) => /邮件|mail/i.test(st.bots[k].n + k)) ?? "", show: Object.keys(st.bots).some((k) => /邮件|mail/i.test(st.bots[k].n + k)) },
]

/* a new schedule's budget follows its mode until you type one: an agent run costs dollars, a report cents */
export const defaultBudget = (m: ScheduleMode) => (m === "item" || m === "item_auto" ? 20 : 1)

export function NewScheduleDialog({ edit, bot, onClose, onSaved }: { edit?: Schedule; bot?: string; onClose: () => void; onSaved: (s: Schedule) => void }) {
  const [name, setName] = useState(edit?.name ?? ""), [w, setW] = useState(edit?.when ?? "每周一 09:00"), [what, setWhat] = useState(edit?.what ?? "")
  const [b, setB] = useState(edit?.bot ?? bot ?? mainBot()), [mode, setMode] = useState<ScheduleMode>(edit?.mode ?? "item_auto")
  const [missed, setMissed] = useState<Schedule["missed"]>(edit?.missed ?? "catch_up_once"), [overlap, setOverlap] = useState<Schedule["overlap"]>(edit?.overlap ?? "skip")
  const [budget, setBudget] = useState(String(edit?.budget_usd ?? defaultBudget(edit?.mode ?? "item_auto"))), [budTouched, setBudTouched] = useState(false), [adv, setAdv] = useState(false)
  const pickMode = (m: ScheduleMode) => { setMode(m); if (!edit && !budTouched) setBudget(String(defaultBudget(m))) }
  const userTz = useUserTimezone()
  const [cron, setCron] = useState(""), [tz, setTz] = useState(edit?.tz ?? "")
  const [parsed, setParsed] = useState<Parsed | null>(null), [perr, setPerr] = useState(""), [busy, setBusy] = useState(false)
  const t = useT()
  const tzChoices = edit?.tz && !TZS.includes(edit.tz) ? [edit.tz, ...TZS] : TZS
  /* live parse, 300 ms after you stop typing */
  useEffect(() => {
    if (cron.trim() || !w.trim()) { setParsed(null); setPerr(""); return }
    const timer = setTimeout(() => { flowApi.parseWhen(w.trim(), tz || undefined).then((p) => { setParsed(p); setPerr("") }, (e) => { setParsed(null); setPerr(e instanceof HubError ? e.message : errText(e)) }) }, 300)
    return () => clearTimeout(timer)
  }, [w, tz, cron])
  const bud = Number(budget), budOk = budget.trim() !== "" && bud >= 0 && bud <= 50
  /* a morning brief changes only its name and time (its zone is yours, the rest is fixed) */
  const brief = edit?.mode === "brief"
  const ok = name.trim() && name.trim().length <= 40 && (cron.trim() || (w.trim() && !perr)) && (brief || (what.trim() && b && budOk))
  const submit = async () => {
    const body: ScheduleBody = brief
      ? { name: name.trim() }
      : { name: name.trim(), what: what.trim(), bot: b, mode, missed, overlap, budget_usd: bud, ...(tz ? { tz } : edit ? { tz: "" } : {}) }
    if (cron.trim()) body.cron = cron.trim()
    if (!edit || w.trim() !== edit.when || cron.trim()) { if (w.trim()) body.when = w.trim() }
    setBusy(true)
    try { const s = edit ? await flowApi.patchSchedule(edit.id, body) : await flowApi.newSchedule(body); toast(edit ? t("common:state.saved") : s.next_at ? t("auto:schedule.createdNext", { time: when(s.next_at) }) : t("auto:schedule.createdPlan")); onSaved(s); onClose() }
    catch (e) { toast(errText(e)) } finally { setBusy(false) }
  }
  const tpl = TEMPLATES().filter((x) => x.show)
  return (
    <Modal title={edit ? t("auto:schedule.editTitle") : t("auto:newSchedule")} desc={t("auto:schedule.desc")} onClose={onClose}
      footer={<><Button variant="outline" onClick={onClose}>{t("common:action.cancel")}</Button><Button disabled={!ok || busy} onClick={() => void submit()} data-testid="schedule-go">{edit ? t("common:action.save") : t("auto:schedule.create")}</Button></>}>
      {!edit && <div className="flex flex-wrap gap-1.5" role="group" aria-label={t("auto:schedule.templates")}>{tpl.map((x) => <Button key={x.n} size="xs" variant="outline" onClick={() => { setName(x.n); setW(x.when); setWhat(x.what); pickMode(x.mode); if (x.bot) setB(x.bot); setCron("") }} data-tpl={x.n}>{x.n}</Button>)}</div>}
      <FieldGroup className="gap-4">
        <Field><FieldLabel htmlFor="sch-name">{t("auto:schedule.name")}</FieldLabel><Input id="sch-name" maxLength={40} value={name} onChange={(e) => setName(e.target.value)} placeholder={t("auto:schedule.namePlaceholder")} data-schedule-name /></Field>
        <Field><FieldLabel htmlFor="sch-when">{t("auto:schedule.when")}</FieldLabel><Input id="sch-when" maxLength={60} value={w} onChange={(e) => setW(e.target.value)} placeholder={t("auto:schedule.whenPlaceholder")} aria-describedby="sch-when-desc" data-schedule-when disabled={!!cron.trim()} />
          <FieldDescription id="sch-when-desc" aria-live="polite" data-parse>{cron.trim() ? t("auto:schedule.byCron") : perr ? <span className="text-destructive">{perr}</span> : parsed ? <span className="flex flex-col gap-0.5">
            <span><span className="text-foreground">{parsed.describe}</span> <span className="font-mono">{t("auto:schedule.cronParen", { cron: parsed.cron })}</span>{parsed.by === "model" && " · " + t("auto:schedule.byModel")}</span>
            <span>{t("auto:schedule.upcoming", { times: parsed.next.map(when).join(t("auto:sep.list")) })}</span>
            {parsed.assumed && <span>{parsed.assumed}</span>}{parsed.notes?.map((x) => <span key={x}>{x}</span>)}</span> : t("auto:schedule.whenHint")}</FieldDescription></Field>
        <button type="button" className="-mt-2 self-start type-footnote text-muted-foreground hover:text-foreground" aria-expanded={adv} onClick={() => setAdv(!adv)}>{adv ? t("auto:schedule.advHide") : t("auto:schedule.advShow")}</button>
        {adv && <div className="grid grid-cols-2 gap-3 anim-in">
          <Field><FieldLabel htmlFor="sch-cron">{t("auto:schedule.cron")}</FieldLabel><Input id="sch-cron" className="type-code" value={cron} onChange={(e) => setCron(e.target.value)} placeholder={parsed?.cron ?? edit?.cron ?? "30 9 * * 1-5"} /></Field>
          {!brief && <><Field><FieldLabel>{t("auto:schedule.tz")}</FieldLabel><Pick label={t("auto:schedule.tz")} value={tz || "_"} options={[{ v: "_", l: userTz?.effective ? t("auto:schedule.tzFollow", { tz: userTz.effective }) : t("auto:schedule.tzDefault") }, ...tzChoices.map((v) => ({ v, l: v }))]} onChange={(v) => setTz(v === "_" ? "" : v)} className="w-full" /></Field>
          <Field><FieldLabel>{t("auto:schedule.missedLabel")}</FieldLabel><Pick label={t("auto:schedule.missedLabel")} value={missed} options={[{ v: "catch_up_once", l: t("auto:schedule.missedCatchUp") }, { v: "skip", l: t("auto:schedule.missed.skip") }]} onChange={setMissed} className="w-full" /></Field>
          <Field><FieldLabel>{t("auto:schedule.overlapLabel")}</FieldLabel><Pick label={t("auto:schedule.overlapLabel")} value={overlap} options={[{ v: "skip", l: t("auto:schedule.overlap.skip") }, { v: "run", l: t("auto:schedule.overlap.run") }]} onChange={setOverlap} className="w-full" /></Field></>}
        </div>}
        {brief ? <FieldDescription data-brief-note>{t("auto:schedule.briefEdit")} <TimezoneFollowInline tzOverride={edit?.tz} /></FieldDescription> : <>
        <Field><FieldLabel htmlFor="sch-what">{t("auto:schedule.what")}</FieldLabel><Textarea id="sch-what" maxLength={2000} className="min-h-16" value={what} onChange={(e) => setWhat(e.target.value)} placeholder={t("auto:schedule.whatPlaceholder")} data-schedule-what /></Field>
        <Field orientation="horizontal" className="justify-between"><FieldLabel>{t("auto:schedule.handTo")}</FieldLabel><Pick label={t("auto:schedule.handToAria")} value={b} options={botOptions()} onChange={setB} testId="sch-bot" /></Field>
        <Field orientation="horizontal" className="justify-between"><FieldLabel>{t("auto:schedule.modeLabel")}</FieldLabel><Pick label={t("auto:schedule.modeLabel")} value={mode} options={MODES.map((v) => ({ v, l: modeLabel(v) }))} onChange={pickMode} testId="sch-mode" /></Field>
        <Field orientation="horizontal" className="justify-between"><FieldLabel htmlFor="sch-budget">{t("auto:schedule.budget")}</FieldLabel><NumberField id="sch-budget" min={0} max={50} step={0.5} className="w-28" value={budget.trim() === "" || isNaN(Number(budget)) ? null : Number(budget)} onValueChange={(v) => { setBudget(v == null ? "" : String(v)); setBudTouched(true) }} aria-invalid={!budOk} /></Field>
        </>}
      </FieldGroup>
    </Modal>
  )
}
