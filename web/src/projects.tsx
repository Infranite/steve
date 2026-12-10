import { getItems, useDeviceInventory, useHubEvents, useShellStore } from "@/store"
import { excludeFoldedDigestChildren } from "@/items-hierarchy"
import { useViewKinds } from "@/data/sync"
/* 工作空间与项目：工作空间是数据边界，切换后所有页面只显示这个空间的内容；一个项目可绑定到本机或远端多台 Node */
import { api, type CloneProgress, type RNode, type RProject } from "@/api"
import { capsApi } from "@/api/caps"
import { kb, type ProjectProposal } from "@/api/knowledge"
import { useDispatchNodes } from "@/bot-dispatch"
import { Button as AffectButton } from "@/components/affect/button-clean"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { TagInput } from "@/components/affect/tag-input-clean"
import { Select as AffectSelect } from "@/components/affect/select-clean"
import { TextField as AffectTextField } from "@/components/affect/text-field-clean"
import type { PreMergeCheckRule, ProjectNodeBindingsResponse } from "@/gen"
import { stats, statsSeed } from "@/api/stats"
import type { GhOverview } from "@/api/github"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import { AskSteve } from "@/config-ui"
import { nameOf, projectNodes } from "@/dir-browse"
import { GitHubLine, Health, projectRepo, useProjectGitHub } from "@/github/index"
import { itemDisplayStatus } from "@/store"
import { useHubQuery, type HubQuery } from "@/data/use-hub-query"
import { errMsg } from "@/knowledge/fields"
import { MetaLink } from "@/knowledge/origin"
import {
  DirBrowser,
  ProjectBindingsBanner,
  ProjectNodesSection,
  ProjectNodesSummaryFact,
  useProjectNodes,
} from "@/project-nodes"
import {
  canCreateOnNode,
  hasHttpUrlUserinfo,
  nameFromRemoteUrl,
  NODES_LIST_HREF,
  nodeSelectableForCreate,
} from "@/project-nodes-model"
import { fmtMs, fmtN, fmtPct, fmtUsd } from "@/stats/format"
import { botName, closedSt, isWorkspaceOwner, kindOf, newWorkspace, patchProject, refresh, st, tm, toast, type Item } from "@/store"
import { Blank, BotName, Card, closeSheet, DiscChevron, DISC_TRIGGER, Empty, Fact, Figure, go, Group, Loading, Meta, openSheet, Page, Panel, Pill, Row, Section, Segmented } from "@/ui"
import { itemShowsPlan, ItemRowExport as ItemRow, Select } from "@/view-shared"
import { cn } from "cn"
import { ArchiveIcon, ChevronRightIcon, FolderGit2Icon, FolderIcon, PlusIcon, SparklesIcon } from "lucide-react"
import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { homeTilde } from "@/lib/path"
import { useT } from "@/i18n"

export const projectIcon = (kind: string) => (kind === "git" ? FolderGit2Icon : FolderIcon)

const MAX_PROJECT_ARTIFACT_PATHS = 32
const MAX_ARTIFACT_PATH_LEN = 128

function validateBuildArtifactPath(raw: string, t: ReturnType<typeof useT>): true | string {
  const s = raw.trim().replace(/\/+$/, "")
  if (!s || s.length > MAX_ARTIFACT_PATH_LEN) return t("pages:projects.artifactPathInvalid")
  if (s.startsWith("/") || s.includes("\\") || s.length >= 2 && s[1] === ":" || /[\u0000-\u001f\u007f]/.test(s)) {
    return t("pages:projects.artifactPathInvalid")
  }
  const parts = s.split("/")
  if (parts.some((seg) => !seg || seg === "." || seg === "..")) return t("pages:projects.artifactPathInvalid")
  if (parts.some((seg) => seg.toLowerCase() === ".git")) return t("pages:projects.artifactPathReserved")
  const first = parts[0].toLowerCase()
  if (first === "outputs" || first === ".steve") {
    return t("pages:projects.artifactPathReserved")
  }
  return true
}
export function NewWorkspaceDialog() {
  const t = useT()
  const [n, setN] = useState(""), [d, setD] = useState(""), [p, setP] = useState("")
  const prefix = p.trim().toUpperCase().replace(/[^A-Z]/g, "").slice(0, 6)
  return (
    <Dialog open onOpenChange={(o) => !o && closeSheet()}>
      <DialogContent className="gap-4 rounded-2xl sm:max-w-[480px]">
        <DialogHeader><DialogTitle className="type-headline">{t("pages:projects.newSpace")}</DialogTitle><DialogDescription className="type-callout">{t("pages:projects.newSpaceDesc")}</DialogDescription></DialogHeader>
        <FieldGroup className="gap-4">
          <Field><FieldLabel htmlFor="ws-n">{t("pages:projects.name")}</FieldLabel><Input id="ws-n" autoFocus className="rounded-lg" value={n} onChange={(e) => setN(e.target.value)} placeholder={t("pages:projects.spaceNamePh")} /></Field>
          <Field><FieldLabel htmlFor="ws-d">{t("pages:projects.desc")}</FieldLabel><Textarea id="ws-d" className="min-h-16 rounded-lg" value={d} onChange={(e) => setD(e.target.value)} placeholder={t("pages:projects.spaceDescPh")} /></Field>
          <Field><FieldLabel htmlFor="ws-p">{t("pages:projects.prefix")}</FieldLabel><Input id="ws-p" className="w-28 rounded-lg font-mono uppercase" value={p} onChange={(e) => setP(e.target.value)} placeholder="ST" maxLength={6} />
            <FieldDescription className="type-footnote">{t("pages:projects.prefixHint", { prefix: prefix || "ST" })}</FieldDescription></Field>
        </FieldGroup>
        <DialogFooter className="gap-2"><Button variant="outline" onClick={closeSheet}>{t("common:action.cancel")}</Button><Button disabled={!n.trim()} onClick={() => { closeSheet(); void newWorkspace(n.trim(), d.trim(), prefix || undefined) }} data-testid="ws-go">{t("pages:projects.createSwitch")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/* ── 项目 ── */
export function ProjectsView() {
  useShellStore()
  useViewKinds(["item", "session", "decision"])
  const t = useT()
  const devices = useDeviceInventory()
  const deviceLabel = (deviceId: string) =>
    devices.find((x) => x.id === deviceId || x.node_id === deviceId)?.name
    ?? (deviceId === "hub" || deviceId === "local" ? "Hub" : t("pages:projects.nodes.remoteFallbackLabel"))
  const ps = st.projects, running = (id: string) => excludeFoldedDigestChildren(getItems()).filter((i) => i.project === id && ["run", "wait", "block"].includes(itemDisplayStatus(i)) && !i.arch).length
  return (
    <Page title={t("pages:projects.title")} sub={t("pages:projects.sub", { space: st.workspace?.name })} max={720}
      actions={<Button size="sm" onClick={() => openSheet("newProject")} data-new-project><PlusIcon />{t("pages:projects.newProject")}</Button>}>
      {ps.length ? <Group>{ps.map((p) => { const I = projectIcon(p.kind); const loc = p.path ? homeTilde(p.path) : p.remote_url ?? ""; return (
        <Row key={p.id} icon={<span className="flex size-9 items-center justify-center rounded-lg bg-muted text-muted-foreground"><I className="size-4.5" strokeWidth={1.5} /></span>} onClick={() => go("#/projects/" + p.id)} data-project-row={p.name}
          title={<span className="type-body font-medium">{p.name}</span>}
          sub={<Meta>
            {loc && <span className="min-w-0 truncate font-mono">{loc}</span>}
            {p.path && p.device_id && p.device_id !== "hub" && <span>{t("pages:projects.onDevice", { device: deviceLabel(p.device_id) })}</span>}
            {!p.path && p.remote_url && <span>{t("pages:projects.portableLabel")}</span>}
            <span>{p.kind === "git" ? (p.worktree ? t("pages:projects.gitWorktree") : "git") : t("pages:projects.plainDir")}</span>
            {p.default_bot && <span>{t("pages:projects.defaultBotIs", { bot: botName(p.default_bot) })}</span>}
            <span>{t("pages:projects.running", { count: running(p.id) })}</span>
            {p.release && <span>{t("pages:projects.releasable")}</span>}
          </Meta>}>
          <ChevronRightIcon className="size-4 text-tertiary" /></Row>) })}</Group>
        : <Empty title={t("pages:projects.empty")} sub={t("pages:projects.emptySub")} />}
      <div className="mt-4 type-footnote text-tertiary">{t("pages:projects.hint")}</div>
    </Page>
  )
}

/* A project's page, in the order someone opens it for (Lee, 2026-11-13: "信息堆叠没有主次"):
 *  概览  0. 运行节点告警/提议（仅当有失效或待确认节点时置顶出现，正常状态零占位）
 *        1. 事项: what is going on now — waiting on you first, then what failed or is stuck, then what runs, then the
 *           latest finished. One line when there is nothing.
 *        2. 最近 7 天: how it is doing — done, landed and released, failures, cost, Agent time, your time
 *           (GET /stats/summary?project=).
 *        3. 仓库与交付: where it lives, which Nodes can run it right now, and how work lands.
 *  设置  telling Steve, execution Nodes, basics, remote URL, how work runs (bot, worktree, integration branch, review skill),
 *        pre-merge rules, GitHub. */
type Tab = "overview" | "settings"
let lastTab: { id: string; tab: Tab } = { id: "", tab: "overview" }
const RECENT = 6
/* the order of open items: your move first, then what failed or is stuck, then the paused, then what runs */
const RANK: Partial<Record<Item["st"], number>> = { wait: 0, prop: 0, fail: 1, block: 1, pause: 2 }
/** a project's items for its page: the open ones in that order, then the latest finished up to six in all */
export function projectItems(project: string, items: Item[]) {
  const mine = excludeFoldedDigestChildren(items).filter((i) => i.project === project && !i.arch)
  const open = mine.filter((i) => !closedSt(i.st)).map((i) => ({ i, r: RANK[itemDisplayStatus(i)] ?? 3 })).sort((a, b) => a.r - b.r || b.i.updated - a.i.updated)
  const closed = mine.filter((i) => closedSt(i.st)).sort((a, b) => b.updated - a.updated)
  return { open: open.length, yours: open.filter((x) => x.r === 0).length, list: [...open.map((x) => x.i), ...closed.slice(0, Math.max(0, RECENT - open.length))] }
}

export function ProjectView({ id }: { id: string }) {
  useShellStore()
  useViewKinds(["item", "session", "decision"])
  const t = useT()
  const p = st.projects.find((x) => x.id === id)
  const [tab, setTab0] = useState<Tab>(lastTab.id === id ? lastTab.tab : "overview")
  const [focusNodeId, setFocusNodeId] = useState<string | null>(null)
  const setTab = (v: Tab) => { lastTab = { id, tab: v }; setTab0(v) }
  const openNodesSettings = useCallback((nodeId?: string) => {
    setFocusNodeId(nodeId ?? null)
    lastTab = { id, tab: "settings" }
    setTab0("settings")
  }, [id])
  const [gh, setGh, ghError] = useProjectGitHub(p?.kind === "git" ? id : undefined)
  const nodesQuery = useProjectNodes(p?.id)
  if (!p) return <Page title={t("pages:projects.title")} back={["#/projects", t("pages:projects.title")]}><Empty title={t("pages:projects.notFound")} sub={t("pages:projects.notFoundSub")} /></Page>
  const toggleArchive = async () => {
    const wasArchived = p.archived
    const updated = await patchProject(p.id, { archived: !wasArchived }, wasArchived ? t("pages:projects.restored") : t("pages:projects.archived"))
    if (updated && !wasArchived) go("#/projects")
  }
  return (
    <Page title={p.name} back={["#/projects", t("pages:projects.title")]} max={720} sub={p.description ? <span className="line-clamp-2" data-proj-desc>{p.description}</span> : undefined}
      actions={<Button size="sm" variant="ghost" className="text-muted-foreground" onClick={() => void toggleArchive()}><ArchiveIcon />{p.archived ? t("pages:projects.restore") : t("pages:projects.archive")}</Button>}>
      <div className="mb-8"><Segmented value={tab} onChange={setTab} label={p.name} options={[["overview", t("pages:projects.tabOverview")], ["settings", t("pages:projects.settings")]] as const} /></div>
      {tab === "overview"
        ? <Overview p={p} gh={gh} ghError={ghError} nodesQuery={nodesQuery} onSettings={() => setTab("settings")} onManageNode={openNodesSettings} />
        : <Settings key={p.id} p={p} gh={gh} ghError={ghError} onGh={setGh} nodesQuery={nodesQuery} focusNodeId={focusNodeId} onClearFocus={() => setFocusNodeId(null)} />}
    </Page>
  )
}

type Parts = { p: RProject; gh: GhOverview | null; ghError: string; nodesQuery: HubQuery<ProjectNodeBindingsResponse> }

function Overview({ p, gh, ghError, nodesQuery, onSettings, onManageNode }: Parts & { onSettings: () => void; onManageNode: (nodeId?: string) => void }) {
  const t = useT()
  const { open, yours, list } = projectItems(p.id, getItems())
  const showKind = list.some((i) => !!kindOf(i)), showPlan = list.some(itemShowsPlan)
  return (
    <div className="flex flex-col gap-8 anim-in" data-proj-overview>
      <ProjectBindingsBanner key={p.id} project={p} query={nodesQuery} onManageNode={onManageNode} />
      <Section label={t("pages:projects.items")} data-proj-items
        right={open > 0 ? <Meta inline className="font-normal">{yours > 0 && <span className="text-attention" data-proj-yours>{t("pages:projects.yours", { count: yours })}</span>}<span>{t("pages:projects.running", { count: open })}</span></Meta> : undefined}>
        {list.length ? <Panel>{list.map((i) => <ItemRow key={i.id} i={i} proj={false} kind={showKind} plan={showPlan} />)}</Panel> : <Blank data-proj-none>{t("pages:projects.noItems")}</Blank>}
      </Section>
      <AgentsProposals projectId={p.id} />
      <Recent p={p} />
      <Where p={p} gh={gh} ghError={ghError} nodesQuery={nodesQuery} onSettings={onSettings} onManageNode={() => onManageNode()} />
    </div>
  )
}

/** Project-level AGENTS.md proposals extracted from engineering work on this project. */
function AgentsProposals({ projectId }: { projectId: string }) {
  const t = useT()
  const [xs, setXs] = useState<ProjectProposal[] | null>(null), [err, setErr] = useState(""), [busy, setBusy] = useState("")
  const [showHandled, setShowHandled] = useState(false)
  const load = useCallback(() => kb.proposals({ project_id: projectId }).then(setXs, (e) => setErr(errMsg(e))), [projectId])
  useEffect(() => { void load() }, [load])
  useHubEvents(["kb"], () => void load())
  const resolve = async (id: string, choice: "yes" | "no") => {
    if (busy) return
    setBusy(id)
    try {
      await kb.resolveProposal(id, choice)
      toast(t(choice === "yes" ? "pages:projects.proposals.acceptedToast" : "pages:projects.proposals.dismissedToast"))
      await load()
    } catch (e) { toast(errMsg(e)) } finally { setBusy("") }
  }
  const pending = (xs ?? []).filter((x) => x.status === "pending")
  const handled = (xs ?? []).filter((x) => x.status !== "pending")
  return (
    <Section label={t("pages:projects.proposals.title")} note={t("pages:projects.proposals.note")} data-proj-proposals
      right={pending.length > 0 ? <span className="type-footnote font-normal text-attention" data-proj-proposals-pending>{t("pages:projects.proposals.pending", { count: pending.length })}</span> : undefined}>
      {err ? <Blank>{err}</Blank>
        : !xs ? <Loading className="py-6" />
        : !pending.length && !handled.length ? <Blank data-proj-proposals-empty>{t("pages:projects.proposals.empty")}</Blank>
        : <div className="flex flex-col gap-3">
          {pending.length > 0 && <Panel>{pending.map((p) => (
            <Row key={p.id} data-proposal={p.id}
              title={<span className="break-words">{p.text}</span>}
              sub={<span className="flex flex-col gap-0.5">
                {p.reason && <span className="break-words text-foreground/80" data-proposal-reason>{p.reason}</span>}
                {p.evidence && <span className="break-words" data-proposal-evidence>{t("knowledge:cand.evidence", { evidence: p.evidence })}</span>}
                <Meta inline>{p.origin_label && <MetaLink href={p.origin_href || undefined}>{p.origin_label}</MetaLink>}<span>{tm(p.updated)}</span></Meta>
              </span>}>
              <span className="flex items-center gap-1">
                <Button size="xs" variant="ghost" className="text-muted-foreground" disabled={!!busy} onClick={() => void resolve(p.id, "no")} data-proposal-no>{t("pages:projects.proposals.dismiss")}</Button>
                <Button size="xs" variant="outline" disabled={!!busy} onClick={() => void resolve(p.id, "yes")} data-proposal-yes>{t("pages:projects.proposals.accept")}</Button>
              </span>
            </Row>))}</Panel>}
          {handled.length > 0 && <Collapsible open={showHandled} onOpenChange={setShowHandled} data-proj-proposals-handled>
            <CollapsibleTrigger className={DISC_TRIGGER + " type-footnote"} data-proj-proposals-handled-toggle>
              <DiscChevron className="size-3" />{t("pages:projects.proposals.handled", { count: handled.length })}
            </CollapsibleTrigger>
            <CollapsibleContent>
              <Panel className="mt-2">{handled.map((p) => (
                <Row key={p.id} data-proposal-handled={p.id}
                  title={<span className="inline-flex flex-wrap items-center gap-2"><span className="break-words">{p.text}</span><Pill tone={p.status === "accepted" ? "success" : "neutral"}>{t(p.status === "accepted" ? "pages:projects.proposals.statusAccepted" : "pages:projects.proposals.statusDismissed")}</Pill></span>}
                  sub={<Meta inline>{p.origin_label && <MetaLink href={p.origin_href || undefined}>{p.origin_label}</MetaLink>}<span>{tm(p.updated)}</span></Meta>} />
              ))}</Panel>
            </CollapsibleContent>
          </Collapsible>}
        </div>}
    </Section>
  )
}

/** the last 7 days in six figures: what got done, landed and released, what failed, and what it cost in money and time */
function Recent({ p }: { p: RProject }) {
  const t = useT()
  const d = useHubQuery(["stats", "summary", "7d", "project", p.id], () => stats.summary({ range: "7d", project: p.id }), { events: ["stats"], debounceMs: 200 })
  const s = d.data ?? null
  const fails = s ? Object.entries(s.quality.fails).filter(([, n]) => n > 0).sort((a, b) => b[1] - a[1]) : []
  const figs = [
    s && { k: "done", label: t("pages:projects.fig.done"), value: fmtN(s.throughput.done), sub: s.throughput.wip ? t("pages:projects.fig.wip", { count: s.throughput.wip }) : undefined },
    s && { k: "fails", label: t("pages:projects.fig.fails"), value: fmtN(fails.reduce((a, [, n]) => a + n, 0)), sub: fails.slice(0, 2).map(([k, n]) => `${t(`stats:quality.fail.${k}` as "stats:quality.fail.other")} ${n}`).join(" · ") || undefined },
    s && { k: "cost", label: t("pages:projects.fig.cost"), value: s.spend.est > 0 ? fmtUsd(s.spend.est) : s.spend.reported > 0 ? "≥" + fmtUsd(s.spend.reported) : "—", sub: s.per_item.est_avg ? t("pages:projects.fig.perItem", { v: fmtUsd(s.per_item.est_avg) }) : undefined },
    s && { k: "agent", label: t("pages:projects.fig.agent"), value: s.usage.turns ? fmtMs(s.usage.turn_ms) : "—", sub: s.usage.turns ? t("pages:projects.fig.turns", { count: s.usage.turns }) : undefined },
    s && { k: "wait", label: t("pages:projects.fig.wait"), value: s.time.wait.n ? fmtMs(s.time.wait.sum) : "—", sub: s.human.decisions ? t("pages:projects.fig.decisions", { count: s.human.decisions }) : undefined },
    s && s.quality.first_pass_n > 0 && { k: "first-pass", label: t("manage:ov.firstPass"), value: fmtPct(s.quality.first_pass), sub: t("manage:ov.ofDelivered", { n: s.quality.first_pass_n }) },
  ].filter((x): x is { k: string; label: string; value: string; sub: string | undefined } => !!x)
  const quiet = (!s || (!s.throughput.created && !s.throughput.done && !s.throughput.wip && !s.usage.turns))
  const openStats = () => { statsSeed.next = { range: "7d", project: p.id }; go("#/stats") }
  return (
    <Section label={t("pages:projects.recent")} data-proj-recent
      right={s && !quiet ? <button type="button" onClick={openStats} className="type-footnote font-normal text-muted-foreground hover:text-foreground" data-proj-stats-open>{t("pages:projects.openStats")}</button> : undefined}>
      {d.loading ? <Loading className="py-8" />
        : quiet ? <Blank data-proj-quiet>{d.error ? d.error.message : t("pages:projects.quiet")}</Blank>
        : <Card className="grid grid-cols-2 gap-0 p-1 sm:grid-cols-3" data-proj-figures>{figs.map((f) => <Figure key={f.k} testId={f.k} label={f.label} value={f.value} sub={f.sub} />)}</Card>}
    </Section>
  )
}

/** where the project lives, which Nodes can execute it, and how work lands */
function Where({ p, gh, ghError, nodesQuery, onSettings, onManageNode }: Parts & { onSettings: () => void; onManageNode: () => void }) {
  const t = useT()
  const git = p.kind === "git"
  const devices = useDeviceInventory()
  const device =
    devices.find((x) => x.id === p.device_id || x.node_id === p.device_id)?.name
    ?? (p.device_id && p.device_id !== "hub" && p.device_id !== "local" ? t("pages:projects.nodes.remoteFallbackLabel") : "Hub")
  const repo = gh ? projectRepo(gh, p.id) : undefined
  const code = "font-mono text-[13px] break-all"
  const cmd = p.release?.cmd ? <span className={cn("mt-0.5 block text-muted-foreground", code)}>{homeTilde(p.release.cmd)}</span> : null
  const facts = [
    <ProjectNodesSummaryFact key="nodes" project={p} query={nodesQuery} onManage={onManageNode} />,
    p.path ? (
      <Fact key="dir" label={t("pages:projects.dir")} testId="dir">
        <span className={cn("block", code)}>{homeTilde(p.path)}</span>
        <Meta className="mt-0.5">
          <span>{git ? (p.worktree ? t("pages:projects.gitWorktree") : t("pages:projects.gitRepo")) : t("pages:projects.plainDir")}</span>
          {p.device_id && <span>{t("pages:projects.onDevice", { device })}</span>}
        </Meta>
      </Fact>
    ) : null,
    p.remote_url ? (
      <Fact key="remote" label={t("pages:projects.remoteUrl")} testId="remote-url" onClick={onSettings}>
        <span className={cn("block", code)}>{p.remote_url}</span>
        {!p.path && <Meta className="mt-0.5"><span>{t("pages:projects.portableNoCheckout")}</span></Meta>}
      </Fact>
    ) : null,
    git && ghError && <Fact key="gh-error" label="GitHub" testId="github-error"><span role="alert" className="text-destructive">{ghError}</span></Fact>,
    git && gh && (repo
      ? <Fact key="gh" label="GitHub" testId="github" onClick={() => go("#/settings/connections/github/" + repo.id)}>{repo.full_name}<Meta className="mt-0.5"><Health r={repo} /><span>{t("github:shared.openPrs", { count: repo.open_prs })}</span></Meta></Fact>
      : <Fact key="gh" label="GitHub" testId="github" onClick={onSettings}><span className="text-muted-foreground">{t("pages:projects.ghNone")}</span></Fact>),
    git && (
      <Fact key="integration-branch" label={t("pages:projects.integrationBranch")} testId="integration-branch" onClick={onSettings}>
        {p.default_branch
          ? <span className={code}>{p.default_branch}</span>
          : <span className="text-muted-foreground">{repo ? t("pages:projects.integrationBranchRepoDefault", { branch: repo.default_branch }) : t("pages:projects.integrationBranchRepoDefaultUnlinked")}</span>}
      </Fact>
    ),
    <Fact key="ship" label={t("pages:projects.release")} testId="ship">
      {cmd ?? <span className="text-muted-foreground">{t("pages:projects.releaseNone")}</span>}
    </Fact>,
  ]
  return (
    <Section label={git ? t("pages:projects.where") : t("pages:projects.whereDir")} data-proj-where>
      <Panel>{facts}</Panel>
    </Section>
  )
}

function PreMergeChecksEditor({ p }: { p: RProject }) {
  const t = useT()
  const rules = p.pre_merge_checks ?? []
  const canEdit = st.owner
  const [adding, setAdding] = useState(false)
  const [saving, setSaving] = useState(false)
  const [kind, setKind] = useState<"monotonic_lock_file" | "review_requirement">("monotonic_lock_file")
  const [name, setName] = useState("")
  const [path, setPath] = useState("")
  const [regex, setRegex] = useState("")
  const [globs, setGlobs] = useState("")
  const [instruction, setInstruction] = useState("")
  const [err, setErr] = useState("")
  const resetForm = () => {
    setAdding(false); setName(""); setPath(""); setRegex(""); setGlobs(""); setInstruction(""); setErr("")
  }
  const saveRule = async () => {
    if (!canEdit || saving) return
    const ruleName = name.trim()
    if (!ruleName) { setErr(t("pages:projects.preMergeInvalid")); return }
    let rule: PreMergeCheckRule
    if (kind === "monotonic_lock_file") {
      const rulePath = path.trim(), ruleRegex = regex.trim()
      if (!rulePath || !ruleRegex) { setErr(t("pages:projects.preMergeInvalid")); return }
      rule = { kind: "monotonic_lock_file", name: ruleName, path: rulePath, line_regex: ruleRegex }
    } else {
      const ruleInstruction = instruction.trim()
      if (!ruleInstruction) { setErr(t("pages:projects.preMergeInvalid")); return }
      const path_globs = globs.split(",").map((g) => g.trim()).filter(Boolean)
      rule = { kind: "review_requirement", name: ruleName, path_globs, instruction: ruleInstruction }
    }
    setSaving(true); setErr("")
    try {
      await api.patchProject(p.id, { pre_merge_checks: [...rules, rule] })
      await refresh()
      toast(t("common:state.saved"))
      resetForm()
    } catch (e) {
      setErr(errMsg(e))
    } finally {
      setSaving(false)
    }
  }
  const removeRule = async (idx: number) => {
    if (!canEdit || saving) return
    setSaving(true); setErr("")
    try {
      await api.patchProject(p.id, { pre_merge_checks: rules.filter((_, j) => j !== idx) })
      await refresh()
      toast(t("common:state.saved"))
    } catch (e) {
      setErr(errMsg(e))
    } finally {
      setSaving(false)
    }
  }
  return (
    <Section label={t("pages:projects.preMergeTitle")} note={t("pages:projects.preMergeSub")} data-proj-pre-merge>
      <Panel>
        {rules.length === 0 && !adding && (
          <div className="px-3 py-2.5 type-footnote text-muted-foreground">{t("pages:projects.preMergeEmpty")}</div>
        )}
        {rules.map((rule, idx) => (
          <Row
            key={rule.kind + ":" + rule.name + ":" + idx}
            title={rule.name}
            sub={
              rule.kind === "monotonic_lock_file"
                ? `${t("pages:projects.preMergeKindLock")} · ${rule.path} · ${rule.line_regex}`
                : `${t("pages:projects.preMergeKindReview")} · ${rule.path_globs.join(", ") || "*"}`
            }
            data-proj-pre-merge-rule={idx}
          >
            <AffectButton
              size="sm"
              variant="ghost"
              disabled={!canEdit || saving}
              aria-label={t("pages:projects.preMergeRemove")}
              data-proj-pre-merge-remove={idx}
              onClick={() => void removeRule(idx)}
            >
              {t("pages:projects.preMergeRemove")}
            </AffectButton>
          </Row>
        ))}
        <div className="px-3 py-2.5">
          {!adding && err && <div role="alert" className="mb-2 type-footnote text-destructive">{err}</div>}
          {!adding ? (
            <AffectButton size="sm" variant="ghost" disabled={!canEdit || saving} icon={<PlusIcon className="size-3.5" />} onClick={() => setAdding(true)} data-proj-pre-merge-add-toggle>
              {t("pages:projects.preMergeAdd")}
            </AffectButton>
          ) : (
            <div className="flex flex-col gap-3" data-proj-pre-merge-form>
              <SegmentedControl
                size="sm"
                value={kind}
                onChange={(v) => { setKind(v); setErr("") }}
                options={[
                  { value: "monotonic_lock_file", label: t("pages:projects.preMergeKindLock") },
                  { value: "review_requirement", label: t("pages:projects.preMergeKindReview") },
                ]}
              />
              <AffectTextField
                size="sm"
                label={t("pages:projects.preMergeName")}
                placeholder={t("pages:projects.preMergeNamePh")}
                value={name}
                onChange={(e) => { setName(e.target.value); setErr("") }}
                data-proj-pre-merge-name
              />
              {kind === "monotonic_lock_file" ? (
                <>
                  <AffectTextField
                    size="sm"
                    label={t("pages:projects.preMergePath")}
                    placeholder={t("pages:projects.preMergePathPh")}
                    value={path}
                    onChange={(e) => { setPath(e.target.value); setErr("") }}
                    data-proj-pre-merge-path
                  />
                  <AffectTextField
                    size="sm"
                    label={t("pages:projects.preMergeRegex")}
                    placeholder={t("pages:projects.preMergeRegexPh")}
                    value={regex}
                    onChange={(e) => { setRegex(e.target.value); setErr("") }}
                    data-proj-pre-merge-regex
                  />
                </>
              ) : (
                <>
                  <AffectTextField
                    size="sm"
                    label={t("pages:projects.preMergeGlobs")}
                    placeholder={t("pages:projects.preMergeGlobsPh")}
                    value={globs}
                    onChange={(e) => { setGlobs(e.target.value); setErr("") }}
                    data-proj-pre-merge-globs
                  />
                  <AffectTextField
                    size="sm"
                    label={t("pages:projects.preMergeInstruction")}
                    placeholder={t("pages:projects.preMergeInstructionPh")}
                    value={instruction}
                    onChange={(e) => { setInstruction(e.target.value); setErr("") }}
                    data-proj-pre-merge-instruction
                  />
                </>
              )}
              {err && <div role="alert" className="type-footnote text-destructive">{err}</div>}
              <div className="flex flex-wrap gap-2">
                <AffectButton size="sm" variant="primary" disabled={!canEdit || saving} onClick={() => void saveRule()} data-proj-pre-merge-save>
                  {t("common:action.save")}
                </AffectButton>
                <AffectButton size="sm" variant="ghost" disabled={saving} onClick={resetForm}>
                  {t("common:action.cancel")}
                </AffectButton>
              </div>
            </div>
          )}
        </div>
      </Panel>
    </Section>
  )
}

function Settings({
  p,
  gh,
  ghError,
  onGh,
  nodesQuery,
  focusNodeId,
  onClearFocus,
}: Parts & { onGh: (v: GhOverview) => void; focusNodeId?: string | null; onClearFocus: () => void }) {
  const t = useT()
  const wsOwner = isWorkspaceOwner()
  const repo = gh ? projectRepo(gh, p.id) : undefined
  const [n, setN] = useState(p.name), [d, setD] = useState(p.description), [artifacts, setArtifacts] = useState<string[]>(p.build_artifact_paths ?? [])
  const [artifactSaving, setArtifactSaving] = useState(false)
  const [artifactErr, setArtifactErr] = useState("")
  const [remoteUrl, setRemoteUrl] = useState(p.remote_url ?? "")
  const [remoteSaving, setRemoteSaving] = useState(false)
  const [remoteErr, setRemoteErr] = useState("")
  const skills = useHubQuery(["caps", "skills"], () => capsApi.skills.list(), { events: ["bot"], debounceMs: 300 })
  const [branch, setBranch] = useState(p.default_branch ?? "")
  const [branchSaving, setBranchSaving] = useState(false)
  const [branchErr, setBranchErr] = useState("")
  useEffect(() => {
    setN(p.name)
    setD(p.description)
    setArtifacts(p.build_artifact_paths ?? [])
    setArtifactErr("")
  }, [p.id, p.updated, p.name, p.description])
  useEffect(() => { setRemoteUrl(p.remote_url ?? ""); setRemoteErr("") }, [p.id, p.remote_url])
  useEffect(() => { setBranch(p.default_branch ?? ""); setBranchErr("") }, [p.id, p.default_branch])
  const saveArtifacts = async (tags: string[]) => {
    const prev = artifacts
    setArtifacts(tags)
    setArtifactSaving(true)
    setArtifactErr("")
    try {
      const updated = await api.patchProject(p.id, { build_artifact_paths: tags })
      setArtifacts(updated.build_artifact_paths ?? tags)
      await refresh()
      toast(t("common:state.saved"))
    } catch (e) {
      setArtifacts(prev)
      const message = errMsg(e)
      setArtifactErr(message)
      toast(message)
    } finally {
      setArtifactSaving(false)
    }
  }
  const dirty = n.trim() !== p.name || d.trim() !== p.description
  const trimmedRemote = remoteUrl.trim()
  const remoteDirty = trimmedRemote !== (p.remote_url ?? "")
  const remoteHasCreds = hasHttpUrlUserinfo(trimmedRemote)
  const nodesUnknown = nodesQuery.loading || !nodesQuery.data
  const hasLiveLocal = (Array.isArray(nodesQuery.data?.candidates) ? nodesQuery.data.candidates : []).some(
    (c) => c.local && (c.binding?.status === "active" || c.binding?.status === "invalid"),
  )
  const canEditTarget = wsOwner && (st.owner || (!nodesUnknown && !hasLiveLocal))
  const saveRemoteUrl = async () => {
    if (!canEditTarget || remoteSaving) return
    if (remoteHasCreds) {
      setRemoteErr(t("pages:projects.remoteUrlCredentials"))
      return
    }
    setRemoteSaving(true)
    setRemoteErr("")
    try {
      const updated = await api.patchProject(p.id, { remote_url: trimmedRemote || null })
      setRemoteUrl(updated.remote_url ?? "")
      await Promise.all([refresh(), nodesQuery.reload()])
      toast(t("common:state.saved"))
    } catch (e) {
      setRemoteErr(errMsg(e))
    } finally {
      setRemoteSaving(false)
    }
  }
  const skillOpts = [
    { value: "__none__", label: t("pages:projects.reviewSkillNone") },
    ...(skills.data ?? []).map((sk) => ({ value: sk.id, label: sk.name })),
    ...(p.review_skill_id && !(skills.data ?? []).some((sk) => sk.id === p.review_skill_id)
      ? [{ value: p.review_skill_id, label: p.review_skill_id }]
      : []),
  ]
  const trimmedBranch = branch.trim()
  const branchDirty = trimmedBranch !== (p.default_branch ?? "")
  const saveBranch = async (next: string | null) => {
    setBranchSaving(true)
    setBranchErr("")
    try {
      const updated = await api.patchProject(p.id, { default_branch: next })
      setBranch(updated.default_branch ?? "")
      await Promise.all([refresh(), nodesQuery.reload()])
      toast(t("common:state.saved"))
    } catch (e) {
      setBranchErr(errMsg(e))
    } finally {
      setBranchSaving(false)
    }
  }
  return (
    <div className="flex flex-col gap-8 anim-in" data-proj-settings>
      <AskSteve key={p.id} ctx={{ kind: "project", id: p.id }} placeholder={t("pages:projects.askPh")} />
      <ProjectNodesSection key={p.id} project={p} query={nodesQuery} initialFocusNodeId={focusNodeId} onClearFocus={onClearFocus} />
      <Section label={t("pages:projects.basics")}>
        <FieldGroup className="gap-4 px-1">
          <Field className="gap-1.5"><FieldLabel className="type-label text-tertiary">{t("pages:projects.name")}</FieldLabel><Input className="rounded-lg" value={n} onChange={(e) => setN(e.target.value)} data-proj-name /></Field>
          <Field className="gap-1.5"><FieldLabel className="type-label text-tertiary">{t("pages:projects.desc")}</FieldLabel><Textarea className="min-h-20 rounded-lg" value={d} onChange={(e) => setD(e.target.value)} />
            <FieldDescription className="type-footnote">{t("pages:projects.descHint")}</FieldDescription></Field>
          {dirty && <div className="flex gap-2"><Button size="sm" onClick={() => void patchProject(p.id, { name: n.trim() || p.name, description: d.trim() })}>{t("common:action.save")}</Button><Button size="sm" variant="ghost" onClick={() => { setN(p.name); setD(p.description) }}>{t("common:action.cancel")}</Button></div>}
        </FieldGroup>
      </Section>
      <Section label={t("pages:projects.remoteRepo")} note={t("pages:projects.remoteRepoHint")} data-proj-remote-settings>
        <FieldGroup className="gap-3 px-1">
          <Field className="gap-1.5">
            <FieldLabel htmlFor="proj-remote-url" className="type-label text-tertiary">{t("pages:projects.remoteUrl")}</FieldLabel>
            <Input
              id="proj-remote-url"
              className="rounded-lg type-code"
              autoComplete="off"
              autoCapitalize="off"
              spellCheck={false}
              disabled={!canEditTarget || remoteSaving}
              value={remoteUrl}
              onChange={(e) => { setRemoteUrl(e.target.value); if (remoteErr) setRemoteErr("") }}
              placeholder={t("pages:projects.remoteUrlPh")}
              data-proj-remote-url
            />
          </Field>
          {remoteHasCreds && (
            <p role="alert" className="type-footnote text-destructive" data-proj-remote-error>
              {t("pages:projects.remoteUrlCredentials")}
            </p>
          )}
          {remoteErr && !remoteHasCreds && (
            <p role="alert" className="type-footnote text-destructive" data-proj-remote-error>
              {remoteErr}
            </p>
          )}
          {!wsOwner ? (
            <p className="type-footnote text-muted-foreground">{t("pages:projects.nodes.ownerOnlyHint")}</p>
          ) : hasLiveLocal && !st.owner ? (
            <p className="type-footnote text-muted-foreground">{t("pages:projects.remoteRepoLocalAdminHint")}</p>
          ) : null}
          {remoteDirty && canEditTarget && (
            <div className="flex gap-2">
              <Button size="sm" disabled={remoteSaving || remoteHasCreds} data-proj-remote-save onClick={() => void saveRemoteUrl()}>{t("common:action.save")}</Button>
              <Button size="sm" variant="ghost" disabled={remoteSaving} onClick={() => { setRemoteUrl(p.remote_url ?? ""); setRemoteErr("") }}>{t("common:action.cancel")}</Button>
            </div>
          )}
        </FieldGroup>
      </Section>
      <Section label={t("pages:projects.work")}>
        <Panel>
          <Row title={t("pages:projects.defaultBot")} sub={t("pages:projects.defaultBotSub")}><Select align="end" testId="proj-bot" value={p.default_bot ?? "none"} onChange={(v) => patchProject(p.id, { default_bot: v === "none" ? null : v })} options={[{ v: "none", l: t("pages:projects.bySteve") }, ...Object.keys(st.bots).filter((k) => st.bots[k].on).map((k) => ({ v: k, l: <BotName k={k} /> }))]} /></Row>
          {p.kind === "git" && <Row title={t("pages:projects.worktree")} sub={t("pages:projects.worktreeSub")}><Switch checked={p.worktree} onCheckedChange={(v) => patchProject(p.id, { worktree: v })} data-proj-worktree /></Row>}
          {p.kind === "git" && (
            <div className="flex flex-col gap-2.5 px-3 py-3">
              <div className="min-w-0 space-y-0.5">
                <FieldLabel htmlFor="proj-integration-branch" className="type-body font-normal">{t("pages:projects.integrationBranch")}</FieldLabel>
                <p className="type-footnote text-muted-foreground">{t("pages:projects.integrationBranchSub")}</p>
              </div>
              <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
                <Input
                  id="proj-integration-branch"
                  data-proj-integration-branch
                  disabled={!canEditTarget || branchSaving}
                  className="min-w-0 flex-1 rounded-lg font-mono text-[13px] sm:max-w-72"
                  value={branch}
                  onChange={(e) => { setBranch(e.target.value); if (branchErr) setBranchErr("") }}
                  placeholder={repo ? t("pages:projects.integrationBranchPhRepo", { branch: repo.default_branch }) : t("pages:projects.integrationBranchPh")}
                />
                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    size="sm"
                    disabled={!canEditTarget || branchSaving || !branchDirty}
                    onClick={() => void saveBranch(trimmedBranch || null)}
                    data-proj-integration-branch-save
                  >
                    {t("common:action.save")}
                  </Button>
                  {(p.default_branch != null || branch !== "") && (
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={!canEditTarget || branchSaving}
                      onClick={() => {
                        if (p.default_branch != null) {
                          void saveBranch(null)
                        } else {
                          setBranch("")
                          setBranchErr("")
                        }
                      }}
                      data-proj-integration-branch-clear
                    >
                      {t("pages:projects.integrationBranchClear")}
                    </Button>
                  )}
                </div>
              </div>
              {!wsOwner ? (
                <p className="type-footnote text-muted-foreground" data-proj-integration-branch-owner-only>
                  {t("pages:projects.integrationBranchOwnerOnly")}
                </p>
              ) : hasLiveLocal && !st.owner ? (
                <p className="type-footnote text-muted-foreground" data-proj-integration-branch-owner-only>
                  {t("pages:projects.remoteRepoLocalAdminHint")}
                </p>
              ) : null}
              {branchErr && (
                <p role="alert" data-proj-integration-branch-error className="type-footnote text-destructive">
                  {branchErr}
                </p>
              )}
            </div>
          )}
          {p.kind === "git" && (
            <Row title={t("pages:projects.reviewSkill")} sub={t("pages:projects.reviewSkillSub")}>
              <AffectSelect
                size="sm"
                align="end"
                disabled={!st.owner}
                aria-label={t("pages:projects.reviewSkill")}
                data-proj-review-skill=""
                value={p.review_skill_id ?? "__none__"}
                onChange={(v) => patchProject(p.id, { review_skill_id: v === "__none__" ? null : v })}
                options={skillOpts}
              />
            </Row>
          )}
        </Panel>
        <div className="mt-4 px-1" data-proj-artifact-paths>
          <TagInput
            key={`artifact-paths:${p.id}`}
            value={artifacts}
            onChange={(tags) => { void saveArtifacts(tags) }}
            disabled={!st.owner || artifactSaving}
            max={MAX_PROJECT_ARTIFACT_PATHS}
            error={artifactErr || undefined}
            label={t("pages:projects.artifactPaths")}
            hint={t("pages:projects.artifactPathsSub")}
            placeholder={t("pages:projects.artifactPathsPh")}
            normalize={(tag) => tag.trim().replace(/\/+$/, "")}
            validate={(tag) => validateBuildArtifactPath(tag, t)}
            labels={{
              more: t("pages:projects.artifactPathsMore"),
              remove: (tag) => t("pages:projects.artifactPathsRemove", { path: tag }),
              max: (n) => t("pages:projects.artifactPathsMax", { count: n }),
              added: (tags) => t("pages:projects.artifactPathsAdded", { paths: tags.join(", ") }),
            }}
          />
        </div>
      </Section>
      {p.kind === "git" && <PreMergeChecksEditor key={`pre-merge:${p.id}`} p={p} />}
      {p.kind === "git" && <Section label="GitHub">
        {ghError ? <p role="alert" className="type-callout text-destructive">{ghError}</p> : gh ? <Panel><GitHubLine project={p.id} ov={gh} onOv={onGh} /></Panel> : <Loading />}
      </Section>}
    </div>
  )
}

type ProjectMode = "existing" | "empty" | "clone" | "portable"
type TargetCheck = { key: string; path: string } | { key: string; error: string }
/** Timeout (ms) for `/api/projects/setup/preview` destination checks. */
const DESTINATION_CHECK_TIMEOUT_MS = 15_000
/** Debounce delay (ms) between destination input changes and preview requests. */
const DESTINATION_CHECK_DEBOUNCE_MS = 180

export function NewProjectDialog() {
  const t = useT()
  const wsOwner = isWorkspaceOwner()
  const [selectedNode, setSelectedNode] = useState("hub")
  const [nodePickedByUser, setNodePickedByUser] = useState(false)
  const [modePickedByUser, setModePickedByUser] = useState(false)
  const [path, setPath] = useState(""), [n, setN] = useState(""), [d, setD] = useState(""), [bot, setBot] = useState("none"), [seenGit, setSeenGit] = useState<boolean | null>(null), [wt, setWt] = useState(true), [artifacts, setArtifacts] = useState<string[]>([])
  const [mode, setMode] = useState<ProjectMode>(() => (st.owner ? "existing" : wsOwner ? "portable" : "existing"))
  const [directory, setDirectory] = useState(""), [remoteUrl, setRemoteUrl] = useState(""), [branch, setBranch] = useState("")
  const [named, setNamed] = useState(false), [drafting, setDrafting] = useState(false), [submitting, setSubmitting] = useState(false)
  const [nodes, setNodes] = useState<RNode[]>([]), [nodesLoaded, setNodesLoaded] = useState(false)
  const [progress, setProgress] = useState<CloneProgress | null>(null)
  const [check, setCheck] = useState<TargetCheck>(), [revision, recheck] = useState(0), [error, setError] = useState("")
  const locked = useRef(false), mounted = useRef(false)
  const dispatchNodesQuery = useDispatchNodes(true)
  const hasAdmissionData = !!dispatchNodesQuery.data
  const admittedIds = useMemo(
    () => (dispatchNodesQuery.data ? new Set(dispatchNodesQuery.data.nodes.map((x) => x.id)) : undefined),
    [dispatchNodesQuery.data],
  )
  const existing = mode === "existing", clone = mode === "clone", portable = mode === "portable"
  const needsDir = !portable
  const git = clone || portable || (existing && seenGit)
  const urlHasCreds = (clone || portable) && hasHttpUrlUserinfo(remoteUrl)
  const parent = path.trim(), dir = directory.trim()
  const checkKey = JSON.stringify([selectedNode, parent, dir, revision])
  const target = check?.key === checkKey ? check : undefined
  const preview = target && "path" in target ? target.path : undefined

  useEffect(() => {
    mounted.current = true
    api.nodes()
      .then((r) => { if (mounted.current) { setNodes(r.nodes); setNodesLoaded(true) } })
      .catch((e) => { console.warn("project dialog nodes load failed", e); if (mounted.current) setNodesLoaded(true) })
    return () => { mounted.current = false }
  }, [])

  const { local, remote } = projectNodes(nodes)
  const devices = useDeviceInventory(!local)
  const hubName = local?.name ?? devices.find((x) => x.roles.includes("Hub"))?.name ?? "Hub"
  const here = st.owner
    ? (local?.name ?? t("pages:projects.nodeBuiltin", { name: hubName }))
    : t("pages:projects.nodeBuiltinAdminOnly", { name: hubName })
  const remoteEntries = remote.map((x) => {
    const avail = nodeSelectableForCreate(x, admittedIds)
    const labelKey = !avail.selectable
      ? avail.reason === "pending"
        ? "nodeRemotePending"
        : avail.reason === "paused"
          ? "nodeRemotePaused"
          : avail.reason === "offline"
            ? "nodeRemoteOffline"
            : avail.reason === "upgrade_only"
              ? "nodeRemoteUpgradeOnly"
              : avail.reason === "not_in_workspace"
                ? "nodeRemoteNotInWorkspace"
                : "nodeRemoteNoExec"
      : !hasAdmissionData
        ? (dispatchNodesQuery.loading ? "nodeRemoteChecking" : "nodeRemoteAdmissionError")
        : "nodeRemoteReady"
    return {
      v: x.node_id,
      l: t(`pages:projects.${labelKey}`, { name: x.name || t("pages:projects.nodes.remoteFallbackLabel") }),
      disabled: !hasAdmissionData || !avail.selectable || !wsOwner,
      avail,
    }
  })
  const firstSelectableRemote = remoteEntries.find((x) => !x.disabled)?.v
  const hasAnyDirNode = st.owner || (wsOwner && !!firstSelectableRemote)
  const selectedRemoteEntry = selectedNode !== "hub" ? remoteEntries.find((x) => x.v === selectedNode) : undefined
  const curSelectedDisabled =
    selectedNode !== "hub" &&
    (!hasAdmissionData || (nodesLoaded && (!selectedRemoteEntry || selectedRemoteEntry.disabled)))
  const canUseSelectedNode = canCreateOnNode(selectedNode, st.owner, wsOwner) && !curSelectedDisabled
  const hasRepairableRemote = remoteEntries.some((x) => !x.avail.selectable && !!x.avail.repairHref)
  const hasUnadmittedRemote = remoteEntries.some((x) => !x.avail.selectable && x.avail.reason === "not_in_workspace")
  const admissionFailed = remote.length > 0 && !hasAdmissionData && !dispatchNodesQuery.loading && !!dispatchNodesQuery.error
  const nodeOptions = [
    { v: "hub", l: here, disabled: !st.owner },
    ...remoteEntries.map(({ v, l, disabled }) => ({ v, l, disabled })),
  ]

  const resetNodeDraft = () => {
    setPath("")
    setSeenGit(null)
    setCheck(undefined)
    setError("")
    if (!named && existing) setN("")
  }

  // For non-admin workspace owners, auto-pick an admitted remote Node only after both `/api/nodes`
  // and `/api/dispatch-nodes` succeed, staying fail-closed while loading or when admission fails.
  const admissionReady = nodesLoaded && hasAdmissionData
  useEffect(() => {
    if (st.owner || !wsOwner || !admissionReady || nodePickedByUser) return
    if (selectedNode === "hub" && firstSelectableRemote) {
      setSelectedNode(firstSelectableRemote)
      resetNodeDraft()
      if (!modePickedByUser) setMode("existing")
    }
  }, [wsOwner, admissionReady, nodePickedByUser, modePickedByUser, selectedNode, firstSelectableRemote])

  // If no directory-capable Node is available or the selected remote Node becomes disabled, switch cleanly.
  useEffect(() => {
    if (needsDir && !hasAnyDirNode && wsOwner) {
      if (selectedNode !== "hub") {
        setSelectedNode("hub")
        resetNodeDraft()
      }
      setMode("portable")
      return
    }
    if (!curSelectedDisabled || !nodesLoaded) return
    const next = st.owner ? "hub" : (firstSelectableRemote ?? "hub")
    if (next !== selectedNode) {
      setSelectedNode(next)
      resetNodeDraft()
    }
    if (!st.owner && !firstSelectableRemote) setMode("portable")
  }, [needsDir, hasAnyDirNode, wsOwner, curSelectedDisabled, nodesLoaded, selectedNode, firstSelectableRemote])

  useEffect(() => {
    if (existing || portable || !canUseSelectedNode || !parent || !dir) return
    const abort = new AbortController()
    const timer = setTimeout(async () => {
      try {
        const answer = await api.projectDestination(
          { parent, directory: dir, node: selectedNode },
          AbortSignal.any([abort.signal, AbortSignal.timeout(DESTINATION_CHECK_TIMEOUT_MS)]),
        )
        if (!abort.signal.aborted) setCheck({ key: checkKey, path: answer.path })
      } catch (e) {
        if (!abort.signal.aborted) setCheck({ key: checkKey, error: (e as Error).message })
      }
    }, DESTINATION_CHECK_DEBOUNCE_MS)
    return () => { clearTimeout(timer); abort.abort() }
  }, [existing, portable, canUseSelectedNode, selectedNode, parent, dir, checkKey])

  const changeNode = (next: string) => {
    if (next === selectedNode) return
    setNodePickedByUser(true)
    setSelectedNode(next)
    setPath("")
    setSeenGit(null)
    setCheck(undefined)
    setError("")
    if (!named && existing) setN("")
  }
  const pick = (p: string) => {
    setPath(p); setSeenGit(null); setError("")
    if (existing && !named) setN(nameOf(p.replace(/\/+$/, "")))
  }
  const changeMode = (m: ProjectMode) => {
    setModePickedByUser(true)
    setMode(m); setError("")
    if (!named) {
      if (m === "existing") setN(nameOf(parent.replace(/\/+$/, "")))
      else if (m === "portable") setN(nameFromRemoteUrl(remoteUrl))
      else setN(dir.slice(0, 40))
    }
  }
  const updateRemoteUrl = (value: string) => {
    setRemoteUrl(value)
    setError("")
    if ((portable || clone) && !named) setN(nameFromRemoteUrl(value))
  }
  const draft = async () => {
    if (!parent || !canUseSelectedNode) return
    setDrafting(true)
    try {
      const r = await api.describeProject(parent, selectedNode)
      if (!n) setN(r.name)
      setD(r.description)
      setSeenGit(r.git)
    } catch (e) { toast((e as Error).message) } finally { setDrafting(false) }
  }
  const canEditArtifactPaths = st.owner && wsOwner
  const showNoDirAdminHint = wsOwner && !st.owner && !firstSelectableRemote
  const ready = !!n.trim() && !urlHasCreds && (
    portable
      ? wsOwner && !!remoteUrl.trim()
      : canUseSelectedNode && (existing ? !!parent : !!preview && (!clone || !!remoteUrl.trim()))
  )
  const submit = async () => {
    if (locked.current || !ready) return
    locked.current = true
    setSubmitting(true); setProgress(null); setError("")
    const buildArtifactPaths = canEditArtifactPaths && artifacts.length ? artifacts : undefined
    try {
      let id: string | undefined
      if (portable) {
        const created = await api.newProject({
          name: n.trim(),
          description: d.trim(),
          worktree: wt,
          default_bot: bot === "none" ? null : bot,
          remote_url: remoteUrl.trim(),
          default_branch: branch.trim() || undefined,
          build_artifact_paths: buildArtifactPaths,
        })
        id = created.id
        toast(t("core:toast.projectAdded", { name: created.name }))
        await refresh()
      } else if (existing) {
        const created = await api.newProject({
          name: n.trim(),
          description: d.trim(),
          worktree: wt,
          default_bot: bot === "none" ? null : bot,
          node: selectedNode,
          path: parent,
          build_artifact_paths: buildArtifactPaths,
        })
        id = created.id
        toast(t("core:toast.projectAdded", { name: created.name }))
        await refresh()
      } else if (preview) {
        const dest = {
          name: n.trim(),
          description: d.trim(),
          worktree: wt,
          default_bot: bot === "none" ? null : bot,
          node: selectedNode,
          parent,
          directory: dir,
          preview,
          build_artifact_paths: buildArtifactPaths,
        }
        const result = await api.setupProject(clone
          ? { ...dest, mode: "clone", remote: remoteUrl.trim(), branch: branch.trim() || undefined }
          : { ...dest, mode: "empty" }, setProgress)
        id = result.id
        toast(t("core:toast.projectAdded", { name: result.name }))
        await refresh()
      }
      if (id && mounted.current) { closeSheet(); go("#/projects/" + id) }
    } catch (e) {
      setError((e as Error).message)
    } finally {
      locked.current = false
      setSubmitting(false)
    }
  }
  return (
    <Dialog open onOpenChange={(o) => !o && !locked.current && closeSheet()}>
      <DialogContent className="max-h-[92vh] gap-4 overflow-y-auto rounded-2xl sm:max-w-[560px]" showCloseButton={!submitting} data-new-project-dialog>
        <DialogHeader><DialogTitle className="type-headline">{t("pages:projects.newProject")}</DialogTitle><DialogDescription className="type-callout">{t("pages:projects.newProjectDesc")}</DialogDescription></DialogHeader>
        <FieldGroup className="gap-4" inert={submitting || drafting}>
          <Field className="gap-1.5">
            <FieldLabel id="pj-mode">{t("pages:projects.setupMode")}</FieldLabel>
            <SegmentedControl aria-labelledby="pj-mode" variant="tray" fullWidth value={mode} onChange={changeMode} options={
              (["existing", "empty", "clone", "portable"] as const).map(value => ({
                value,
                label: t(`pages:projects.setupModes.${value}`),
                disabled: value === "portable" ? !wsOwner : !hasAnyDirNode,
                data: { "data-project-mode": value },
              }))
            } />
            {!wsOwner && <FieldDescription className="type-footnote">{t("pages:projects.setupOwnerOnly")}</FieldDescription>}
            {showNoDirAdminHint && (
              <FieldDescription className="type-footnote" data-setup-local-admin-hint>{t("pages:projects.setupLocalAdminOnly")}</FieldDescription>
            )}
            {admissionFailed && (
              <FieldDescription className="type-footnote text-attention" data-dispatch-nodes-error>{t("pages:projects.nodeAdmissionErrorHint")}</FieldDescription>
            )}
          </Field>

          {needsDir && (
            <Field className="gap-1.5">
              <div className="flex items-center justify-between gap-3">
                <FieldLabel>{t("pages:projects.node")}</FieldLabel>
                <Select align="end" testId="project-node" value={selectedNode} onChange={changeNode} options={nodeOptions} />
              </div>
              {nodeOptions.length > 1 && (
                <FieldDescription className="type-footnote">
                  {hasRepairableRemote ? (
                    <>
                      {t("pages:projects.nodeUnavailableHint")}{" "}
                      <button
                        type="button"
                        className="underline underline-offset-2 text-foreground"
                        onClick={() => { closeSheet(); go(NODES_LIST_HREF) }}
                      >
                        {t("pages:projects.nodes.openNodesPage")}
                      </button>
                    </>
                  ) : hasUnadmittedRemote
                    ? t("pages:projects.nodeSharedWorkspaceHint")
                    : t("pages:projects.nodeHint")}
                </FieldDescription>
              )}
              {hasRepairableRemote && hasUnadmittedRemote && (
                <FieldDescription className="type-footnote">{t("pages:projects.nodeSharedWorkspaceHint")}</FieldDescription>
              )}
              {!showNoDirAdminHint && !canUseSelectedNode && wsOwner && selectedNode === "hub" && (
                <FieldDescription className="type-footnote text-attention" data-setup-local-admin-hint>
                  {t("pages:projects.setupLocalAdminOnly")}
                </FieldDescription>
              )}
            </Field>
          )}

          {(clone || portable) && <>
            <Field className="gap-1.5"><FieldLabel htmlFor="pj-remote">{t("pages:projects.cloneRemote")}</FieldLabel>
              <Input id="pj-remote" className="rounded-lg type-code" autoComplete="off" autoCapitalize="off" spellCheck={false} value={remoteUrl} onChange={(e) => updateRemoteUrl(e.target.value)} placeholder={t("pages:projects.remoteUrlPh")} data-project-remote />
              {urlHasCreds
                ? <FieldDescription role="alert" className="type-footnote text-destructive" data-project-remote-creds-error>{t("pages:projects.remoteUrlCredentials")}</FieldDescription>
                : <FieldDescription className="type-footnote">{t(portable ? "pages:projects.portableHint" : "pages:projects.cloneHint")}</FieldDescription>}</Field>
            <Field className="gap-1.5"><FieldLabel htmlFor="pj-branch">{t(portable ? "pages:projects.defaultBranch" : "pages:projects.cloneBranch")}</FieldLabel>
              <Input id="pj-branch" className="rounded-lg type-code" value={branch} autoCapitalize="off" spellCheck={false} onChange={(e) => { setBranch(e.target.value); setError("") }} placeholder={t("pages:projects.cloneDefault")} data-project-branch /></Field>
          </>}

          {needsDir && canUseSelectedNode && (
            <Field className="gap-1.5"><FieldLabel htmlFor="pj-path">{t(existing ? "pages:projects.dir" : "pages:projects.setupParent")}</FieldLabel>
              <Input id="pj-path" autoFocus className="rounded-lg type-code" value={path} onChange={(e) => pick(e.target.value)} placeholder={existing ? "~/code/my-project" : "~/code"} data-project-path />
              <DirBrowser path={path} node={selectedNode} onPick={pick} onSeen={setSeenGit} onNavigate={closeSheet} />
              <FieldDescription className="type-footnote">{t(existing ? "pages:projects.browseHere" : "pages:projects.setupParentHint")}</FieldDescription>
            </Field>
          )}

          {needsDir && canUseSelectedNode && !existing && <>
            <Field className="gap-1.5"><FieldLabel htmlFor="pj-directory">{t("pages:projects.setupDirName")}</FieldLabel>
              <Input id="pj-directory" className="rounded-lg type-code" value={directory} onChange={(e) => { setDirectory(e.target.value); setError(""); if (!named) setN(e.target.value.trim().slice(0, 40)) }} /></Field>
            <Field className="gap-1.5">
              <div className="flex items-center justify-between gap-2">
                <FieldLabel>{t("pages:projects.setupDestination")}</FieldLabel>
                <Button type="button" size="xs" variant="ghost" disabled={!parent || !dir} onClick={() => { recheck(i => i + 1); setError("") }}>{t("pages:projects.setupRecheck")}</Button>
              </div>
              <div className="min-w-0 rounded-lg border border-border px-3 py-2 type-footnote" aria-live="polite">
                {preview
                  ? <span className="type-code break-all" data-project-preview>{preview}</span>
                  : target && "error" in target
                    ? <span className="text-destructive" data-project-preview-error>{target.error}</span>
                    : <span className="text-muted-foreground">{t(parent && dir ? "pages:projects.setupChecking" : "pages:projects.setupNeedPath")}</span>}
              </div>
            </Field>
          </>}

          <Field className="gap-1.5"><FieldLabel htmlFor="pj-n">{t("pages:projects.name")}</FieldLabel><Input id="pj-n" className="rounded-lg" value={n} maxLength={40} onChange={(e) => { setN(e.target.value); setNamed(true) }} placeholder={t("pages:projects.projectNamePh")} /></Field>
          <Field className="gap-1.5"><div className="flex items-center justify-between"><FieldLabel htmlFor="pj-d">{t("pages:projects.desc")}</FieldLabel>
            {existing && canUseSelectedNode && <Button size="xs" variant="ghost" className="text-muted-foreground" disabled={!parent || drafting} onClick={() => void draft()} data-describe>{drafting ? <Spinner className="size-3" /> : <SparklesIcon />}{t("pages:projects.draft")}</Button>}</div>
            <Textarea id="pj-d" className="min-h-20 rounded-lg" value={d} onChange={(e) => setD(e.target.value)} placeholder={t("pages:projects.projectDescPh")} /></Field>
          <Field orientation="horizontal" className="justify-between"><FieldLabel>{t("pages:projects.defaultBot")}</FieldLabel>
            <Select align="end" value={bot} onChange={setBot} options={[{ v: "none", l: t("pages:projects.bySteve") }, ...Object.keys(st.bots).filter((k) => st.bots[k].on).map((k) => ({ v: k, l: <BotName k={k} /> }))]} /></Field>
          {git && <Field orientation="horizontal" className="justify-between"><div><FieldLabel>{t("pages:projects.worktree")}</FieldLabel>{existing && <FieldDescription className="type-footnote">{t("pages:projects.gitDetected")}</FieldDescription>}</div><Switch checked={wt} onCheckedChange={setWt} /></Field>}
          {canEditArtifactPaths && (
            <Field className="gap-1.5">
              <TagInput
                value={artifacts}
                onChange={setArtifacts}
                max={MAX_PROJECT_ARTIFACT_PATHS}
                label={t("pages:projects.artifactPaths")}
                hint={t("pages:projects.artifactPathsSub")}
                placeholder={t("pages:projects.artifactPathsPh")}
                optional
                normalize={(tag) => tag.trim().replace(/\/+$/, "")}
                validate={(tag) => validateBuildArtifactPath(tag, t)}
                labels={{
                  optional: t("pages:projects.artifactPathsOptional"),
                  more: t("pages:projects.artifactPathsMore"),
                  remove: (tag) => t("pages:projects.artifactPathsRemove", { path: tag }),
                  max: (n) => t("pages:projects.artifactPathsMax", { count: n }),
                  added: (tags) => t("pages:projects.artifactPathsAdded", { paths: tags.join(", ") }),
                }}
              />
            </Field>
          )}
        </FieldGroup>
        {error && <p className="rounded-lg border border-border p-3 type-callout text-destructive" role="alert" data-project-setup-error>{error}</p>}
        {submitting && <div role="status" className="flex items-center gap-2 type-callout text-muted-foreground" data-project-progress>
          <Spinner className="size-4" />
          {clone ? t(`pages:projects.cloneProgress.${progress?.phase ?? "connecting"}`) : t("pages:projects.setupSaving")}
          {progress?.percent != null && <span className="tabular-nums">{progress.percent}%</span>}
        </div>}
        <DialogFooter className="gap-2"><Button variant="outline" disabled={submitting} onClick={closeSheet}>{t("common:action.cancel")}</Button>
          <Button disabled={!ready || submitting || drafting} data-testid="project-go" onClick={() => void submit()}>{t(portable ? "pages:projects.portableCreate" : clone ? "pages:projects.cloneCreate" : "pages:projects.create")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
