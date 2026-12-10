import { getItems, getItem } from "@/store"
/* 设置 · 操作记录: what was changed in this workspace and by whom, newest first: the Hub's audit trail, for the
 * instance's owner, as the affectUI Activity list. An entry reads as a sentence (what · on what), with who did it (you,
 * a Bot on its own, Steve, another member, the Hub) as a dot, grouped by day; the detail its writer kept opens under it.
 * The filters (by who) and the search work on the pages read so far. An action this page has
 * no words for goes by its code. */
import { useEffect, useMemo, useState } from "react"
import { BotIcon, BrainIcon, CircleCheckIcon, ContactRoundIcon, FolderIcon, HardDriveIcon, HistoryIcon, KeyRoundIcon, ListTodoIcon, LockIcon, PlugIcon, SettingsIcon, ShieldCheckIcon, SparklesIcon, WorkflowIcon } from "lucide-react"
import { api, HubError } from "@/api"
import { modelsApi } from "@/api/models"
import { systemApi } from "@/api/system"
import { Button } from "@/components/ui/button"
import { ActivityList, type ActivityItem, type ActivityWho } from "@/components/affect/agent-activity"
import { st, useStore } from "@/store"
import { Blank, Notice, Loading, go } from "@/ui"
import { t as tr, useT } from "@/i18n"
import { date, monthDayTime } from "@/i18n/format"
import { auditDetailRows, auditStepTask, auditSummary, auditTitle, type AuditEntry, type AuditPage, type AuditWords } from "@/audit"
import { disambiguateActors, formatActorName, resolveActor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"

export const AUDIT_CAT = Object.defineProperties(["audit", "", HistoryIcon, ""] as [string, string, any, string], {
  1: { get: () => tr("manage:audit.title"), enumerable: true },
  3: { get: () => tr("manage:audit.sub"), enumerable: true },
})

const PAGE = 50

/** the day an entry is filed under: 今天, 昨天, or its date (with the year when it is not this one) */
function dayOf(ts: number) {
  const d = new Date(ts), today = new Date(); today.setHours(0, 0, 0, 0)
  const diff = Math.round((today.getTime() - new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime()) / 86400000)
  if (diff <= 0) return tr("manage:audit.today")
  if (diff === 1) return tr("manage:audit.yesterday")
  return date(d, { ...(d.getFullYear() !== today.getFullYear() && { year: "numeric" }), month: "short", day: "numeric", weekday: "short" })
}

/** what kind of thing an action is about, as the row's glyph */
const MARKS: [RegExp, typeof HistoryIcon][] = [[/^decision\./, CircleCheckIcon], [/^preauthorized\.|^permission_policy\./, ShieldCheckIcon], [/^workflow\.|^flow\.|^run\./, WorkflowIcon], [/^item\./, ListTodoIcon], [/^project\./, FolderIcon], [/^disk\./, HardDriveIcon], [/^bot\./, BotIcon], [/^mm\./, BrainIcon], [/^(pair|client|token|passkey|oidc|user)\./, KeyRoundIcon], [/^(party|team|steward)\./, ContactRoundIcon], [/^vault\./, LockIcon], [/^plugin\./, PlugIcon], [/^onboard\./, SparklesIcon], [/^(settings|config|workspace)\./, SettingsIcon]]
const markOf = (action: string) => { const I = MARKS.find(([r]) => r.test(action))?.[1] ?? HistoryIcon; return <I /> }

/** who did it: you, another member, a Bot on its own, or the Hub itself. The Hub writes its
 *  own upkeep (a migration, an expiry, a restart's cleanup, a send attempt, what it seeds) under the main Bot's id,
 *  so that goes by the action, not the actor */
type Who = "me" | "bot" | "member" | "hub"
const UPKEEP = /\.(migrate|expire)$|^vault\.use_(failed|expired)$|^mail\.send\.attempt$|^disk\.(reclaim|backfill)$/
function whoOf(e: AuditEntry, me: string | null): Who {
  const actor = e.actor
  if (me && actor === me) return "me"
  if (actor === "hub" || actor === "system") return "hub"
  if (actor.startsWith("usr_")) return "member"
  if (UPKEEP.test(e.action) || e.detail?.source === "seed") return "hub"
  if (st.bots[actor] || st.allBots.some((b) => b.id === actor)) return "bot"
  return "hub"
}
const WHOS = (): ActivityWho[] => [
  { id: "me", label: tr("manage:audit.by.me"), tone: "self" },
  { id: "bot", label: tr("manage:audit.by.bot"), tone: "auto" },
  { id: "member", label: tr("manage:audit.by.member"), tone: "other" },
  { id: "hub", label: tr("manage:audit.by.hub"), tone: "other" },
]

export function AuditSettingsPane() {
  useStore()
  const t = useT()
  const [page, setPage] = useState<AuditPage | null>(null)
  const [err, setErr] = useState<string | null>(null), [denied, setDenied] = useState(false), [busy, setBusy] = useState(false)
  const [purposes, setPurposes] = useState<Record<string, string>>({})
  const [me, setMe] = useState<string | null>(() => st.me?.user_id ?? null)
  const load = (before?: number) => {
    setBusy(true); setErr(null)
    return systemApi.audit(PAGE, before)
      .then((p) => setPage((old) => (before && old ? { entries: [...old.entries, ...p.entries], names: { ...old.names, ...p.names }, more: p.more } : p)))
      .catch((e) => { if (e instanceof HubError && e.status === 403) setDenied(true); else setErr(e instanceof Error ? e.message : String(e)) })
      .finally(() => setBusy(false))
  }
  useEffect(() => {
    void load()
    /* the purposes by the names the models page gives them; without them an entry says the purpose's key */
    modelsApi.get().then((v) => setPurposes(Object.fromEntries(v.purposes.map((p) => [p.key, p.label])))).catch((e) => console.warn("audit purposes load failed", e))
    /* who "you" are, so your own steps say 你 */
    if (!st.me?.user_id) api.me().then((r) => setMe(r.user.id), (e) => console.warn("audit me load failed", e))
  }, [])
  const w: AuditWords = { names: page?.names ?? {}, purposes, workspaceId: st.workspace?.id }
  const items = useMemo(() => {
    if (!page) return []
    const meId = st.me?.user_id ?? me
    const ctx = {
      me: st.me,
      members: st.members,
      bots: st.bots,
      names: w.names,
      systemName: tr("manage:audit.by.hub"),
      delegatedApprovalName: tr("common:actor.delegatedApproval"),
      preauthorizedApprovalName: tr("common:actor.preauthorizedApproval"),
    }
    const actorRawOf = (e: AuditEntry, by: Who) =>
      e.actor === "steve:preauthorized" || e.actor === "steve:delegated_approval"
        ? e.actor
        : by === "hub" ? "system" : e.actor
    const disambig = disambiguateActors([
      ...st.members.map((m) => { const a = resolveActor(m.user_id, ctx); return { key: a.id ?? m.user_id, name: a.name, subtitle: a.subtitle, fallbackId: m.user_id } }),
      ...page.entries.map((e) => {
        const by = whoOf(e, meId)
        const a = resolveActor(actorRawOf(e, by), ctx)
        return { key: a.id ?? e.actor, name: a.name, subtitle: a.subtitle, fallbackId: a.id }
      }),
    ])
    const one = (e: AuditEntry): ActivityItem => {
      const by = whoOf(e, meId)
      const specialSystemActor = e.actor === "steve:preauthorized" || e.actor === "steve:delegated_approval"
      const actor = resolveActor(actorRawOf(e, by), ctx)
      const extra = disambig.get(actor.id ?? e.actor)
      const name = by === "hub" && !specialSystemActor
        ? tr("manage:audit.by.hub")
        : formatActorName(actor.name, extra, (n, ex) => tr("common:actor.disambiguated", { name: n, extra: ex }))
      const item = getItem(e.target)
      return {
        id: String(e.id), at: e.ts, mark: markOf(e.action), text: auditTitle(e, w), task: auditSummary(e, w) || undefined, by,
        /* you and generic Hub entries go by the filter's words; Bots, other members, and named system actors (pre-authorized / delegated) keep their label */
        byName: by === "me" || (by === "hub" && !specialSystemActor) ? undefined : name,
        byAvatar: <ActorAvatar actor={actor} disambiguator={extra} size={16} tooltip={false} />,
        open: item ? { label: tr("manage:audit.openItem", { id: item.id }), run: () => go("#/items/" + item.id) } : undefined,
        details: [
          { label: tr("manage:audit.when"), value: monthDayTime(e.ts) },
          { label: tr("manage:audit.who"), value: name === e.actor || (by !== "hub" && !e.actor.includes("_")) ? name : `${name}  ${e.actor}` },
          { label: tr("manage:audit.what"), value: [e.action, e.target].filter(Boolean).join("  "), mono: true },
          ...auditDetailRows(e, w),
        ],
        data: { "data-audit-entry": e.action },
      }
    }
    /* within a day, a run of one person doing what reads as the same thing folds into one row */
    const out: ActivityItem[] = []
    let run: AuditEntry[] = []
    /* a step of a run says what tells it apart from the others: what it changed, or else what it was done to */
    const step = (e: AuditEntry): ActivityItem => { const x = one(e); return { ...x, task: x.task ?? auditStepTask(e, w) } }
    const flush = () => { if (!run.length) return; const head = one(run[0]); out.push(run.length > 1 ? { ...head, steps: run.map(step) } : head); run = [] }
    for (const e of page.entries) {
      const a = run[0]
      if (a && (new Date(a.ts).toDateString() !== new Date(e.ts).toDateString() || a.actor !== e.actor || a.action !== e.action || auditTitle(a, w) !== auditTitle(e, w))) flush()
      run.push(e)
    }
    flush()
    return out
  }, [page, purposes, me, getItems()])
  if (denied) return <Blank data-audit-denied>{t("manage:audit.ownerOnly")}</Blank>
  if (!page) return err
    ? <Notice tone="destructive" action={<Button size="xs" variant="ghost" onClick={() => void load()}>{t("common:action.retry")}</Button>}>{t("manage:audit.failed", { error: err })}</Notice>
    : <Loading className="py-12" />
  const last = page.entries[page.entries.length - 1]
  if (page.entries.length === 0) return <Blank data-audit-empty>{t("manage:audit.empty")}</Blank>
  return <div className="flex flex-col gap-4" data-audit>
    <p className="type-footnote text-muted-foreground">{t("manage:audit.hint")}</p>
    <ActivityList items={items} whos={WHOS()} dayName={dayOf}
      labels={{ all: t("manage:audit.all"), search: t("manage:audit.search"), what: t("manage:audit.whatHappened"), why: t("manage:audit.whyCould"), noMatch: t("manage:audit.noMatch"), noMatchText: page.more ? t("manage:audit.noMatchMore") : t("manage:audit.noMatchText"), showAll: t("manage:audit.showAll"), steps: t("manage:audit.steps"), filters: t("manage:audit.filters") }}
 />
    {err && <Notice tone="destructive">{t("manage:audit.failed", { error: err })}</Notice>}
    {page.more && last && <Button size="sm" variant="outline" className="self-start" disabled={busy} onClick={() => void load(last.id)} data-audit-more>{busy ? t("manage:audit.loading") : t("manage:audit.more")}</Button>}
  </div>
}
