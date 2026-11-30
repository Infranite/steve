/* Bot Team configuration and per-Bot execution grants, scoped to the workspace they were loaded in. */
import { useId, useState, type ReactNode } from "react"
import { ArrowDownIcon, ArrowUpIcon, PlusIcon, RefreshCwIcon } from "lucide-react"
import { cn } from "cn"
import { type ModuleScope, type RItemDetail } from "@/api"
import { botDispatchApi, type BotTeam, type CandidateNode as Candidate, type DispatchNodeList, type ItemDispatch, type NodeList, type TeamList, type TeamMember } from "@/api/bot-dispatch"
import { modelsApi } from "@/api/models"
import { useHubQuery } from "@/data/use-hub-query"
import type { BotProposal, DispatchEvent, DispatchNodeSummary, JoinableBotCandidate, PlacementBlocked, PlacementExplanation, PlacementRejection } from "@/gen"
import { decisionView } from "@/data/sync"
import { hubBase } from "@/hub"
import { useT } from "@/i18n"
import { botName, decideCards, refresh, setSetting, st, type Wait } from "@/store"
import { Badge } from "@/components/affect/badge-clean"
import { Checkbox } from "@/components/affect/checkbox-clean"
import { Select, type SelectOption } from "@/components/affect/select-clean"
import { Textarea } from "@/components/ui/textarea"
import { TextField } from "@/components/affect/text-field-clean"
import { Button } from "@/components/ui/button"
import { SetSelect } from "@/settings-controls"
import { Card, Section } from "@/ui"

/** The Team choice that asks for no Team, even where the workspace has a default one. */
export const NO_TEAM = "none"
export type { TeamMember, BotTeam, ItemDispatch }
const msg = (e: unknown) => e instanceof Error ? e.message : String(e)
const activeScope = (): ModuleScope => ({ workspace: st.workspace?.id ?? "", hub: hubBase() })
const reasonLabel = (t: ReturnType<typeof useT>, reason: string) => t(`manage:dispatch.reason.${reason}`, { defaultValue: t("manage:dispatch.reason.bind_failed") })

export function formatDispatchTimeline(raw: string, t: ReturnType<typeof useT>): string {
  try {
    const ev = JSON.parse(raw) as DispatchEvent
    switch (ev.code) {
      case "queued":
        return t("manage:dispatch.timeline.queued")
      case "selected":
        return ev.why
          ? t("manage:dispatch.timeline.selectedWhy", { bot: botName(ev.bot), why: ev.why })
          : t("manage:dispatch.timeline.selected", { bot: botName(ev.bot) })
      case "no_candidates":
        return ev.why
          ? t("manage:dispatch.timeline.noCandidatesWhy", { why: ev.why })
          : t("manage:dispatch.timeline.noCandidates")
      case "coordinator_deferred":
        return t("manage:dispatch.timeline.coordinatorDeferred", { bot: botName(ev.bot) })
      case "invalid_choice":
        return t("manage:dispatch.timeline.invalidChoice", {
          bot: botName(ev.bot),
          reason: reasonLabel(t, ev.reason),
        })
      case "failed": {
        const error = t(`manage:dispatch.errors.${ev.error}`, { defaultValue: ev.error })
        return ev.detail
          ? t("manage:dispatch.timeline.failedDetail", { error, detail: ev.detail })
          : t("manage:dispatch.timeline.failed", { error })
      }
      case "retry_assigned":
        return t("manage:dispatch.timeline.retryAssigned", { bot: botName(ev.bot) })
      case "retry_queued":
        return t("manage:dispatch.timeline.retryQueued")
    }
  } catch {
    // Fall back to raw text for non-JSON legacy timeline rows.
  }
  return raw
}

const DISPATCH_NODES_POLL_MS = 15000
const AUTO_NODE = "__auto__"
const NODE_MENU_MIN_WIDTH = 220

export function useDispatchNodes() {
  const scope = activeScope()
  return useHubQuery<DispatchNodeList>(
    ["dispatch-nodes", scope.workspace, scope.hub],
    (signal) => botDispatchApi.dispatchNodes(scope, signal),
    { pollMs: DISPATCH_NODES_POLL_MS },
  )
}

const summaryNodeLabel = (t: ReturnType<typeof useT>, n: DispatchNodeSummary) =>
  n.name || (n.local || n.id === "local" ? t("manage:dispatch.local") : n.id)

export function NodeTargetPicker({
  node,
  tags,
  onChange,
  nodes,
  availableTags,
  stickyTags,
  disabled,
  compact,
  testId,
}: {
  node: string | null
  tags: string[]
  onChange: (next: { node: string | null; tags: string[] }) => void
  nodes: DispatchNodeSummary[]
  availableTags: string[]
  stickyTags?: string[]
  disabled?: boolean
  compact?: boolean
  testId?: string
}) {
  const t = useT()
  const selectedValue = node ?? AUTO_NODE
  const mergedTags = [...new Set([...availableTags, ...(stickyTags ?? []), ...tags])].sort()
  const showSelect = nodes.length > 1 || node !== null
  const showTags = node === null && mergedTags.length > 0
  if (!showSelect && !showTags) return null
  const options: SelectOption[] = [
    {
      value: AUTO_NODE,
      label: t("manage:dispatch.nodeAuto"),
      description: t("manage:dispatch.nodeAutoHint"),
    },
    ...nodes.map((n) => {
      const status = n.online ? t("manage:dispatch.nodeOnline") : t("manage:dispatch.nodeOffline")
      const load = t("manage:dispatch.nodeSessions", { active: n.active_sessions, max: n.max_sessions })
      const tagText = n.tags.length ? n.tags.map((tag) => `#${tag}`).join(" ") : undefined
      return {
        value: n.id,
        label: summaryNodeLabel(t, n),
        description: [status, load, tagText].filter(Boolean).join(" · "),
      }
    }),
    ...(node && !nodes.some((n) => n.id === node)
      ? [{ value: node, label: node === "local" ? t("manage:dispatch.local") : node }]
      : []),
  ]
  const toggleTag = (tag: string) => {
    const has = tags.includes(tag)
    const nextTags = has ? tags.filter((x) => x !== tag) : [...tags, tag]
    onChange({ node: null, tags: nextTags })
  }
  return (
    <div className="flex min-w-0 max-w-full flex-col gap-1.5" data-node-picker={testId}>
      {showSelect && (
        <Select
          size={compact ? "sm" : "md"}
          value={selectedValue}
          options={options}
          onChange={(v) => onChange(v === AUTO_NODE ? { node: null, tags } : { node: v, tags })}
          disabled={disabled}
          aria-label={t("manage:dispatch.chooseNode")}
          align="start"
          listMinWidth={NODE_MENU_MIN_WIDTH}
          className="min-w-0 max-w-full"
          triggerClassName="max-w-full"
          data-offer-node={testId}
        />
      )}
      {showTags && (
        <div className="flex flex-wrap items-center gap-1" role="group" aria-label={t("manage:dispatch.nodeTags")}>
          {mergedTags.map((tag) => {
            const active = tags.includes(tag)
            return (
              <button
                key={tag}
                type="button"
                disabled={disabled}
                aria-pressed={active}
                data-node-tag-chip={tag}
                onClick={() => toggleTag(tag)}
                className={cn(
                  "inline-flex items-center rounded-full border px-2 py-0.5 type-footnote transition-colors",
                  active
                    ? "border-primary/40 bg-primary/10 text-foreground font-medium"
                    : "border-border/70 bg-muted/40 text-muted-foreground hover:text-foreground",
                  disabled && "opacity-50 pointer-events-none",
                )}
              >
                #{tag}
              </button>
            )
          })}
        </div>
      )}
    </div>
  )
}

export function useBotTeams() {
  const scope = activeScope()
  const q = useHubQuery<TeamList>(["bot-teams", scope.workspace, scope.hub], (signal) => botDispatchApi.teams(scope, signal))
  return { ...q, scope }
}
const nodeLabel = (t: ReturnType<typeof useT>, n: Candidate) => n.name || (n.id === "local" ? t("manage:dispatch.local") : n.id)

export function ExecutionNodes({ bot }: { bot: string }) {
  const scope = activeScope()
  const load = useHubQuery<NodeList>(["bot-execution-nodes", bot, scope.workspace, scope.hub], (signal) => botDispatchApi.executionNodes(bot, scope, signal), { pollMs: 12000 })
  const { data: nodeSummary } = useDispatchNodes()
  const t = useT()
  const [draft, setDraft] = useState<string[]>()
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")
  const [saved, setSaved] = useState(false)
  const value = load.data
  if (!value) return load.error ? <p role="alert">{load.error.message}</p> : null
  const ids = draft ?? value.bindings
  const list = value.candidates
  // Prefer the ordered selected list, then the unbound candidates in report order.
  const ordered = [...ids.flatMap(id => list.filter(n => n.id === id)), ...list.filter(n => !ids.includes(n.id))]
  const move = (id: string, by: number) => {
    const next = [...ids], at = next.indexOf(id), to = at + by
    if (at < 0 || to < 0 || to >= next.length) return
    next.splice(at, 1); next.splice(to, 0, id); setDraft(next); setSaved(false)
  }
  const change = (next: typeof draft) => { setDraft(next); setSaved(false) }
  const save = async () => {
    if (draft === undefined) return
    setBusy(true); setErr(""); setSaved(false)
    try {
      await botDispatchApi.setExecutionNodes(bot, draft, scope)
      setDraft(undefined); void load.reload(); setSaved(true)
    } catch (e) { setErr(msg(e)) } finally { setBusy(false) }
  }
  const refresh = async () => {
    setBusy(true); setErr("")
    try { await modelsApi.refreshCatalog(scope); void load.reload() }
    catch (e) { setErr(msg(e)) } finally { setBusy(false) }
  }
  return <Section label={t("manage:dispatch.executionNodes")} right={<Button size="xs" variant="ghost" disabled={busy} onClick={() => void refresh()} aria-label={t("manage:dispatch.refresh")}><RefreshCwIcon /></Button>}>
    <Card className="flex flex-col gap-3 p-4" data-execution-nodes>
      <p className="type-footnote text-muted-foreground">{t("manage:dispatch.probeHint")}</p>
      <p className="type-footnote text-muted-foreground">{t("manage:dispatch.nodesHint")}</p>
      {value.unavailable_bindings > 0 && <p className="type-footnote text-attention">{t("manage:dispatch.hiddenBindings")}</p>}
      <ul className="flex flex-col gap-2">
        {ordered.map(n => {
          const at = ids.indexOf(n.id), name = nodeLabel(t, n)
          const summaryTags = nodeSummary?.nodes.find(x => x.id === n.id)?.tags ?? []
          return <li key={n.id} data-execution-node={n.id} className="flex flex-wrap items-center gap-2 border-t pt-2">
            <div className="min-w-0 flex-1 basis-40">
              <Checkbox checked={at >= 0} disabled={!value.editable || busy || at < 0 && n.state !== "candidate"}
                label={name} data-bind-node={n.id} onChange={e => change(e.currentTarget.checked ? [...ids, n.id] : ids.filter(id => id !== n.id))} />
            </div>
            <Badge tone={n.state === "candidate" ? "success" : n.state === "pending" ? "warning" : "neutral"}>{t(`manage:dispatch.${n.state}`)}</Badge>
            {at >= 0 && <Badge tone="info">{t("manage:dispatch.tieBreakOrder", { n: at + 1 })}</Badge>}
            {summaryTags.map(tag => <Badge key={tag} tone="neutral">#{tag}</Badge>)}
            {value.editable && at >= 0 && <div className="flex gap-1">
              <Button size="icon-xs" variant="ghost" disabled={busy || at === 0} onClick={() => move(n.id, -1)} aria-label={t("manage:dispatch.moveUp", { name })}><ArrowUpIcon /></Button>
              <Button size="icon-xs" variant="ghost" disabled={busy || at === ids.length - 1} onClick={() => move(n.id, 1)} aria-label={t("manage:dispatch.moveDown", { name })}><ArrowDownIcon /></Button>
            </div>}
            <p className="basis-full type-footnote text-muted-foreground">{[n.reason && reasonLabel(t, n.reason), n.checked_at && t("manage:dispatch.checked", { at: new Date(n.checked_at).toLocaleString() })].filter(Boolean).join(" · ")}</p>
          </li>
        })}
      </ul>
      {err && <p role="alert" className="type-footnote text-destructive">{err}</p>}
      {saved && <p role="status" className="type-footnote text-muted-foreground">{t("manage:dispatch.saved")}</p>}
      {value.editable && <div><Button size="sm" data-save-execution-nodes disabled={busy || draft === undefined} onClick={() => void save()}>{t("manage:dispatch.saveBindings")}</Button></div>}
    </Card>
  </Section>
}

function TeamNodeRange({ bot, nodes, update, disabled }: { bot: string; nodes: string[] | null; update: (ids: string[] | null) => void; disabled: boolean }) {
  const t = useT()
  const scope = activeScope()
  const { data: value, error } = useHubQuery<NodeList>(["bot-execution-nodes", bot, scope.workspace, scope.hub], (signal) => botDispatchApi.executionNodes(bot, scope, signal))
  const bound = value?.bindings ?? []
  const ids = [...new Set([...bound, ...(nodes ?? [])])]
  return <div className="flex flex-col gap-2 pl-2">
    <Checkbox checked={nodes === null} disabled={disabled} label={t("manage:dispatch.allBound")}
      onChange={e => update(e.currentTarget.checked ? null : [])} />
    {nodes !== null && ids.map(id => {
      const n = value?.candidates.find(n => n.id === id)
      return <Checkbox key={id} checked={nodes.includes(id)} disabled={disabled || !bound.includes(id) && !nodes.includes(id)}
        label={n ? nodeLabel(t, n) : t("manage:dispatch.unavailable")}
        data-team-node={id} onChange={e => update(e.currentTarget.checked ? [...nodes, id] : nodes.filter(n => n !== id))} />
    })}
    {value && !bound.length && <p className="type-footnote text-muted-foreground">{t("manage:dispatch.reason.no_bindings")}</p>}
    {error && <p role="alert" className="type-footnote text-destructive">{error.message}</p>}
  </div>
}

function TeamEditor({ team, scope, onSaved, onCancel }: { team?: BotTeam; scope: ModuleScope; onSaved: (id: string) => void; onCancel: () => void }) {
  const t = useT()
  const id = useId()
  const [name, setName] = useState(team?.name ?? "")
  const [members, setMembers] = useState<TeamMember[]>(team?.members ?? [])
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState("")
  const bots = [...new Set([...Object.keys(st.bots).filter(k => !st.bots[k].main), ...members.map(m => m.bot).filter(k => !st.bots[k]?.main)])]
  const save = async () => {
    setBusy(true); setError("")
    try {
      const created = await botDispatchApi.saveTeam(team?.id, { name: name.trim(), members }, scope)
      onSaved(created.id)
    } catch (e) { setError(msg(e)) } finally { setBusy(false) }
  }
  return <Card className="flex flex-col gap-3 p-4" data-team-editor>
    <p className="type-footnote text-muted-foreground">{t("manage:dispatch.coordinatorNote")}</p>
    <label htmlFor={id} className="type-label">{t("manage:dispatch.teamName")}</label>
    <TextField id={id} value={name} maxLength={80} onChange={e => setName(e.currentTarget.value)} disabled={busy} />
    {bots.map(k => {
      const member = members.find(m => m.bot === k)
      return <div key={k} className="flex flex-col gap-2 border-t pt-2">
        <Checkbox label={botName(k)} data-team-bot={k} checked={!!member} disabled={busy}
          onChange={e => setMembers(e.currentTarget.checked ? [...members, { bot: k, nodes: null }] : members.filter(m => m.bot !== k))} />
        {member && <TeamNodeRange bot={k} nodes={member.nodes} disabled={busy} update={nodes => setMembers(members.map(m => m.bot === k ? { bot: k, nodes } : m))} />}
      </div>
    })}
    {error && <p role="alert" className="type-footnote text-destructive">{error}</p>}
    <div className="flex flex-wrap gap-2">
      <Button size="sm" disabled={busy || !name.trim() || !members.length} data-save-team onClick={() => void save()}>{t("common:action.save")}</Button>
      <Button size="sm" variant="ghost" disabled={busy} onClick={onCancel}>{t("common:action.cancel")}</Button>
    </div>
  </Card>
}

/** Share this load with the Bot cards so a Team edit updates both views together. */
export function TeamsSection({ load }: { load: ReturnType<typeof useBotTeams> }) {
  const t = useT()
  const value = load.data
  const [edit, setEdit] = useState<string | null>(null)
  const [busy, setBusy] = useState(false), [error, setError] = useState("")
  if (!value) return load.error ? <p role="alert">{load.error.message}</p> : null
  const setDefault = async (team: string) => {
    setBusy(true); setError("")
    try { await botDispatchApi.setDefaultTeam(team, load.scope); void load.reload() }
    catch (e) { setError(msg(e)) } finally { setBusy(false) }
  }
  const current = value.teams.find(o => o.id === edit)
  const mainBot = Object.values(st.bots).find(b => b.main)
  const noExecutor = st.cfg.noExecutor === "steve" ? "steve" : "ask"
  return <Section label={t("manage:dispatch.teams")} note={t("manage:dispatch.teamHint")}
    right={value.editable && <Button size="xs" variant="outline" data-new-team onClick={() => setEdit("")}><PlusIcon />{t("manage:dispatch.newTeam")}</Button>}>
    <Card className="flex flex-col gap-3 p-4">
      {mainBot && <div className="flex flex-wrap items-center gap-2" data-team-coordinator>
        <span className="type-callout font-medium">{mainBot.n}</span>
        <Badge tone="info">{t("manage:dispatch.coordinator")}</Badge>
        <span className="basis-full type-footnote text-muted-foreground">{t("manage:dispatch.coordinatorNote")}</span>
      </div>}
      <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-2">
        <span className="type-label">{t("manage:dispatch.defaultTeam")}</span>
        <SetSelect testId="default-team" label={t("manage:dispatch.defaultTeam")} value={value.default ?? NO_TEAM} disabled={busy || !value.editable}
          options={[{ v: NO_TEAM, l: t("manage:dispatch.noTeam") }, ...value.teams.map(v => ({ v: v.id, l: v.name }))]}
          onChange={v => void setDefault(v)} />
      </div>
      <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-2" data-no-executor-policy>
        <div className="min-w-0 flex-1 basis-48">
          <div className="type-label">{t("manage:items.noExecutor")}</div>
          <p className="type-footnote text-muted-foreground">{t("manage:items.noExecutorSub")}</p>
        </div>
        <SetSelect testId="no-executor-policy" label={t("manage:items.noExecutor")} value={noExecutor} disabled={busy || !value.editable}
          options={[{ v: "ask", l: t("manage:items.noExecutorAsk") }, { v: "steve", l: t("manage:items.noExecutorSteve") }]}
          onChange={v => void setSetting({ noExecutor: v })} />
      </div>
      {value.teams.map(team => <div key={team.id} className="flex flex-wrap items-center gap-2 border-t pt-2">
        <span className="type-callout font-medium">{team.name}</span>
        <span className="min-w-0 flex-1 basis-24 type-footnote text-muted-foreground">{team.members.map(m => botName(m.bot)).join(" · ")}</span>
        {value.editable && <Button size="xs" variant="ghost" data-edit-team={team.id} onClick={() => setEdit(team.id)}>{t("common:action.edit")}</Button>}
      </div>)}
      {error && <p role="alert" className="type-footnote text-destructive">{error}</p>}
    </Card>
    {edit !== null && (edit === "" || current) && <TeamEditor key={edit} team={current} scope={load.scope}
      onSaved={() => { setEdit(null); load.reload() }} onCancel={() => setEdit(null)} />}
  </Section>
}

export function PlacementWhy({ value, detail = false }: { value: PlacementExplanation; detail?: boolean }) {
  const t = useT()
  const skipped = [...new Set(value.rejected.map(b => b.reason))]
  if (value.reason === "coordinator_deferred") {
    const because = [
      value.fallback && reasonLabel(t, value.fallback),
      value.deferred_by && t(`manage:dispatch.deferredBy.${value.deferred_by}`),
    ].filter(Boolean).join(" · ") || t("manage:dispatch.reason.no_candidates")
    const perBot = value.rejected.map(b => b.bot ? `${botName(b.bot)}: ${reasonLabel(t, b.reason)}` : reasonLabel(t, b.reason))
    return <div className="min-w-0 break-words type-footnote text-muted-foreground" data-dispatch-reason={value.reason} data-deferred-by={value.deferred_by ?? undefined}>
      <p>{t("manage:dispatch.coordinatorBecause", { reason: because })}</p>
      {detail && perBot.length > 0 && <p>{t("manage:dispatch.skipped", { reasons: perBot.join(" · ") })}</p>}
    </div>
  }
  return <div className="min-w-0 break-words type-footnote text-muted-foreground" data-dispatch-reason={value.reason}>
    <p>{t(`manage:dispatch.selection.${value.reason}`)}{value.why && <> · {value.why}</>}
      {value.fallback && <> · {reasonLabel(t, value.fallback)}</>}</p>
    {detail && skipped.length > 0 && <p>{t("manage:dispatch.skipped", { reasons: skipped.map(r => reasonLabel(t, r)).join(" · ") })}</p>}
  </div>
}

export function noExecutorWaitForItem(itemId: string, openDecs: ReturnType<typeof import("@/data/sync").openDecisions>, itemWaits: Wait[] = []): Wait | undefined {
  const own = itemWaits[0]
  if (own) return own
  for (const dec of Object.values(openDecs)) {
    if (dec.subject_type !== "no_executor") continue
    const dv = decisionView(dec.id)
    if (!(dv?.question.kind === "key" && dv.question.template.code === "no_executor")) continue
    if (!dv.question.template.items.some((it) => it.id === itemId)) continue
    return decideCards([dec])[0]?.w
  }
  return undefined
}

function PermModeField({
  testId,
  modes,
  value,
  recommended,
  disabled,
  onChange,
}: {
  testId: string
  modes: string[]
  value: string
  recommended?: string
  disabled: boolean
  onChange: (v: string) => void
}) {
  const t = useT()
  if (modes.length <= 1) return null
  return <div className="flex flex-col gap-1">
    <div className="flex flex-wrap items-center gap-2">
      <SetSelect
        testId={testId}
        label={t("manage:dispatch.noExecutorCard.permLabel")}
        value={value}
        disabled={disabled}
        onChange={onChange}
        options={modes.map(m => ({
          v: m,
          l: m === "plan" ? t("manage:dispatch.noExecutorCard.permPlan") : t("manage:dispatch.noExecutorCard.permAsk"),
        }))}
      />
    </div>
    {recommended === "plan" && <p className="type-footnote text-muted-foreground" data-no-executor-perm-hint>
      {t("manage:dispatch.noExecutorCard.readonlyPermHint")}
    </p>}
  </div>
}

export function NoExecutorDecisionBody({ w, act, busy, head, foot }: {
  w: Wait
  act: (choice: string, text?: string) => Promise<void>
  busy: boolean
  head: (title: ReactNode) => ReactNode
  foot: (c: ReactNode) => ReactNode
}) {
  const t = useT()
  const view = decisionView(w.decision)
  const prompt = view?.question.kind === "key" && view.question.template.code === "no_executor"
    ? view.question.template
    : undefined
  const enabledBots = Object.keys(st.bots).filter(k => st.bots[k].on)
  const [picked, setPicked] = useState(() => enabledBots.find(k => !st.bots[k].main) ?? enabledBots[0] ?? "")
  const effectiveBot = enabledBots.includes(picked) ? picked : (enabledBots[0] ?? "")
  const joinableBots: JoinableBotCandidate[] = prompt?.joinable_bots ?? []
  const [pickedJoin, setPickedJoin] = useState(() => joinableBots[0]?.id ?? "")
  const effectiveJoinBot = joinableBots.some(b => b.id === pickedJoin) ? pickedJoin : (joinableBots[0]?.id ?? "")
  const proposal = prompt?.proposal
  const supportedModes = proposal?.supported_perm_modes?.length ? proposal.supported_perm_modes : (proposal?.perm_mode ? [proposal.perm_mode] : ["ask"])
  const defaultPerm = proposal?.perm_mode ?? "ask"
  const [permMode, setPermMode] = useState(defaultPerm)
  const effectivePerm = supportedModes.includes(permMode) ? permMode : defaultPerm
  const targetNodeLabel = prompt?.target_node_name ?? (prompt?.target_node === "local" ? t("manage:dispatch.local") : prompt?.target_node)
  const proposalNodeLabel = proposal ? (proposal.node_name ?? (proposal.node === "local" ? t("manage:dispatch.local") : proposal.node)) : undefined
  const showAssignSection = !prompt?.target_node || enabledBots.some(k => !st.bots[k].main)
  return <>
    {head(w.q)}
    <div className="flex flex-col gap-3 px-4 pb-3" data-no-executor-card>
      {(prompt?.team || targetNodeLabel) && <div className="flex flex-wrap items-center gap-2 type-footnote text-muted-foreground">
        {prompt?.team && <Badge>{prompt.team.name}</Badge>}
        {targetNodeLabel && <Badge data-no-executor-target-node>{t("manage:dispatch.noExecutorCard.targetNode", { node: targetNodeLabel })}</Badge>}
      </div>}
      {prompt && prompt.items.length > 0 && <div className="flex flex-col gap-1">
        <div className="type-footnote font-medium text-foreground/80">{t("manage:dispatch.noExecutorCard.waitingItems")}</div>
        <ul className="flex flex-col gap-1" data-no-executor-items>
          {prompt.items.map(it => <li key={it.id} className="type-footnote">
            <a href={`#/items/${it.id}`} className="hover:underline"><span className="font-mono tabular-nums">{it.id}</span> {it.title}</a>
          </li>)}
        </ul>
      </div>}
      {prompt && <div className="rounded-lg bg-muted/60 p-3 type-footnote" data-no-executor-reasons>
        <div className="mb-1 font-medium text-foreground/80">{t("manage:dispatch.noExecutorCard.rejected")}</div>
        {prompt.rejected.length > 0
          ? <ul className="flex flex-col gap-1 text-muted-foreground">
              {prompt.rejected.map((b, idx) => <li key={`${b.bot ?? ""}:${b.reason}:${idx}`}>
                {b.bot ? `${botName(b.bot)}: ` : ""}{reasonLabel(t, b.reason)}
              </li>)}
            </ul>
          : <p className="text-muted-foreground">{reasonLabel(t, prompt.reason)}</p>}
      </div>}
      {joinableBots.length > 0 && w.options.includes("join_bot") && <div className="flex flex-col gap-2 rounded-lg border p-3" data-no-executor-join-section>
        <div className="type-footnote font-medium text-foreground/80">{t("manage:dispatch.noExecutorCard.joinLabel")}</div>
        <div className="flex flex-wrap items-center gap-2">
          <SetSelect
            testId="no-executor-join-bot"
            label={t("manage:dispatch.noExecutorCard.pickJoinBot")}
            value={effectiveJoinBot}
            disabled={busy}
            onChange={setPickedJoin}
            options={joinableBots.map(b => ({
              v: b.id,
              l: [b.name, b.harness, b.workspaces?.length ? b.workspaces.join(", ") : undefined].filter(Boolean).join(" · "),
            }))}
          />
          <Button size="sm" disabled={busy || !effectiveJoinBot} data-no-executor-join onClick={() => void act("join_bot", effectiveJoinBot)}>
            {t("manage:dispatch.noExecutorCard.joinAction")}
          </Button>
        </div>
      </div>}
      {showAssignSection && <div className="flex flex-col gap-2 border-t pt-3">
        <div className="type-footnote font-medium text-foreground/80">{t("manage:dispatch.noExecutorCard.assignLabel")}</div>
        {enabledBots.length > 0 ? <div className="flex flex-wrap items-center gap-2">
          <SetSelect testId="no-executor-bot" label={t("manage:dispatch.noExecutorCard.pickBot")} value={effectiveBot} disabled={busy} onChange={setPicked}
            options={enabledBots.map(k => ({ v: k, l: st.bots[k].main ? `${botName(k)} · ${t("manage:dispatch.coordinator")}` : botName(k) }))} />
          <Button size="sm" disabled={busy || !effectiveBot} data-no-executor-assign onClick={() => void act("assign_bot", effectiveBot)}>
            {t("manage:dispatch.noExecutorCard.assignAction")}
          </Button>
        </div> : <p className="type-footnote text-muted-foreground">{t("manage:dispatch.noExecutorCard.noAvailableBots")}</p>}
      </div>}
      {proposal && w.options.includes("confirm_proposal") && <div className="flex flex-col gap-2 rounded-lg border p-3" data-no-executor-proposal>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="type-footnote font-medium">{t("manage:dispatch.proposal.title")} · {proposal.name}</span>
          <Button size="sm" variant="secondary" disabled={busy} data-no-executor-confirm onClick={() => void act("confirm_proposal", JSON.stringify({
            expected_revision: proposal.revision,
            name: proposal.name,
            role: proposal.role,
            specialties: proposal.specialties,
            harness: proposal.harness,
            model: proposal.model,
            perm_mode: effectivePerm,
          }))}>{t("manage:dispatch.noExecutorCard.proposalAction")}</Button>
        </div>
        <PermModeField
          testId="no-executor-proposal-perm"
          modes={supportedModes}
          value={effectivePerm}
          recommended={proposal.recommended_perm_mode}
          disabled={busy}
          onChange={setPermMode}
        />
        <p className="type-footnote text-muted-foreground">
          {[proposal.role, proposalNodeLabel && t("manage:dispatch.proposal.node", { node: proposalNodeLabel }), proposal.team && t("manage:dispatch.proposal.team", { team: proposal.team.name })].filter(Boolean).join(" · ")}
        </p>
      </div>}
      <p className="type-footnote text-muted-foreground">{t("manage:dispatch.noExecutorCard.laterHint")}</p>
    </div>
    {foot(<div className="flex flex-wrap gap-2">
      {w.options.includes("retry_dispatch") && <Button size="sm" variant="secondary" disabled={busy} data-no-executor-retry onClick={() => void act("retry_dispatch")}>{t("manage:dispatch.noExecutorCard.retryDispatch")}</Button>}
      <Button size="sm" variant="outline" disabled={busy} data-no-executor-later onClick={() => void act("later")}>{t("manage:dispatch.noExecutorCard.later")}</Button>
    </div>)}
  </>
}

export function DispatchDetails({ dispatch, placement, unassigned }: { dispatch?: RItemDetail["dispatch"]; placement?: PlacementExplanation; unassigned?: boolean }) {
  const t = useT()
  const team = dispatch?.team, blocked = unassigned && dispatch?.blocked
  if (!team && !placement && !blocked) return null
  return <div className="flex flex-col gap-1 type-footnote text-muted-foreground" data-item-dispatch>
    <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
      {team && <><Badge>{team.name}</Badge><span>{t(`manage:dispatch.source.${team.source}`)}</span></>}
      {placement && <span>{botName(placement.bot)}</span>}
    </div>
    {placement && <PlacementWhy value={placement} detail />}
    {blocked && <BlockedPlacement blocked={blocked} />}
  </div>
}

export function BlockedPlacement({ blocked }: { blocked: PlacementBlocked }) {
  const t = useT()
  const reasons = [...new Set(blocked.rejected.map(b => b.reason))].filter(reason => reason !== blocked.reason)
  const botSetup: PlacementRejection[] = ["bot", "excluded", "no_bindings", "no_candidates", "outside_team", "unauthorized"]
  const deviceSetup: PlacementRejection[] = ["offline", "harness", "model", "permission", "signin", "session_probe", "pending", "effort", "tag"]
  const fix = botSetup.includes(blocked.reason) ? "bots" : deviceSetup.includes(blocked.reason) ? "devices" : undefined
  return <div role="alert" className="rounded-lg bg-muted p-3 type-footnote" data-placement-blocked={blocked.reason}>
    <p>{reasonLabel(t, blocked.reason)}</p>
    {reasons.map(reason => <p key={reason} className="text-muted-foreground">{reasonLabel(t, reason)}</p>)}
    {fix && <a href={`#/${fix}`} className="type-footnote underline">{t(`manage:dispatch.recover.${fix}`)}</a>}
  </div>
}

export function BotProposalCard({ proposal, onClose }: { proposal: BotProposal; onClose: () => void }) {
  const t = useT()
  const [name, setName] = useState(proposal.name), [role, setRole] = useState(proposal.role)
  const [tags, setTags] = useState(proposal.specialties.join("\n"))
  const [harness, setHarness] = useState(proposal.harness), [model, setModel] = useState(proposal.model ?? "")
  const supportedModes = proposal.supported_perm_modes?.length ? proposal.supported_perm_modes : (proposal.perm_mode ? [proposal.perm_mode] : ["ask"])
  const defaultPerm = proposal.perm_mode ?? "ask"
  const [permMode, setPermMode] = useState(defaultPerm)
  const effectivePerm = supportedModes.includes(permMode) ? permMode : defaultPerm
  const nodeLabel = proposal.node_name ?? (proposal.node === "local" ? t("manage:dispatch.local") : proposal.node)
  const [busy, setBusy] = useState(false), [error, setError] = useState<string>()
  const [scope] = useState(activeScope)
  const specialties = tags.split("\n").map(tag => tag.trim()).filter(Boolean)
  const valid = name.trim() && harness.trim() && specialties.length <= 12 && specialties.every(tag => tag.length <= 48)
  async function confirm() {
    setBusy(true)
    setError(undefined)
    try {
      await botDispatchApi.confirmProposal(proposal.id, {
        expected_revision: proposal.revision, name: name.trim(), role, specialties,
        harness: harness.trim(), model: model.trim() || null, perm_mode: effectivePerm,
      }, scope)
      await refresh()
      onClose()
    } catch (e) {
      setError(msg(e))
    } finally {
      setBusy(false)
    }
  }
  return <Card className="flex flex-col gap-3 p-4" data-bot-proposal>
    <h3 className="type-label">{t("manage:dispatch.proposal.title")}</h3>
    <TextField aria-label={t("manage:form.name")} value={name} maxLength={40} onChange={e => setName(e.target.value)} />
    <TextField aria-label={t("manage:form.role")} value={role} maxLength={200} onChange={e => setRole(e.target.value)} />
    <Textarea aria-label={t("manage:form.specialties")} value={tags} onChange={e => setTags(e.target.value)} />
    <div className="grid grid-cols-2 gap-3">
      <TextField aria-label="Harness" value={harness} maxLength={80} onChange={e => setHarness(e.target.value)} />
      <TextField aria-label={t("manage:form.model")} value={model} maxLength={256} onChange={e => setModel(e.target.value)} />
    </div>
    <PermModeField
      testId="bot-proposal-perm"
      modes={supportedModes}
      value={effectivePerm}
      recommended={proposal.recommended_perm_mode}
      disabled={busy}
      onChange={setPermMode}
    />
    <p className="type-footnote text-muted-foreground">{t("manage:dispatch.proposal.node", { node: nodeLabel })}</p>
    <p className="type-footnote text-muted-foreground">{t("manage:dispatch.proposal.team", { team: proposal.team?.name ?? t("manage:dispatch.noTeam") })}</p>
    {error && <p role="alert" className="type-footnote text-destructive">{error}</p>}
    <div className="flex flex-wrap gap-2">
      <Button size="sm" disabled={busy || !valid} onClick={() => void confirm()}>{t("manage:dispatch.proposal.confirm")}</Button>
      <Button size="sm" variant="ghost" disabled={busy} onClick={onClose}>{t("common:action.cancel")}</Button>
    </div>
  </Card>
}
