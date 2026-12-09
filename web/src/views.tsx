import { DigestBatchCard, DigestRollupCard } from "@/digest/digest-rollup-card"
import { SessionPermission } from "@/approval"
import { api, type BotPlacementError, type RAnnotation } from "@/api"
import { reclaimText } from "@/disk"
import { fmtBytes } from "@/stats/format"
import { useTranscript } from "@/data/transcript"
import { useHubQuery } from "@/data/use-hub-query"
import { useItemState, useViewKinds } from "@/data/sync"
import { proposalsApi } from "@/api/proposals"
import { useItemDetail, useSessionQueue, useShellStore } from "@/store"
import { getItem, getItems, getSession, isMainBotId, itemDisplayStatus } from "@/store"
import { isWorkflowChildItem } from "@/items-hierarchy"
import { VirtualList } from "@/components/virtual-list"
import { itemState } from "@/item-state"
import { clip } from "@/thread/topics"
import { BlockedPlacement, BotProposalCard, DispatchDetails, NodeTargetPicker, PlacementWhy, NO_TEAM, formatDispatchTimeline, useBotTeams, useDispatchNodes } from "@/bot-dispatch"
import { SetSelect } from "@/settings-controls"
import { ItemDebugDialog } from "@/debug-panel"
import { Files } from "@/attach"
import { Markdown } from "@/components/markdown"
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet"
import { Spinner } from "@/components/ui/spinner"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import { Badge } from "@/components/affect/badge-clean"
import { ResizableHandle, ResizablePanel, ResizablePanelGroup } from "@/components/affect/resizable-clean"
import { draftKey, newClientId } from "@/composer-draft"
import { copyText } from "@/lib/clipboard"
import { PlaceMenuItems, usePlaceHub } from "@/workspace-switcher"
import { lazyView } from "@/lazy"
import { ModelPicker } from "@/model-picker"
import { EffortPicker } from "@/effort-picker"
import type { ReasoningEffort } from "@/gen"
import { RuntimeAvailability, RuntimePermissionNotice, RuntimeSelect, RuntimeSetupLink } from "@/runtime-access"
import { AnnRefs } from "@/annotate"
import {
  COMPOSER_REF_FOCUS_DELAY_MS,
  DESKTOP_LG_BREAKPOINT_PX,
  REVIEW_CLOSE_FOCUS_DELAY_MS,
  SUMMARY_RAIL_WIDTH_PX,
  WORKBENCH_PANE_DEFAULT_PCT,
  WORKBENCH_PANE_MAX_PCT,
  WORKBENCH_PANE_MIN_PCT,
  WORKBENCH_STREAM_DEFAULT_PCT,
  WORKBENCH_STREAM_MAX_PCT,
  WORKBENCH_STREAM_MIN_PCT,
} from "@/item-workbench/constants"
import { ItemActionConfirmDialog, type ItemConfirmAction } from "@/item-confirm"
import { ClosedItemCycleComposer, MuseItemStage } from "@/item-workbench/muse-stage"
import { recallItemScroll, rememberItemScroll } from "@/item-workbench/scroll-memory"
import { useDesktopLayout, useItemGit, useItemWorkflow, useWorkbenchState, type ComposerRefAttachment } from "@/item-workbench/state"
import { WorkflowSubtasks } from "@/item-workbench/workflow-subtasks"
import { ParentSynthesisPanel } from "@/item-workbench/parent-synthesis-panel"
import { ItemPeopleProp } from "@/people/item-people"
import { QueuedComment, queuedComments, queueNote, QueueStrip } from "@/queue"
import { homeTilde } from "@/lib/path"
import { NativeIdLine } from "@/resume"
import { ItemStatsRows } from "@/stats/drill"
import { ACC, accKey, botName, closedSt, setDesignGate, accOf, active, addDep, archive, defaultHarness, deleteItem, depsOpen, doFork, handoff, hm, importSessions, it, itemThread, link, loadItem, loadLocalSessions, markDone, newItem, patchItem, reassign, rmDep, runtimeName, saveGoal, setAcc, actOnItem, setTags, setKind, kindOf, kindTags, isKind, DOMAIN_CATS, st, star, startItemCycle, supp, tag, tagCatLabel, tagDesc, tagLabel, threadFollow, tm, toast, type Item, type Out, type Reply } from "@/store"
import { BotName, closeSheet, Empty, getTheme, go, Group, ItemNo, KindTag, Meta, openSheet, Page, Pill, Row, SectionLabel, Status, StatusDot, Strip, Tags, Chevron, Panel, Section, Tile } from "@/ui"
import { disambiguateActors, formatActorName, memberActor, resolveActor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"
import { useMe } from "@/mine"
import { Composer, type ComposerHandle } from "@/composer"
import { ReplyBlock, SessionBlock } from "@/thread/transcript"
import { ChoiceCards, dueLabel, ProjectChip, Select } from "@/view-shared"
import { cn } from "cn"
import { t as tr, useT } from "@/i18n"
import { dayHeading, hm as clock, num } from "@/i18n/format"
import { ArchiveIcon, ArrowRightLeftIcon, BanIcon, BookOpenIcon, BotIcon, CalendarIcon, ChartNoAxesColumnIcon, CheckIcon, ChevronRightIcon, ChevronsUpDownIcon, CircleCheckIcon, ContactRoundIcon, FolderIcon, GitPullRequestIcon, HardDriveIcon, LinkIcon, ListIcon, LockIcon, MailIcon, MessageSquareIcon, MessagesSquareIcon, MoreHorizontalIcon, PanelRightIcon, PauseIcon, PencilIcon, PlayIcon, PlusIcon, RotateCcwIcon, SettingsIcon, ShieldCheckIcon, SquareTerminalIcon, StarIcon, SunMoonIcon, TrashIcon, XIcon, ZapIcon, UploadIcon, NewspaperIcon, WorkflowIcon } from "lucide-react"
import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from "react"
export { ChoiceCards,ItemRowExport,Select } from "@/view-shared"
const RelationGraph = lazyView(() => import("@/graph").then((m) => ({ default: m.RelationGraph })))
const GraphLegend = lazyView(() => import("@/graph").then((m) => ({ default: m.GraphLegend })))
const CollapsedSummaryRail = lazyView(() => import("@/item-workbench/summary-rail").then((m) => ({ default: m.CollapsedSummaryRail })))
const RightWorkbench = lazyView(() => import("@/item-workbench/workbench").then((m) => ({ default: m.RightWorkbench })))
const ItemPlanView = lazyView(() => import("@/item-workbench/plan-pane").then((m) => ({ default: m.ItemPlanView })))
const WorkflowWorkbenchPane = lazyView(() => import("@/item-workbench/workflow-pane").then((m) => ({ default: m.WorkflowWorkbenchPane })))
const GitWorkbenchPane = lazyView(() => import("@/item-workbench/git-pane").then((m) => ({ default: m.GitWorkbenchPane })))
const OutputsWorkbenchPane = lazyView(() => import("@/item-workbench/outputs-pane").then((m) => ({ default: m.OutputsWorkbenchPane })))
const EmbeddedOutputPreview = lazyView(() => import("@/item-workbench/outputs-pane").then((m) => ({ default: m.EmbeddedOutputPreview })))
const DepsWorkbenchPane = lazyView(() => import("@/item-workbench/deps-pane").then((m) => ({ default: m.DepsWorkbenchPane })))
import { totalItemRelations } from "@/item-workbench/relations-count"

/* priority is stored as these ASCII codes; only its labels are translated (due presets: dueLabel in view-shared; acceptance modes: ACC in the store) */
const PRI_LABEL = { high: "views:item.priHigh", medium: "views:item.priMid", low: "views:item.priLow" } as const
/** the label of a stored value, or the value itself when it is not one of ours (a due date the Hub wrote, say) */
const labelOf = <M extends Record<string, Parameters<typeof tr>[0]>>(m: M, v: string): string => (v in m ? String(tr(m[v as keyof M] as any)) : v)

const openNode = (n: { k: string; id: string }) => go((n.k === "item" ? "#/items/" : n.k === "proj" ? "#/projects/" : "#/sessions/") + n.id)

function Modal({ open, title, desc, children, footer, wide }: { open: boolean; title: string; desc?: string; children: ReactNode; footer?: ReactNode; wide?: boolean }) {
  return (
    <Dialog open={open} onOpenChange={(o) => !o && closeSheet()}>
      <DialogContent className={cn("gap-4 rounded-2xl", wide ? "sm:max-w-[960px]" : "sm:max-w-[480px]")}>
        <DialogHeader><DialogTitle className="type-headline">{title}</DialogTitle>{desc && <DialogDescription className="type-callout">{desc}</DialogDescription>}</DialogHeader>
        {children}
        {footer && <DialogFooter className="gap-2">{footer}</DialogFooter>}
      </DialogContent>
    </Dialog>
  )
}
export function HandoffDialog({ item, session }: { item: string; session?: string }) {
  const t = useT()
  useShellStore()
  const i = getItem(item)
  const prev = (session ? getSession(session) : undefined) ?? (i ? active(i) ?? getSession(i.ss[i.ss.length - 1] ?? "") : undefined)
  const curBot = prev?.b ?? i?.b ?? "steve"
  const curHarness = prev?.harness ?? st.bots[curBot]?.harness ?? defaultHarness()
  const enabledBots = Object.keys(st.bots).filter((k) => st.bots[k].on)
  const [mode, setMode] = useState<"same" | "harness" | "bot">("same")
  const [bot, setBot] = useState(() => enabledBots.find((k) => k !== curBot) ?? curBot)
  const [harness, setHarness] = useState(curHarness)
  const [model, setModel] = useState("")
  const [effort, setEffort] = useState<ReasoningEffort>("default")
  const [makeDefault, setMakeDefault] = useState(false)
  const [busy, setBusy] = useState(false)
  const [placementError, setPlacementError] = useState<BotPlacementError>()
  useEffect(() => setPlacementError(undefined), [mode, bot, harness, model, effort, makeDefault])
  if (!i) return null
  const nextBotId = mode === "bot" ? bot : curBot
  const mainBotDefaultLocked = !st.owner && isMainBotId(nextBotId)
  const activeHarness = mode === "bot" ? (st.bots[bot]?.harness ?? curHarness) : mode === "harness" ? harness : curHarness
  const canSubmit = !busy && (mode === "same" || (mode === "harness" ? !!harness : !!st.bots[bot]))
  const showDefaultCheck = mode === "harness" || (mode === "same" && (!!model || effort !== "default"))
  const submit = async () => {
    setPlacementError(undefined)
    setBusy(true)
    const eff = effort !== "default" ? { effort } : {}
    const allowDefault = showDefaultCheck && makeDefault && !mainBotDefaultLocked
    const choice = mode === "same"
      ? { ...(model ? { model } : {}), ...eff, ...(allowDefault ? { make_bot_default: true } : {}) }
      : mode === "harness"
        ? { harness, ...(model ? { model } : {}), ...eff, ...(allowDefault ? { make_bot_default: true } : {}) }
        : { bot, ...(model ? { model } : {}), ...eff }
    const next = await handoff({ item, session }, choice, setPlacementError)
    setBusy(false)
    if (next) {
      closeSheet()
      if (session) go("#/sessions/" + next)
    }
  }
  return (
    <Modal open title={t("views:handoff.title")} desc={t("views:handoff.desc")}
      footer={<><Button variant="outline" onClick={closeSheet}>{t("common:action.cancel")}</Button><Button data-testid="handoff-go" disabled={!canSubmit} onClick={() => void submit()}>{busy && <Spinner className="size-3.5" />}{t("views:handoff.go")}</Button></>}>
      <FieldGroup className="gap-4">
        {prev && <div className="rounded-lg bg-muted px-3.5 py-2.5 type-footnote text-muted-foreground" data-handoff-from>
          {t("views:handoff.current", { n: prev.n, harness: runtimeName(prev.harness ?? "") ?? prev.harness ?? prev.h ?? "", model: prev.m ? ` · ${prev.m}` : "" })}
        </div>}
        <Field><FieldLabel>{t("views:handoff.mode")}</FieldLabel>
          <ChoiceCards value={mode} onChange={(v) => { setMode(v); setModel(""); setMakeDefault(false) }} cols={1} options={[
            { v: "same", t: t("views:handoff.same"), d: t("views:handoff.sameDesc") },
            { v: "harness", t: t("views:handoff.harness"), d: t("views:handoff.harnessDesc") },
            ...(enabledBots.length > 1 ? [{ v: "bot" as const, t: t("views:handoff.bot"), d: t("views:handoff.botDesc") }] : []),
          ]} /></Field>
        {mode === "harness" && <Field><FieldLabel>{t("views:handoff.chooseHarness")}</FieldLabel>
          <RuntimeSelect testId="handoff-harness" value={harness} onChange={(h) => { setHarness(h); setModel("") }} />
          {harness && <RuntimeAvailability harness={harness} />}</Field>}
        {mode === "bot" && <Field><FieldLabel>{t("views:handoff.chooseBot")}</FieldLabel>
          <SetSelect wide testId="handoff-bot" label={t("views:handoff.chooseBot")} value={bot} onChange={(k) => { setBot(k); setModel("") }}
            options={enabledBots.map((k) => ({ v: k, l: `${st.bots[k].n} · ${runtimeName(st.bots[k].harness) ?? st.bots[k].harness}` }))} /></Field>}
        {activeHarness && <Field><FieldLabel>{t("views:handoff.chooseModel")}</FieldLabel>
          <ModelPicker field testId="handoff-model" harness={activeHarness} value={model} onChange={setModel} allowDefault defaultLabel={t("views:handoff.modelDefault")} /></Field>}
        {activeHarness && <Field><FieldLabel>{t("views:handoff.chooseEffort")}</FieldLabel>
          <EffortPicker wide testId="handoff-effort" label={t("views:handoff.chooseEffort")} harness={activeHarness} model={model || null} value={effort} defaultLabel={t("views:handoff.effortInherit")} onChange={setEffort} /></Field>}
        {showDefaultCheck && <label
          className={cn("flex items-start gap-2.5 type-callout", mainBotDefaultLocked ? "cursor-not-allowed opacity-80" : "cursor-pointer")}
          data-handoff-make-default
          data-locked={mainBotDefaultLocked ? "true" : undefined}
        >
          <Checkbox
            checked={makeDefault && !mainBotDefaultLocked}
            disabled={mainBotDefaultLocked}
            onCheckedChange={(v) => { if (!mainBotDefaultLocked) setMakeDefault(!!v) }}
            className="mt-0.5"
          />
          <span className="min-w-0 flex-1">
            <span className="block">{t("views:handoff.makeBotDefault", { bot: st.bots[nextBotId]?.n ?? nextBotId })}</span>
            <span
              className="block type-footnote text-muted-foreground"
              data-handoff-make-default-note={mainBotDefaultLocked ? "owner-only" : undefined}
            >
              {mainBotDefaultLocked
                ? t("views:handoff.makeBotDefaultOwnerOnly", { bot: st.bots[nextBotId]?.n ?? nextBotId })
                : t("views:handoff.makeBotDefaultDesc")}
            </span>
          </span>
        </label>}
        {placementError && <BlockedPlacement blocked={placementError.blocked} />}
      </FieldGroup>
    </Modal>
  )
}
export function ForkDialog({ k, at }: { k: string; at?: number }) {
  const t = useT(), data = useTranscript(k)
  const s = getSession(k), seq = at ?? data?.newest
  const turn = data?.turns.findLast((turn) => seq != null && turn.start <= seq)
  const said = turn?.ev.findLast((e, i) => turn.seqs[i] <= seq! && ["u", "a", "ask"].includes(e[0]) && typeof e[1] === "string" && e[1].trim())?.[1] as string | undefined
  const [mode, setMode] = useState<"item" | "sess">("item"), [g, setG] = useState(""), [busy, setBusy] = useState(false)
  if (!s) return null
  return (
    <Modal open title={t("views:fork.title")} desc={t("views:fork.desc")}
      footer={<><Button variant="outline" onClick={closeSheet}>{t("common:action.cancel")}</Button><Button data-testid="fork-go" disabled={busy || seq == null} onClick={async () => { setBusy(true); const to = await doFork(k, seq!, g.trim(), mode === "sess"); closeSheet(); go(to) }}>{busy && <Spinner className="size-3.5" />}{t("views:fork.go")}</Button></>}>
      {said && <div className="line-clamp-3 rounded-lg bg-muted px-3.5 py-2.5 type-callout text-muted-foreground" data-fork-quote>{said}</div>}
      <FieldGroup className="gap-4">
        <Field><FieldLabel>{t("views:fork.as")}</FieldLabel>
          <ChoiceCards value={mode} onChange={setMode} cols={s.item ? 2 : 1} options={[{ v: "item", t: t("views:fork.asItem"), d: t("views:fork.asItemDesc") }, ...(s.item ? [{ v: "sess" as const, t: t("views:fork.asSess"), d: t("views:fork.asSessDesc") }] : [])]} /></Field>
        <Field><FieldLabel htmlFor="fork-goal">{t("views:fork.goal")}</FieldLabel>
          <Textarea id="fork-goal" className="min-h-20 rounded-lg" placeholder={t("views:fork.goalPlaceholder")} value={g} onChange={(ev) => setG(ev.target.value)} /></Field>
      </FieldGroup>
    </Modal>
  )
}
export function NewItemDialog({ project: pre, bot: preBot }: { project?: string; bot?: string } = {}) {
  useShellStore()
  const t = useT()
  const [g, setG] = useState(""), [mode, setMode] = useState<"start" | "propose">("start"), [bot, setBot] = useState(preBot ?? "auto"), [proj, setProj] = useState(pre ?? "auto"), [busy, setBusy] = useState(false)
  const { data: teams } = useBotTeams()
  const { data: dispatchNodes } = useDispatchNodes()
  const [placementError, setPlacementError] = useState<BotPlacementError>()
  const [node, setNode] = useState<string | null>(null)
  const [nodeTags, setNodeTags] = useState<string[]>([])
  const [specialties, setSpecialties] = useState("")
  const requiredSpecialties = specialties.split(/[,\uFF0C]/u).map(tag => tag.trim()).filter(Boolean)
  const validTags = requiredSpecialties.length <= 12 && requiredSpecialties.every(tag => tag.length <= 48)
  const [team, setTeam] = useState("")
  useEffect(() => setPlacementError(undefined), [g, bot, proj, mode, team, specialties, node, nodeTags])
  const activeTeam = teams?.teams.find(v => v.id === (team || teams.default))
  const teamMembers = Object.keys(st.bots).filter(k => !st.bots[k].main && st.bots[k].on && (!activeTeam || activeTeam.members.some(m => m.bot === k)))
  const allowed = Object.keys(st.bots).filter(k => st.bots[k].on && (st.bots[k].main || !activeTeam || activeTeam.members.some(m => m.bot === k)))
  const target = bot
  const selected = st.bots[target]
  // The execution target is resolved by the backend. Hub-local probes cannot admit or reject it.
  // A proposal creates a decision, without opening a session.
  const canSubmit = validTags && (target === "auto" || !!selected)
  /* one send idempotency key while the form stays the same: a retry after a lost answer makes no second item */
  const sendKey = useRef<{ form: string; id: string } | null>(null)
  const clientId = () => {
    const form = JSON.stringify([g.trim(), target, proj, mode, team, requiredSpecialties, node, nodeTags])
    if (sendKey.current?.form !== form) sendKey.current = { form, id: newClientId() }
    return sendKey.current.id
  }
  return (
    <Modal open title={t("views:newItem.title")} desc={t("views:newItem.desc")}
      footer={<><Button variant="outline" onClick={closeSheet}>{t("common:action.cancel")}</Button><Button data-testid="new-go" disabled={!g.trim() || busy || !canSubmit} onClick={async () => {
        setPlacementError(undefined)
        setBusy(true); const id = await newItem(g.trim(), target === "auto" ? undefined : target, proj === "auto" ? undefined : proj === "none" ? null : proj, mode, clientId(), team || undefined, { requiredSpecialties, node, nodeTags: node ? [] : nodeTags, blocked: setPlacementError })
        setBusy(false); if (id) { closeSheet(); go("#/items/" + id) } }}>{busy && <Spinner className="size-3.5" />}{t("views:newItem.create")}</Button></>}>
      <FieldGroup className="gap-4">
        <Field><FieldLabel htmlFor="new-goal">{t("views:newItem.goal")}</FieldLabel><Textarea id="new-goal" autoFocus className="min-h-24 rounded-lg" placeholder={t("views:newItem.goalPlaceholder")} value={g} onChange={(e) => setG(e.target.value)} /></Field>
        {!!teams?.teams.length && <Field><FieldLabel>{t("manage:dispatch.teams")}</FieldLabel><SetSelect wide testId="new-item-team" label={t("manage:dispatch.teams")} value={team || "default"}
          options={[{ v: "default", l: t("manage:dispatch.useDefault", { name: teams.teams.find(v => v.id === teams.default)?.name ?? t("manage:dispatch.noTeam") }) }, { v: NO_TEAM, l: t("manage:dispatch.noTeam") }, ...teams.teams.map(v => ({ v: v.id, l: v.name }))]}
          onChange={v => { setTeam(v === "default" ? "" : v); setBot("auto") }} /></Field>}
        {activeTeam && !teamMembers.length && <p role="status" className="type-footnote text-attention">{t("manage:dispatch.noMembers")}</p>}
        <div className="grid grid-cols-2 gap-3">
          <Field><FieldLabel>{t("views:newItem.bot")}</FieldLabel><Select testId="new-bot" value={target} onChange={setBot} options={[{ v: "auto", l: t("views:newItem.auto") }, ...[...new Set([...allowed, ...(selected ? [target] : [])])].map((k) => ({ v: k, l: <span><BotName k={k} />{st.bots[k].main ? ` · ${t("manage:dispatch.coordinator")}` : ""} · {runtimeName(st.bots[k].harness) ?? st.bots[k].harness}</span> }))]} /></Field>
          <Field><FieldLabel>{t("views:newItem.project")}</FieldLabel><Select testId="new-project" value={proj} onChange={setProj} options={[{ v: "auto", l: t("views:newItem.auto") }, ...st.projects.map((p) => ({ v: p.id, l: p.name })), { v: "none", l: t("views:newItem.noProject") }]} /></Field>
        </div>
        {((dispatchNodes?.nodes.length ?? 0) > 1 || (dispatchNodes?.tags.length ?? 0) > 0 || node !== null || nodeTags.length > 0) ? (
          <Field>
            <FieldLabel>{t("views:newItem.node")}</FieldLabel>
            <NodeTargetPicker
              node={node}
              tags={nodeTags}
              onChange={(next) => { setNode(next.node); setNodeTags(next.tags) }}
              nodes={dispatchNodes?.nodes ?? []}
              availableTags={dispatchNodes?.tags ?? []}
              disabled={busy}
              testId="new-item"
            />
          </Field>
        ) : null}
        <Field><FieldLabel htmlFor="new-specialties">{t("manage:dispatch.requiredSpecialties")}</FieldLabel><Input id="new-specialties" value={specialties} onChange={e => setSpecialties(e.target.value)} placeholder={t("manage:dispatch.specialtyPlaceholder")} /></Field>
        {placementError && <BlockedPlacement blocked={placementError.blocked} />}
        {placementError?.proposal && <BotProposalCard key={placementError.proposal.id} proposal={placementError.proposal} onClose={() => setPlacementError(undefined)} />}
        {selected && <><RuntimeAvailability harness={selected.harness} /><RuntimePermissionNotice harness={selected.harness} mode={selected.permMode} /></>}
        {!selected && <div className="type-footnote text-muted-foreground"><p>{t("shell:runtimeSetup.chooseBot")} · {t("shell:runtimeSetup.targetPending")}</p><RuntimeSetupLink /></div>}
        <Field><FieldLabel>{t("views:newItem.mode")}</FieldLabel><ChoiceCards value={mode} onChange={setMode} options={[{ v: "start", t: t("views:newItem.start"), d: t("views:newItem.startDesc") }, { v: "propose", t: t("views:newItem.propose"), d: t("views:newItem.proposeDesc") }]} /></Field>
      </FieldGroup>
    </Modal>
  )
}
export function GraphDialog({ k }: { k: string }) {
  const t = useT()
  return <Modal open wide title={t("views:graph.title")}><GraphLegend /><RelationGraph focus={k} scope="comp" height={520} onOpen={(n) => { closeSheet(); openNode(n) }} /></Modal>
}
export function LinkDialog({ k }: { k: string }) {
  useViewKinds(["item", "session", "decision"])
  const t = useT()
  return (
    <Modal open title={t("views:link.title")} desc={t("views:link.desc")}>
      <Group>{getItems().filter((i) => !closedSt(i.st)).map((i) => (
        <Row key={i.id} title={i.t} onClick={() => { link(k, i.id); closeSheet() }}><Status s={itemDisplayStatus(i)} /></Row>
      ))}</Group>
    </Modal>
  )
}
/* ═════════ 事项详情 ═════════ */
/** runs of `quiet` rows (two or more in a row) as arrays, to be folded; everything else as it is */
function foldProcess<T>(rows: T[], quiet: (x: T) => boolean): (T | T[])[] {
  const out: (T | T[])[] = []
  for (let n = 0; n < rows.length;) {
    let m = n
    while (m < rows.length && quiet(rows[m])) m++
    if (m - n >= 2) { out.push(rows.slice(n, m)); n = m } else { out.push(rows[n]); n++ }
  }
  return out
}
/** an activity line's time under its day heading: the clock only, when the moment is known */
const when = (e: any[]) => typeof e[8] === "number" ? clock(e[8]) : e[2]
/** activity in days: each day's heading and its rows; a row without a moment (a session, a reply) stays in the day
 * before it */
function byDay<T extends { e: any[] }>(groups: (T | T[])[]): [string, (T | T[])[]][] {
  const out: [string, (T | T[])[]][] = []
  for (const g of groups) {
    const ts = (Array.isArray(g) ? g[0] : g).e[8]
    const day = typeof ts === "number" ? dayHeading(ts) : out.at(-1)?.[0] ?? ""
    if (out.at(-1)?.[0] !== day) out.push([day, []])
    out.at(-1)![1].push(g)
  }
  return out
}
/** Short timelines stay flat in the DOM (and preserve direct-child queries in small fixtures); longer logs window with VirtualList. */
const WORKLOG_VIRTUALIZE_THRESHOLD = 40
type WorklogEntry = { e: any[]; n: number }
type WorklogRow =
  | { id: string; kind: "day"; day: string; first: boolean }
  | { id: string; kind: "run"; items: WorklogEntry[] }
  | { id: string; kind: "entry"; item: WorklogEntry }

function estimateWorklogRow(row: WorklogRow): number {
  if (row.kind === "day") return row.first ? 24 : 44
  if (row.kind === "run") return 32
  const k = row.item.e[0]
  if (k === "me") return 88
  if (k === "sess") return 44
  if (k === "reply") return 96
  return 28
}

/* a folded run of process lines: how many and the latest one; opens in place */
function ProcessRun({ count, last, nodes, renderChildren }: { count: number; last: any[]; nodes?: readonly { id: string; name: string }[]; renderChildren: () => ReactNode }) {
  const t = useT(), [open, setOpen] = useState(false)
  const preview = last[0] === "dispatch" ? formatDispatchTimeline(String(last[1] ?? ""), t, nodes) : String(last[1] ?? "")
  return <Collapsible open={open} onOpenChange={setOpen} data-process-run={count}>
    <CollapsibleTrigger className="flex w-full min-w-0 items-center gap-2 py-1 text-left type-footnote text-muted-foreground hover:text-foreground">
      <span className="flex size-5 shrink-0 items-center justify-center"><ChevronRightIcon className={cn("size-3.5 transition-transform duration-180 ease-(--ease-out)", open && "rotate-90")} /></span>
      <span className="shrink-0">{t("views:itemState.process", { count })}</span>
      <span className={cn("min-w-0 truncate text-tertiary transition-opacity duration-180", open && "opacity-0")}>· {clip(preview, 120)}</span>
      <span className="ml-auto shrink-0 tabular-nums text-tertiary">{when(last)}</span>
    </CollapsibleTrigger>
    <CollapsibleContent className="ml-2.5 border-l pl-2">{open && renderChildren()}</CollapsibleContent>
  </Collapsible>
}
/* a long goal (a pasted brief) folds to its first lines so the page still opens on what is happening */
function GoalText({ text, children, after }: { text: string; children: ReactNode; after?: ReactNode }) {
  const t = useT()
  const inner = useRef<HTMLDivElement>(null), box = useRef<HTMLDivElement>(null)
  /* the text's full height, measured on the text itself so a clamped box still learns when it grows */
  const [open, setOpen] = useState(false), [full, setFull] = useState(0)
  const [fold, setFold] = useState({ at: GOAL_LINE_PX * GOAL_FOLD_LINES, cut: true })
  useEffect(() => { setOpen(false) }, [text])
  useEffect(() => {
    const el = inner.current
    if (!el) return
    /* the goal opens on its first lines (the title already names the item); an opening paragraph shorter than that
     * folds at its end, so the fold never stops partway into the heading after it. Measured from the clipping box, so
     * a margin collapsing through the text is counted; a goal that opens with a heading keeps the plain line fold */
    const measure = () => {
      setFull(el.scrollHeight)
      const first = el.querySelector(GOAL_BLOCKS)
      const line = parseFloat(getComputedStyle(first ?? el).lineHeight) || GOAL_LINE_PX
      const most = Math.ceil(line * GOAL_FOLD_LINES)
      const top = (box.current ?? el).getBoundingClientRect().top
      const lead = first?.tagName === "P" ? first.getBoundingClientRect().bottom - top : 0
      setFold(lead >= line && lead < most ? { at: Math.ceil(lead), cut: false } : { at: most, cut: true })
    }
    measure()
    const ro = new ResizeObserver(measure); ro.observe(el)
    return () => ro.disconnect()
  }, [text])
  const long = full > fold.at + 1
  return <>
    {/* opening and closing ease the height between the fold and the measured text, like every other collapse; a fold
     *  inside a paragraph fades its last line, one at a paragraph's end does not need to */}
    <div className={cn("overflow-hidden transition-[max-height] duration-260 ease-(--ease-out)", !open && long && fold.cut && "[mask-image:linear-gradient(to_bottom,black_60%,transparent)]")}
      style={{ maxHeight: open && full ? full : fold.at }} ref={box} data-goal-text>
      <div ref={inner}><Markdown text={text} className="type-body text-foreground/80" /></div>
    </div>
    <div className="mt-1.5 flex items-center gap-3 type-footnote text-muted-foreground">
      {(long || open) && <button type="button" className="hover:text-foreground" onClick={() => setOpen(!open)} aria-expanded={open} data-goal-more>{open ? t("views:item.goalLess") : t("views:item.goalMore")}</button>}
      {children}
    </div>
    {after}
  </>
}
/** how many lines of the goal show folded, and the body line height to assume before the text is measured */
const GOAL_FOLD_LINES = 2
const GOAL_LINE_PX = 22
const GOAL_BLOCKS = "p, h1, h2, h3, h4, h5, h6, ul, ol, pre, blockquote, table"
function Prop({ label, children, top }: { label: string; children: ReactNode; top?: boolean }) {
  return <><dt className={cn("pt-1.5 type-callout text-muted-foreground", top && "pt-1")}>{label}</dt><dd className="min-w-0 type-callout text-foreground">{children}</dd></>
}
/* add a tag: search existing ones by name, category or description; create a new one when nothing fits */
function TagPicker({ i }: { i: Item }) {
  const t = useT()
  const [q, setQ] = useState("")
  const has = new Set(i.tags ?? [])
  const xs = st.tags.filter((x) => !isKind(x) && !has.has(x.id) && (!q || [x.name, tagLabel(x), x.cat, x.desc, tagDesc(x)].some((v) => v.toLowerCase().includes(q.toLowerCase()))))
  const domain = (i.tags ?? []).filter((x) => !isKind(tag(x)))
  return (
    <DropdownMenu onOpenChange={(o) => !o && setQ("")}>
      <DropdownMenuTrigger render={<button type="button" className="self-start type-footnote text-muted-foreground hover:text-foreground" data-add-tag />}>{domain.length ? t("views:item.addMore") : t("views:item.addNone")}</DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="max-h-80 w-72">
        <div className="p-1"><Input autoFocus className="h-8 rounded-md type-callout" placeholder={t("views:item.tagSearch")} value={q} onChange={(e) => setQ(e.target.value)} onKeyDown={(e) => e.stopPropagation()} data-tag-search /></div>
        {DOMAIN_CATS.map((c) => { const g = xs.filter((x) => x.cat === c); return g.length ? <div key={c}><div className="px-2 pb-1 pt-2 type-label text-tertiary">{tagCatLabel(c)}</div>
          {g.map((x) => <DropdownMenuItem key={x.id} onClick={() => setTags(i.id, [...(i.tags ?? []), x.id])} data-tag-opt={x.name} className="flex-col items-start gap-0"><span className="type-callout">{tagLabel(x)}</span><span className="line-clamp-1 type-footnote text-muted-foreground">{tagDesc(x)}</span></DropdownMenuItem>)}</div> : null })}
        {!xs.length && <div className="px-2 py-2 type-footnote text-muted-foreground">{t("views:item.tagNoMatch")}</div>}
        <DropdownMenuSeparator />
        <DropdownMenuItem onClick={() => openSheet("tag", { item: i.id, name: q })} data-new-tag><PlusIcon />{q ? t("views:item.newTagNamed", { name: q }) : t("views:item.newTag")}</DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
type MobileItemTab = "live" | "workflow" | "git" | "outputs" | "deps"

function ItemProperties({
  i,
  dependents,
  onNavigateSession,
}: {
  i: Item
  dependents: Item[]
  onNavigateSession: () => void
}) {
  const t = useT()
  return (
    <>
      <dl className="grid grid-cols-[minmax(64px,max-content)_minmax(0,1fr)] items-start gap-x-3 gap-y-2.5 [&_[data-select]]:-ml-2">
        <Prop label={t("views:item.propBot")}><Select quiet testId="bot" value={i.b} placeholder={!i.b ? t("manage:dispatch.chooseBot") : undefined} onChange={(k) => reassign(i.id, k)} options={Object.keys(st.bots).filter((k) => st.bots[k].on || k === i.b).map((k) => ({ v: k, l: st.bots[k].main ? <span><BotName k={k} /> · {t("manage:dispatch.coordinator")}</span> : <BotName k={k} /> }))} />
          {/* why Steve chose it (the team and the reasoning), one click away; an out-of-the-ordinary placement is on the
           *  status line instead */}
          {(i.dispatch?.team || i.placement) && i.placement?.reason !== "coordinator_deferred" && (
            <details className="type-footnote text-muted-foreground" data-item-dispatch-why>
              <summary className="cursor-pointer select-none list-none text-tertiary hover:text-foreground [&::-webkit-details-marker]:hidden">{t("views:item.dispatchWhy")}</summary>
              <div className="mt-1 border-l border-border/60 pl-2"><DispatchDetails dispatch={i.dispatch} placement={i.placement} /></div>
            </details>
          )}</Prop>
        {/* a session per line: its number and state (the Bot only when it is not the item's), the harness and model under
         *  it opening the permission it runs with, where it was placed and its native id */}
        <Prop label={t("views:item.propSessions")}>
          <div className="flex min-w-0 flex-col gap-2 pt-1">
            {i.ss.length ? i.ss.map((k) => {
              const s = getSession(k)
              return (
                <div key={k} className="flex min-w-0 flex-col" data-item-session={k}>
                  <a href={"#/sessions/" + k} onClick={onNavigateSession} className="flex min-w-0 items-center gap-1.5 hover:underline">
                    <span className="shrink-0 tabular-nums">#{s?.n ?? "—"}</span>
                    {s?.b && s.b !== i.b && <><ActorAvatar actorId={s.b} size={14} /><span className="min-w-0 truncate">{botName(s.b)}</span></>}
                    {s && <Status s={s.st} sess className="shrink-0 type-footnote" />}
                  </a>
                  <details className="type-footnote text-muted-foreground" data-item-session-details>
                    <summary className="flex min-w-0 cursor-pointer select-none list-none items-center gap-1 text-tertiary hover:text-foreground [&::-webkit-details-marker]:hidden">
                      <span className="min-w-0 truncate">{s ? hm(s) : t("views:item.sessionTechDetails")}</span>
                    </summary>
                    <div className="mt-1 flex flex-col gap-1 border-l border-border/60 pl-2">
                      <SessionPermission id={k} />
                      {s?.placement && <PlacementWhy value={s.placement} />}
                      <NativeIdLine k={k} label="ID" />
                    </div>
                  </details>
                </div>
              )
            }) : <span className="text-muted-foreground">{t("common:state.empty")}</span>}
          </div>
        </Prop>
        <ItemStatsRows id={i.id} render={(u, time, timeTitle, href) => <><Prop label={t("views:item.propUsage")}><a href={href} className="block pt-1 hover:underline" data-item-usage>{u}</a></Prop><Prop label={t("views:item.propTime")}><a href={href} title={timeTitle} className="block pt-1 hover:underline" data-item-time>{time}</a></Prop></>} />
        <Prop label={t("views:item.propProject")}><Select quiet testId="project" value={i.project ?? "none"} onChange={(v) => patchItem(i.id, { project: v === "none" ? null : v })} options={[{ v: "none", l: t("common:state.none") }, ...st.projects.map((p) => ({ v: p.id, l: p.name }))]} />
          {i.projNext && <div className="type-footnote text-muted-foreground">{t("views:item.projNext")}</div>}</Prop>
      </dl>
      <Collapsible className="mt-3">
        <CollapsibleTrigger className="group/more flex items-center gap-1 type-callout text-muted-foreground hover:text-foreground" data-more-props><ChevronRightIcon className="size-3.5 transition-transform duration-180 group-data-[panel-open]/more:rotate-90" />{t("views:itemState.moreProps")}</CollapsibleTrigger>
        <CollapsibleContent>
          <dl className="grid grid-cols-[minmax(64px,max-content)_minmax(0,1fr)] items-start gap-x-3 gap-y-2.5 pt-3 [&_[data-select]]:-ml-2">
            <ItemPeopleProp id={i.id} Prop={Prop} />
            <Prop label={t("views:item.propKind")}><Select quiet testId="kind" value={kindOf(i) ?? ""} onChange={(k) => setKind(i.id, k)} options={[{ v: "", l: t("views:item.kindUncategorized") }, ...kindTags().map((x) => ({ v: x.id, l: <KindTag id={x.id} className="border-0 bg-transparent px-0" /> }))]} />{kindOf(i) && tag(kindOf(i)!) && <div className="type-footnote text-muted-foreground">{tagDesc(tag(kindOf(i)!)!)}</div>}</Prop>
            <Prop label={t("views:item.propTags")}><div className="flex flex-col gap-1.5 pt-1" data-item-tags>
              <Tags ids={(i.tags ?? []).filter((x) => !isKind(tag(x)))} onRemove={(id) => setTags(i.id, (i.tags ?? []).filter((x) => x !== id))} />
              <TagPicker i={i} /></div></Prop>
            <Prop label={t("views:item.propPri")}><Select quiet testId="pri" value={i.pri ?? "medium"} onChange={(v) => patchItem(i.id, { pri: v as Item["pri"] })} options={["high", "medium", "low"].map((v) => ({ v, l: labelOf(PRI_LABEL, v) }))} /></Prop>
            <Prop label={t("views:item.propDue")}><Select quiet testId="due" value={i.due ?? "无"} onChange={(v) => patchItem(i.id, { due: v === "无" ? undefined : v })} options={[...new Set(["无", i.due ?? "无", "今天 18:00", "明天", "周五", "下周一"])].map((v) => ({ v, l: dueLabel(v) }))} /></Prop>
            <Prop label={t("views:item.propAcc")}><Select quiet testId="acc" value={accKey(i.acc)} onChange={(v) => setAcc(i.id, v)} options={["inherit", "manual", "auto"].map((k) => ({ v: k, l: ACC[k] }))} />{accKey(i.acc) === "inherit" && <div className="type-footnote text-muted-foreground">{t("views:item.accEffective", { mode: accOf(i) })}</div>}</Prop>
            {/* Q1: off unless the owner turns it on; others see it, switched by nobody but the owner */}
            <Prop label={t("views:item.propDesignGate")}><label className="flex items-center gap-2 pt-1" data-design-gate><Switch size="sm" checked={!!i.designGate} disabled={!st.owner} onCheckedChange={(v) => setDesignGate(i.id, v)} aria-label={t("views:item.propDesignGate")} /></label>
              <div className="type-footnote text-muted-foreground">{t(st.owner ? "views:item.designGateHint" : "views:item.designGateOwnerOnly")}</div></Prop>
            <Prop label={t("views:item.propDeps")}>
              <div className="flex flex-col gap-1 pt-1" data-deps>
                {(i.deps || []).filter(getItem).map((d) => { const x = it(d); return (
                  <div key={d} className="group/dep flex items-center gap-2"><StatusDot s={x.st} /><a href={"#/items/" + d} className="flex min-w-0 flex-1 items-baseline gap-1.5 hover:underline"><ItemNo id={d} /><span className="truncate">{x.t}</span></a>
                    <button type="button" aria-label={t("views:item.removeDep", { id: d })} onClick={() => rmDep(i.id, d)} className="text-tertiary opacity-0 transition-opacity hover:text-foreground group-hover/dep:opacity-100 [@media(hover:none)]:opacity-100"><XIcon className="size-3.5" /></button></div>) })}
                <DropdownMenu>
                  <DropdownMenuTrigger render={<button type="button" className="self-start type-footnote text-muted-foreground hover:text-foreground" data-add-dep />}>{(i.deps || []).length ? t("views:item.addMore") : t("views:item.addNone")}</DropdownMenuTrigger>
                  <DropdownMenuContent align="start" className="max-h-72 min-w-64">
                    {getItems().filter((x) => x.id !== i.id && !(i.deps || []).includes(x.id) && x.st !== "drop").map((x) => <DropdownMenuItem key={x.id} onClick={() => addDep(i.id, x.id)} data-dep-opt={x.id}><ItemNo id={x.id} /><span className="truncate">{x.t}</span></DropdownMenuItem>)}
                  </DropdownMenuContent>
                </DropdownMenu>
                {i.st === "block" && <span className="type-footnote text-muted-foreground">{t("views:item.depsLeft", { count: depsOpen(i).length })}</span>}
              </div>
            </Prop>
            {dependents.length > 0 && <Prop label={t("views:item.propDependents")}><div className="flex flex-col gap-1 pt-1">{dependents.map((x) => <a key={x.id} href={"#/items/" + x.id} className="flex items-center gap-2 hover:underline"><StatusDot s={x.st} /><span className="flex min-w-0 items-baseline gap-1.5"><ItemNo id={x.id} /><span className="truncate">{x.t}</span></span></a>)}</div></Prop>}
            {i.cwd && <Prop label={t("views:item.propCwd")}><span className="block break-all pt-1 type-code text-muted-foreground" data-cwd>{homeTilde(i.cwd)}</span></Prop>}
            {i.branch && <Prop label={t("views:item.propBranch")}><span className="block break-all pt-1 type-code" data-branch>{i.branch}</span></Prop>}
            <Prop label={t("views:item.propSource")}><span className="block pt-1">{i.parent?.item ? <a href={"#/items/" + i.parent.item} className="hover:underline">{t(i.src[1] === "digest_batch" ? "views:item.digestChildOf" : isWorkflowChildItem(i) ? "views:item.workflowChildOf" : "views:item.forkedFrom", { id: i.parent.item })}</a> : i.originView?.href ? <a href={i.originView.href} className="hover:underline">{i.originView.label ? `${i.originView.label} · ${i.originView.text}` : i.originView.text}</a> : i.originView?.text ? <span>{i.originView.label ? `${i.originView.label} · ${i.originView.text}` : i.originView.text}</span> : i.source === "chat" ? <a href="#/" className="hover:underline">{t("views:item.fromChat")}</a> : i.src[0]}</span>
              {itemThread(i.id) && <label className="mt-1.5 flex items-center gap-2 pl-0.5 type-footnote text-muted-foreground" data-thread-follow><Switch size="sm" checked={!itemThread(i.id)!.follow} onCheckedChange={(v) => void threadFollow(i.id, !v)} />{t("views:item.noFollow")}</label>}</Prop>
          </dl>
        </CollapsibleContent>
      </Collapsible>
    </>
  )
}

export function ItemView({ id }: { id: string }) {
  useShellStore()
  const t = useT()
  const desktop = useDesktopLayout(DESKTOP_LG_BREAKPOINT_PX)
  const scroll = useRef<HTMLDivElement>(null)
  const itemComposer = useRef<ComposerHandle | null>(null)
  const focusTimer = useRef<number | null>(null)
  const cancelScheduledFocus = () => {
    if (focusTimer.current !== null) {
      window.clearTimeout(focusTimer.current)
      focusTimer.current = null
    }
  }
  const scheduleFocus = (fn: () => void, delayMs: number) => {
    cancelScheduledFocus()
    focusTimer.current = window.setTimeout(() => {
      focusTimer.current = null
      fn()
    }, delayMs)
  }
  const [target, setTarget] = useState<"auto" | "steer" | "new">("auto")
  const [editing, setEditing] = useState(false), [gtxt, setG] = useState("")
  const [confirmAction, setConfirmAction] = useState<ItemConfirmAction | null>(null)
  const [confirmDel, setConfirmDel] = useState(false)
  const [debugOpen, setDebugOpen] = useState(false)
  const [titleEdit, setTitleEdit] = useState(false)
  const [titleDraft, setTitleDraft] = useState("")
  const titleInputRef = useRef<HTMLInputElement>(null)
  const [hoverDone, setHoverDone] = useState(false)
  const [cycleGoal, setCycleGoal] = useState("")
  const [selectedSid, setSelectedSid] = useState<string | null>(null)
  const [composerRef, setComposerRef] = useState<ComposerRefAttachment | null>(null)
  const [mobileTab, setMobileTab] = useState<MobileItemTab>("live")
  const [mobilePropsOpen, setMobilePropsOpen] = useState(false)
  const [mobilePreview, setMobilePreview] = useState<{ o: Out; focus?: string } | null>(null)
  const [reclaimingDisk, setReclaimingDisk] = useState(false)
  useEffect(() => { setReclaimingDisk(false) }, [id])

  useEffect(() => {
    cancelScheduledFocus()
    setDebugOpen(false)
    setTitleEdit(false)
    setConfirmAction(null)
    setConfirmDel(false)
    setCycleGoal("")
    setComposerRef(null)
    setMobileTab("live")
    setMobilePropsOpen(false)
    setMobilePreview(null)
    setSelectedSid(null)
    return cancelScheduledFocus
  }, [id])

  const i = useItemDetail(id)
  const hasDispatchTimeline = !!i?.tl.some((e) => e[0] === "dispatch")
  const { data: dispatchNodes } = useDispatchNodes(hasDispatchTimeline)
  const work = useItemState(id)
  useSessionQueue(i?.qs)

  const wfQuery = useItemWorkflow(i?.id, i?.up, !!i)
  const wfData = wfQuery.data ?? null
  const itemProposalsQuery = useHubQuery(
    ["item-proposals", i?.id ?? "none"],
    (sig) => (i?.id ? proposalsApi.forItem(i.id, sig) : Promise.resolve(null)),
    { enabled: !!i?.id, events: ["proposal", "item"] },
  )
  const itemProposals = itemProposalsQuery.data ?? null
  const isParentSynthesis =
    !!itemProposals &&
    (itemProposals.is_parent_synthesis ||
      (!!wfData?.run && wfData.run.calls.length > 0 && itemProposals.proposals.length > 0))

  const hasActiveWorkflow = wfData?.run?.status === "running" || wfData?.run?.status === "paused"
  const wb = useWorkbenchState({
    view: "item",
    itemId: i?.id,
    hasActiveWorkflow,
    isBlocked: i?.st === "block",
  })

  // Query live Git only when the Git tab or a diff tab is actually open and visible.
  const gitTabVisible = !!i && (desktop ? wb.workbenchOpen && (wb.activeTab === "git" || wb.activeTab.startsWith("diff:")) : mobileTab === "git")
  const gitQuery = useItemGit(i?.id, i?.up, gitTabVisible)
  const gitData = gitQuery.data ?? null

  /* the one state the page states: what is happening and whose move it is (item-state.ts) */
  const wfRunning = wfData?.run ? wfData.run.status === "running" && !wfData.run.single_session_override : undefined
  const wfProgress = wfData?.run && wfData.run.calls.length > 0
    ? `${wfData.run.calls.filter((c) => c.status === "completed" && !(c.is_review && c.review_approved === false)).length}/${wfData.run.calls.length}`
    : undefined
  const rootState = i ? itemState({ ...i, waitingSubtasks: wfRunning !== undefined ? wfRunning : i.waitingSubtasks }, work.running) : null
  /* queued supplements show on their comments; the strip above the composer keeps only rows no comment claims */
  const queued = useMemo(
    () => (i ? queuedComments(i.tl, i.qs, i.q, "补充信息：") : { byComment: new Map<number, never>(), rest: [] }),
    [i?.tl, i?.qs, i?.q],
  )
  /* activity: everything, in order; runs of process lines fold where they are shown */
  const worklogRows = useMemo<WorklogRow[]>(() => {
    if (!i) return []
    const feed = i.tl.map((e, n) => ({ e, n }))
    /* the system's bookkeeping folds; a Bot's progress notes and pre-authorized action traces stay visible */
    const days = byDay(foldProcess(feed, (x) => (x.e[0] === "sys" || x.e[0] === "dispatch") && x.e[10] !== "progress" && x.e[10] !== "preauthorized" && !queued.byComment.has(x.n)))
    const out: WorklogRow[] = []
    days.forEach(([day, gs], dayIndex) => {
      if (day) out.push({ id: `day:${day}:${dayIndex}`, kind: "day", day, first: dayIndex === 0 })
      for (const g of gs) {
        if (Array.isArray(g)) {
          out.push({ id: `run:${g[0].n}`, kind: "run", items: g })
        } else {
          const e = g.e
          const rowId = e[0] === "sess" ? `sess:${e[1]}` : e[0] === "reply" ? `reply:${e[1].s}:${e[1].turn}` : `row:${g.n}`
          out.push({ id: rowId, kind: "entry", item: g })
        }
      }
    })
    return out
  }, [i?.tl, queued.byComment])
  const showWorklog = desktop || mobileTab === "live"
  const virtualizeWorklog = showWorklog && worklogRows.length > WORKLOG_VIRTUALIZE_THRESHOLD

  /* Restore remembered scroll position once when returning from a session view */
  const restoredForId = useRef<string | null>(null)
  useEffect(() => {
    if (!i || restoredForId.current === i.id) return
    const saved = recallItemScroll(i.id)
    if (saved == null || saved <= 0) {
      restoredForId.current = i.id
      return
    }
    let f1 = 0, f2 = 0
    f1 = requestAnimationFrame(() => {
      f2 = requestAnimationFrame(() => {
        if (scroll.current && scroll.current.scrollHeight > scroll.current.clientHeight) {
          scroll.current.scrollTop = saved
          restoredForId.current = i.id
        }
      })
    })
    return () => {
      cancelAnimationFrame(f1)
      cancelAnimationFrame(f2)
    }
  }, [i?.id, worklogRows.length])

  /* Persist latest scrollTop on unmount so any navigation out (SessionBlock, rail, etc.) restores cleanly */
  useEffect(() => {
    const el = scroll.current
    if (!i || !el) return
    let lastTop = el.scrollTop
    const onScroll = () => { lastTop = el.scrollTop }
    el.addEventListener("scroll", onScroll, { passive: true })
    return () => {
      el.removeEventListener("scroll", onScroll)
      if (lastTop > 0) rememberItemScroll(i.id, lastTop)
    }
  }, [i?.id, virtualizeWorklog])

  if (!i) return <Page title={t("views:item.title")} back={["#/items", t("views:items.title")]}><Empty title={t("views:item.notFound")} sub={t("views:item.notFoundSub")} /></Page>

  const startTitleEdit = () => {
    setTitleDraft(i.t)
    setTitleEdit(true)
    requestAnimationFrame(() => {
      titleInputRef.current?.focus()
      titleInputRef.current?.select()
    })
  }
  const commitTitleEdit = () => {
    const v = titleDraft.trim()
    if (v && (v !== i.t || i.titleFallback)) patchItem(i.id, { t: v })
    setTitleEdit(false)
  }

  const designReview = i.waits.find((w) => w.subject === "design_implementation")
  const dependents = [...new Set([...i.dependents, ...getItems().filter((x) => x.deps?.includes(i.id)).map((x) => x.id)])].flatMap((depId) => getItem(depId) ?? [])
  const a = active(i)
  const effectiveSessionId = (selectedSid && i.ss.includes(selectedSid) ? selectedSid : a?.id ?? i.ss.at(-1)) ?? null
  const targetLabel = { auto: t("views:item.targetAuto"), steer: t("views:item.targetSteer"), new: t("views:item.targetNew") }
  const targets = (a && a.st === "run" ? ["auto", "steer", "new"] : ["auto", "new"]) as ("auto" | "steer" | "new")[]
  const qSess = getSession(i.qs ?? "") ?? null
  const qNote = a ? queueNote(qSess) : t("views:item.queueNewSession")
  const over = closedSt(i.st)
  const state = rootState!

  const saveScrollBeforeNav = () => {
    rememberItemScroll(i.id, scroll.current?.scrollTop ?? 0)
  }
  const enterSession = (sid: string) => {
    saveScrollBeforeNav()
    go("#/sessions/" + sid)
  }
  const openOutput = (o: Out, focus?: string) => {
    if (desktop) {
      wb.openOutputTab(o, focus)
    } else {
      setMobilePreview({ o, focus })
    }
  }
  const focusReviewTarget = () => {
    if (designReview) document.querySelector<HTMLTextAreaElement>("[data-design-feedback]")?.focus()
    else itemComposer.current?.focus()
  }
  const handleReviewOutput = () => {
    cancelScheduledFocus()
    if (desktop) {
      wb.closeTab(wb.activeTab)
      focusReviewTarget()
    } else {
      setMobilePreview(null)
      if (designReview) setMobileTab("live")
      scheduleFocus(focusReviewTarget, REVIEW_CLOSE_FOCUS_DELAY_MS)
    }
  }
  const handleAttachRef = (ref: ComposerRefAttachment) => {
    cancelScheduledFocus()
    setComposerRef(ref)
    if (!desktop) {
      setMobileTab("live")
      scheduleFocus(() => itemComposer.current?.focus(), COMPOSER_REF_FOCUS_DELAY_MS)
    } else {
      // On desktop the composer is already mounted; focus synchronously so no delayed timer can steal focus back.
      itemComposer.current?.focus()
    }
  }
  const handleConfirmExecute = async (action: ItemConfirmAction) => {
    switch (action.kind) {
      case "pause":
        await actOnItem(action.itemId, "pause")
        break
      case "resume":
        await actOnItem(action.itemId, "resume")
        break
      case "drop":
        await actOnItem(action.itemId, "drop")
        break
      case "done":
        await markDone(action.itemId)
        break
      case "new_cycle": {
        const ok = await startItemCycle(action.itemId, action.goal)
        if (ok) setCycleGoal("")
        break
      }
    }
  }

  const actions = <>
    {desktop && (
      <Tooltip>
        <TooltipTrigger
          render={
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label={wb.workbenchOpen ? t("views:item.workbench.collapse") : t("views:item.workbench.expand")}
              data-workbench-toggle
              onClick={() => wb.setWorkbenchOpen((v) => !v)}
              className={cn("text-muted-foreground", wb.workbenchOpen && "bg-accent text-foreground")}
            />
          }
        >
          <PanelRightIcon />
        </TooltipTrigger>
        <TooltipContent>{wb.workbenchOpen ? t("views:item.workbench.collapse") : t("views:item.workbench.expand")}</TooltipContent>
      </Tooltip>
    )}
    <DropdownMenu>
      <DropdownMenuTrigger render={<Button variant="ghost" size="icon-sm" aria-label={t("common:action.more")} className="text-muted-foreground" data-item-more />}><MoreHorizontalIcon /></DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-40">
        <DropdownMenuItem onClick={() => star(i.id)} data-star><StarIcon className={cn(i.star && "fill-current")} />{i.star ? t("views:item.unstar") : t("views:item.star")}</DropdownMenuItem>
        <DropdownMenuSeparator />
        <DropdownMenuItem onClick={() => { setG(i.goalTrust?.hasUntrusted ? i.goalTrust.editableText : (i.goals[i.goals.length - 1] ?? "")); setEditing(true) }}>{t("views:item.editGoal")}</DropdownMenuItem>
        <DropdownMenuItem onClick={startTitleEdit} data-item-rename>{t("views:item.rename")}</DropdownMenuItem>
        <DropdownMenuItem onClick={() => openSheet("graph", { k: id })}>{t("views:item.viewGraph")}</DropdownMenuItem>
        <DropdownMenuItem onClick={() => setDebugOpen(true)} data-item-debug>{t("views:debug.open")}</DropdownMenuItem>
        <DropdownMenuItem onClick={() => openSheet("handoff", { item: i.id })} disabled={closedSt(i.st) || !i.ss.length} data-item-handoff><ArrowRightLeftIcon />{t("views:item.handoff")}</DropdownMenuItem>
        <DropdownMenuItem onClick={() => { const k = i.ss[i.ss.length - 1]; openSheet("fork", { k }) }} disabled={!i.ss.length}>{t("views:item.fork")}</DropdownMenuItem>
        <DropdownMenuItem onClick={async () => { const res = await copyText(location.href); if (!res.ok) { console.warn("item link copy failed", res.error); toast(t("common:action.copyFailed")); return } toast(t("views:item.linkCopied")) }}><LinkIcon />{t("views:item.copyLink")}</DropdownMenuItem>
        <DropdownMenuSeparator />
        {!closedSt(i.st) && <DropdownMenuItem variant="destructive" onClick={() => setConfirmAction({ kind: "drop", itemId: i.id })} data-quick="drop"><BanIcon />{t("views:item.drop")}</DropdownMenuItem>}
        {closedSt(i.st) && <DropdownMenuItem onClick={() => { archive([i.id], !i.arch); if (!i.arch) return; go("#/items") }} data-archive><ArchiveIcon />{i.arch ? t("views:item.restore") : t("views:item.archive")}</DropdownMenuItem>}
        {i.arch && <DropdownMenuItem variant="destructive" onClick={() => setConfirmDel(true)} data-delete><TrashIcon />{t("views:item.deleteForever")}</DropdownMenuItem>}
      </DropdownMenuContent>
    </DropdownMenu>
  </>

  const [pl, PI, confirmKind]: readonly [string, typeof PauseIcon, "pause" | "resume" | "new_cycle"] = over
    ? [t("views:item.reopen"), RotateCcwIcon, "new_cycle"]
    : i.st === "pause"
      ? [t("views:item.resume"), PlayIcon, "resume"]
      : [t("views:item.pause"), PauseIcon, "pause"]

  /* the item's two state actions: words beside the title on a wide screen, quiet icons in the bar on a phone (both ask
   * before they act). Closed and not archived, a new cycle is the composer's below, so the title line has no reopen */
  const cycleBelow = over && i.st !== "drop" && !i.arch
  const quick = (compact: boolean) => (
    <div className="flex items-center gap-1" data-quick-actions>
      {!cycleBelow && !(over && i.arch) && <Button
        variant="ghost"
        size={compact ? "icon-sm" : "sm"}
        className="text-muted-foreground"
        aria-label={pl}
        title={pl}
        disabled={i.st === "prop"}
        onClick={() => setConfirmAction({ kind: confirmKind, itemId: i.id })}
        data-quick="pause"
      >
        <PI />
        {!compact && <span>{pl}</span>}
      </Button>}
      {!over && <Button
        variant={compact ? "ghost" : "outline"}
        size={compact ? "icon-sm" : "sm"}
        className={cn(compact && "text-muted-foreground")}
        aria-label={t("views:item.markDone")}
        title={t("views:item.markDone")}
        disabled={!st.owner}
        onMouseEnter={() => setHoverDone(true)}
        onMouseLeave={() => setHoverDone(false)}
        onClick={() => setConfirmAction({ kind: "done", itemId: i.id })}
        data-quick="done"
      >
        <CircleCheckIcon />
        {!compact && <span>{t("views:item.markDone")}</span>}
      </Button>}
    </div>
  )

  const goal = (
    <section data-goal className="-mt-2 rounded-xl border border-border/75 bg-muted/40 px-4 py-3 dark:bg-card/70">
      <div className="mb-1.5 flex items-center justify-between gap-2">
        <span className="type-label text-tertiary" data-goal-heading>{t("views:item.sectionGoal")}</span>
      </div>
      {editing ? (
        <Field><Textarea className="min-h-24 rounded-lg" value={gtxt} onChange={(e) => setG(e.target.value)} placeholder={i.goalTrust?.hasUntrusted ? t("views:item.goalEditPlaceholder") : undefined} data-goal-input autoFocus />
          {i.goalTrust?.hasUntrusted && i.goalTrust.untrustedContext && (
            <div className="rounded-lg border border-border/75 bg-background/60 px-3 py-2 type-footnote text-muted-foreground" data-goal-untrusted-context>
              <div className="mb-1 text-foreground/80">{t("views:item.untrustedContextNote")}</div>
              <pre className="max-h-36 overflow-auto whitespace-pre-wrap break-words font-sans text-muted-foreground">{i.goalTrust.untrustedContext}</pre>
            </div>
          )}
          <div className="flex flex-wrap items-center gap-2"><Button size="sm" onClick={() => { saveGoal(i.id, gtxt.trim()); setEditing(false) }}>{t("views:item.saveAs", { n: i.goals.length + 1 })}</Button><Button size="sm" variant="ghost" onClick={() => setEditing(false)}>{t("common:action.cancel")}</Button><FieldDescription className="type-footnote">{t("views:item.goalHint")}</FieldDescription></div></Field>
      ) : (
        <Collapsible className="group/goal">
          <GoalText text={i.goals[i.goals.length - 1]} after={i.goals.length > 1 && <CollapsibleContent>
            <div className="flex flex-col gap-1 pt-2 type-footnote text-muted-foreground" data-goal-history>{i.goals.slice(0, -1).map((g, n) => <div key={n} className="line-clamp-2">{t("views:item.historyRow", { n: n + 1, goal: g })}</div>)}</div></CollapsibleContent>}>
            {/* a first goal has no version worth naming; a revised one says which and opens the earlier ones */}
            {i.goals.length > 1 && <span>{t("views:item.goalVersion", { n: i.goals.length })}</span>}
            {i.goals.length > 1 && <CollapsibleTrigger className="hover:text-foreground">{t("views:item.history")}</CollapsibleTrigger>}
            <button type="button" className="opacity-0 transition-opacity hover:text-foreground focus-visible:opacity-100 group-hover/goal:opacity-100 [@media(hover:none)]:opacity-100" data-edit-goal onClick={() => { setG(i.goalTrust?.hasUntrusted ? i.goalTrust.editableText : (i.goals[i.goals.length - 1] ?? "")); setEditing(true) }}>{t("views:item.edit")}</button>
          </GoalText>
        </Collapsible>
      )}
    </section>
  )

  const replies: Reply[] = i.tl.flatMap((e) => e[0] === "reply" && e[1] ? [e[1]] : [])
  const actorCtx = {
    me: st.me,
    members: st.members,
    bots: st.bots,
    systemName: t("common:actor.kind.system"),
    delegatedApprovalName: t("common:actor.delegatedApproval"),
    preauthorizedApprovalName: t("common:actor.preauthorizedApproval"),
  }
  const actorOf = (e: any[]) => resolveActor(
    typeof e[9] === "string" && e[9] ? e[9] : e[0] === "me" ? "me" : "system",
    actorCtx,
  )
  const timelineDisambig = disambiguateActors([
    ...st.members.map((m) => { const act = resolveActor(m.user_id, actorCtx); return { key: act.id ?? m.user_id, name: act.name, subtitle: act.subtitle, fallbackId: m.user_id } }),
    ...i.tl.filter((e) => e[0] === "me" || e[0] === "sys" || e[0] === "dispatch").map((e) => {
      const act = actorOf(e)
      return { key: act.id ?? act.name, name: act.name, subtitle: act.subtitle, fallbackId: act.id }
    }),
  ])
  const shownName = (act: ReturnType<typeof actorOf>) => formatActorName(act.name, timelineDisambig.get(act.id ?? act.name), (n, extra) => t("common:actor.disambiguated", { name: n, extra }))
  const entry = ({ e, n }: { e: any[]; n: number }) => {
    if (e[0] === "sess") return <SessionBlock key={e[1]} k={e[1]} defaultOpen={false} replies={replies} subtasks={i.sessionSubtasks?.[e[1]]} />
    if (e[0] === "reply") return <ReplyBlock key={"reply:" + e[1].s + ":" + e[1].turn} r={e[1]} />
    const actor = actorOf(e)
    const extra = timelineDisambig.get(actor.id ?? actor.name)
    const q = e[0] === "me" && queued.byComment.get(n)
    if (q) return (
      <div key={n} className="flex items-start gap-2 py-1.5" data-comment><ActorAvatar actor={actor} disambiguator={extra} size={20} className="mt-0.5" />
        <QueuedComment sid={i.qs!} q={q} prefix="补充信息：" composer={itemComposer} note={qNote} starting={qSess?.starting} at={e[2]} body={(txt) => <div className="type-body"><Markdown text={txt} /></div>} /></div>
    )
    const notes = e[0] === "me" && e[7] != null ? i.anns.filter((x) => x.timeline_id === e[7]) : []
    if (e[0] === "me") return (
      <div key={n} className="flex items-start gap-2 py-1.5" data-comment><ActorAvatar actor={actor} disambiguator={extra} size={20} className="mt-0.5" />
        <div className="min-w-0 flex-1">{notes.length ? <div data-comment-notes><div className="type-body">{t("views:item.notes", { count: notes.length })}</div><AnnRefs item={i.id} anns={notes} outs={i.outs} open={(o, ann) => openOutput(o, ann)} /></div>
          : (e[1] !== "（附件）" || !e[5]?.length) && <div className="type-body"><Markdown text={e[1]} /></div>}<Files files={e[5]} className="my-1" /><div className="type-footnote tabular-nums text-tertiary"><span className="font-medium text-muted-foreground" data-timeline-actor>{shownName(actor)}</span> · {when(e)}{e[6] === "thread" && <> · <a href="#/" className="hover:text-foreground" data-from-thread>{t("views:item.fromThread")}</a></>}</div></div></div>
    )
    /* a Bot's account of its own progress: the actor is its avatar (named on hover), the words read as text */
    /* the item's own Bot is the page's subject: its lines carry a quiet mark, not its face and name on every row */
    const own = !!i.b && e[9] === i.b
    const mark = own
      ? <span className="flex size-[18px] shrink-0 items-center justify-center" aria-hidden><span className="size-1.5 rounded-full bg-tertiary/45" /></span>
      : <ActorAvatar actor={actor} disambiguator={extra} size={18} />
    if (e[10] === "progress") return (
      <div key={n} className="flex items-start gap-2 py-1" data-timeline-progress>
        <span className="mt-px">{mark}</span>
        <p className="line-clamp-3 min-w-0 flex-1 break-words type-callout text-foreground/85">{!own && <span className="mr-1.5 font-medium" data-timeline-actor>{shownName(actor)}</span>}{String(e[1] ?? "")}</p>
        <span className="shrink-0 type-footnote tabular-nums text-tertiary">{when(e)}</span>
      </div>
    )
    if (e[10] === "preauthorized") return (
      <div
        key={n}
        className="my-1 flex items-start gap-2 rounded-lg border border-border/70 bg-muted/35 px-3 py-2"
        data-timeline-preauthorized
      >
        <ShieldCheckIcon className="mt-0.5 size-4 shrink-0 text-emerald-600 dark:text-emerald-400" aria-hidden />
        <div className="min-w-0 flex-1 space-y-0.5">
          <div className="flex flex-wrap items-center gap-1.5">
            <Badge tone="success" size="sm" data-timeline-actor>{shownName(actor)}</Badge>
            <span className="type-footnote tabular-nums text-tertiary">{when(e)}</span>
          </div>
          <p className="min-w-0 break-words type-callout text-foreground">{String(e[1] ?? "")}</p>
        </div>
      </div>
    )
    const sysText = e[0] === "dispatch" ? formatDispatchTimeline(String(e[1] ?? ""), t, dispatchNodes?.nodes) : String(e[1] ?? "")
    return (
      <div key={n} className="flex items-center gap-2 py-1 type-footnote text-muted-foreground" data-timeline-sys>
        {mark}
        {!own && actor.kind !== "system" && <span className="shrink-0 font-medium text-foreground/80" data-timeline-actor>{shownName(actor)}</span>}
        <span className="min-w-0 truncate" title={sysText}>{clip(sysText, 240)}</span>
        <span className="ml-auto shrink-0 tabular-nums text-tertiary">{when(e)}</span>
      </div>
    )
  }
  const renderWorklogRow = (row: WorklogRow) => {
    if (row.kind === "day") return <h3 className={cn("mb-1 type-label text-tertiary", !row.first && "mt-5")} data-day>{row.day}</h3>
    if (row.kind === "run") return <ProcessRun count={row.items.length} last={row.items[row.items.length - 1].e} nodes={dispatchNodes?.nodes} renderChildren={() => row.items.map(entry)} />
    return entry(row.item)
  }

  const propertiesNode = <ItemProperties i={i} dependents={dependents} onNavigateSession={saveScrollBeforeNav} />
  const reviewLabel = t(designReview ? "views:item.reviewDesign" : "views:item.messageBot")

  const footerNode = (
    <div className="w-full shrink-0 border-t border-border bg-sidebar/95 backdrop-blur-xl" data-item-footer>
      <div className="mx-auto w-full max-w-[824px] px-4 pb-[76px] pt-3 sm:px-8 md:pb-4">
        {over ? (
          <ClosedItemCycleComposer
            item={i}
            goal={cycleGoal}
            onGoalChange={setCycleGoal}
            onRequestNewCycle={(goalText) => setConfirmAction({ kind: "new_cycle", itemId: i.id, goal: goalText })}
          />
        ) : (
          <>
            {composerRef && (
            <div className="mb-2 flex flex-wrap items-center gap-2">
              {(
                <span className="inline-flex max-w-full items-center gap-1 rounded-md bg-blue/10 px-2 py-0.5 type-footnote text-blue" data-composer-ref>
                  <span className="truncate">{t("views:item.workbench.refAttach.label", { title: composerRef.label })}</span>
                  <button
                    type="button"
                    aria-label={t("views:item.workbench.refAttach.clear")}
                    onClick={() => setComposerRef(null)}
                    className="cursor-pointer rounded hover:bg-blue/15"
                  >
                    <XIcon className="size-3" />
                  </button>
                </span>
              )}
            </div>
            )}
            <Composer
              draftKey={draftKey(st.workspace?.id, "item", i.id)}
              handle={itemComposer}
              placeholder={t("views:item.composer", { id: i.id })}
              testId="item"
              onSend={(text, files) => {
                const body = composerRef ? `[${composerRef.label}] ${text}`.trim() : text
                setComposerRef(null)
                return supp(i.id, body, target, files)
              }}
              queue={i.qs && <QueueStrip sid={i.qs} rows={queued.rest} prefix="补充信息：" composer={itemComposer} note={qNote} starting={qSess?.starting} numbered={false} />}
              left={<Select quiet testId="item-target" label={t("views:item.targetLabel")} value={targets.includes(target) ? target : "auto"} onChange={(v) => setTarget(v as typeof target)} options={targets.map((x) => ({ v: x, l: targetLabel[x] }))} />}
            />
          </>
        )}
      </div>
    </div>
  )

  const mobileTabs: { id: MobileItemTab; label: string; badge?: ReactNode }[] = [
    { id: "live", label: t("views:item.workbench.tabs.live") },
    { id: "workflow", label: t("views:item.workbench.tabs.workflow"), badge: hasActiveWorkflow ? <span className="size-1.5 rounded-full bg-foreground" /> : undefined },
    { id: "git", label: t("views:item.workbench.tabs.git") },
    { id: "outputs", label: t("views:item.workbench.tabs.outputs"), badge: i.outs.length > 0 ? <span className="type-footnote tabular-nums text-tertiary" aria-hidden>{i.outs.length}</span> : undefined },
    { id: "deps", label: t("views:item.workbench.tabs.deps"), badge: i.st === "block" ? <span className="size-1.5 rounded-full bg-attention" aria-hidden /> : totalItemRelations(i, dependents) > 0 ? <span className="type-footnote tabular-nums text-tertiary" aria-hidden>{totalItemRelations(i, dependents)}</span> : undefined },
  ]

  const leftPage = (
    <Page
      scrollRef={scroll}
      virtual={virtualizeWorklog}
      small
      max={760}
      center
      title={titleEdit ? (
        <span className="inline-flex min-w-0 max-w-full flex-wrap items-center gap-1.5">
          <Input ref={titleInputRef} value={titleDraft} onChange={(e) => setTitleDraft(e.target.value)} className="h-9 min-w-[14rem] max-w-full flex-1 rounded-lg type-title" data-title-input
            onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); commitTitleEdit() } if (e.key === "Escape") setTitleEdit(false) }} />
          <Button size="icon-sm" variant="ghost" aria-label={t("views:item.renameSave")} onClick={commitTitleEdit} data-title-save><CheckIcon className="size-4" /></Button>
          <Button size="icon-sm" variant="ghost" aria-label={t("views:item.renameCancel")} onClick={() => setTitleEdit(false)} data-title-cancel><XIcon className="size-4" /></Button>
        </span>
      ) : (
        <span className="inline-flex min-w-0 max-w-full items-center gap-1.5">
          <span className="cursor-text" onDoubleClick={startTitleEdit} data-title>{i.t}</span>
          <Button size="icon-sm" variant="ghost" className="shrink-0 text-muted-foreground hover:text-foreground" aria-label={t("views:item.rename")} title={t("views:item.rename")} onClick={startTitleEdit} data-edit-title><PencilIcon className="size-3.5" /></Button>
        </span>
      )}
      back={["#/items", t("views:items.title")]}
      actions={<>{!desktop && quick(true)}{actions}</>}
      toolbar={desktop ? quick(false) : undefined}
      toolbarTop
      footer={footerNode}
      sub={
        <Meta>
          <button type="button" className="font-mono tabular-nums hover:text-foreground" title={t("views:item.copyId")} data-copy-id onClick={async () => { const res = await copyText(i.id); if (!res.ok) { console.warn("item id copy failed", res.error); toast(t("common:action.copyFailed")); return } toast(t("views:item.idCopied", { id: i.id })) }}>{i.id}</button>
          {i.parent?.item && (
            <a href={"#/items/" + i.parent.item} className="inline-flex items-center gap-1 hover:text-foreground hover:underline" data-parent-item={i.parent.item}>
              {t(i.src[1] === "digest_batch" ? "views:item.digestChildOf" : isWorkflowChildItem(i) ? "views:item.workflowChildOf" : "views:item.parentItem", { id: i.parent.item })}
            </a>
          )}
          {i.star && <StarIcon className="size-3 fill-current" aria-label={t("views:item.starred")} data-starred />}
          {i.titleFallback && <button type="button" onClick={startTitleEdit} className="inline-flex cursor-pointer" data-title-fallback><Pill tone="attention">{t("views:item.fallbackTitle")}</Pill></button>}
          <ProjectChip id={i.project} />
          <span>{t("views:item.updated", { time: i.up })}</span>
        </Meta>
      }
    >
      {!i.arch && i.phase !== "closed" && i.diskUsage?.exceeds_warn && (
        <div className="mb-6 flex flex-wrap items-center gap-3 rounded-xl border border-attention/30 bg-attention/10 px-4 py-2.5 type-callout" data-item-disk-warn>
          <HardDriveIcon className="size-4 shrink-0 text-attention" />
          <span className="min-w-0 flex-1">
            {t("views:item.diskWarn", {
              bytes: fmtBytes(i.diskUsage.bytes),
              cache: fmtBytes(i.diskUsage.cache_bytes),
              threshold: fmtBytes(i.diskUsage.warn_bytes),
            })}
          </span>
          {i.diskUsage.cache_bytes > 0 && (
            <Button
              size="sm"
              variant="outline"
              disabled={reclaimingDisk}
              data-item-disk-reclaim
              onClick={async () => {
                setReclaimingDisk(true)
                try {
                  const res = await api.reclaimItemArtifacts(i.id)
                  toast(reclaimText(res))
                  await loadItem(i.id, true)
                } catch (e) {
                  toast((e as Error).message)
                } finally {
                  setReclaimingDisk(false)
                }
              }}
            >
              {reclaimingDisk ? t("views:item.reclaimingArtifacts") : t("views:item.reclaimArtifacts")}
            </Button>
          )}
        </div>
      )}
      {i.arch && <div className="mb-6 flex items-center gap-3 rounded-xl bg-muted/60 px-4 py-2.5 type-callout" data-arch-banner><ArchiveIcon className="size-4 text-muted-foreground" /><span className="flex-1">{t("views:item.archived")}</span><Button size="sm" variant="ghost" onClick={() => archive([i.id], false)}>{t("views:item.restore")}</Button></div>}

      {/* a phone's way to what the desktop rail and workbench hold: one row of words, the open one underlined, and the
       *  item's properties at its end (never buried at the bottom of the page) */}
      {!desktop && (
        <div className="-mt-3 mb-6 flex items-center gap-4 border-b border-border/60" data-mobile-item-chrome>
          <div className="min-w-0 flex-1">
            <Strip watch={mobileTab}>
              <div className="flex items-center gap-4" role="tablist" data-mobile-item-tabs>
                {mobileTabs.map((tab) => {
                  const on = mobileTab === tab.id
                  return (
                    <button
                      key={tab.id}
                      type="button"
                      role="tab"
                      aria-selected={on}
                      aria-label={tab.label}
                      data-seg={tab.id}
                      onClick={() => setMobileTab(tab.id)}
                      className={cn(
                        "-mb-px inline-flex h-9 shrink-0 cursor-pointer items-center gap-1 border-b-2 type-callout transition-colors",
                        on ? "border-foreground font-medium text-foreground" : "border-transparent text-muted-foreground hover:text-foreground",
                      )}
                    >
                      <span>{tab.label}</span>
                      {tab.badge}
                    </button>
                  )
                })}
              </div>
            </Strip>
          </div>
          {/* the properties are a sheet, not a tab: kept outside the scrolling row so they are always in reach */}
          <button
            type="button"
            onClick={() => setMobilePropsOpen(true)}
            data-mobile-props-chip
            className="-mb-px inline-flex h-9 shrink-0 cursor-pointer items-center border-b-2 border-transparent type-callout text-muted-foreground hover:text-foreground"
          >
            {t("views:item.muse.propsChip")}
          </button>
        </div>
      )}

      {showWorklog && (
        <div className="flex min-w-0 flex-col gap-5">
          {goal}
          {i.digestRollup && <DigestRollupCard rollup={i.digestRollup} />}
          {i.digestBatch && <DigestBatchCard batch={i.digestBatch} />}
          <MuseItemStage
            item={i}
            state={state}
            selectedSessionId={effectiveSessionId}
            onSelectSession={setSelectedSid}
            onEnterSession={enterSession}
            workflowProgress={wfProgress}
            hoverDone={hoverDone}
            phone={!desktop}
          />
          {i && isParentSynthesis && itemProposals ? (
            <ParentSynthesisPanel
              item={i}
              itemProposals={itemProposals}
              run={wfData?.run ?? null}
              onReloadProposals={itemProposalsQuery.reload}
              onOpenWorkflow={() => (desktop ? wb.focusPinnedTab("workflow") : setMobileTab("workflow"))}
            />
          ) : (
            wfData?.run && wfData.run.calls.length > 0 && (
              <WorkflowSubtasks
                run={wfData.run}
                hideReviewGate={desktop && wb.workbenchOpen && wb.activeTab === "workflow"}
                onOpenWorkflow={() => (desktop ? wb.focusPinnedTab("workflow") : setMobileTab("workflow"))}
              />
            )
          )}
          <section className="flex flex-col gap-3 border-t border-border pt-5" data-item-blockers={work.blockers.map((b) => b.kind).join(" ")} data-item-closing-waits={work.waiting.join(" ")}>
            <div className="flex items-center justify-between">
              <h3 className="type-label text-tertiary" data-activity-heading>{t("views:item.sectionActivity")}</h3>
            </div>
            <div className="anim-in flex flex-col" data-worklog>
              {virtualizeWorklog
                ? <VirtualList rows={worklogRows} scroll={scroll} render={renderWorklogRow} estimate={estimateWorklogRow} />
                : worklogRows.map((row) => <Fragment key={row.id}>{renderWorklogRow(row)}</Fragment>)}
            </div>
          </section>
        </div>
      )}

      {!desktop && mobileTab === "workflow" && (
        <WorkflowWorkbenchPane run={wfData?.run ?? null} loading={wfQuery.loading} error={wfQuery.error?.message ?? null} onRetry={() => void wfQuery.reload()} />
      )}
      {!desktop && mobileTab === "git" && (
        <GitWorkbenchPane
          itemId={i.id}
          git={gitData}
          loading={gitQuery.loading}
          error={gitQuery.error?.message ?? null}
          onRetry={() => void gitQuery.retry()}
          branchFallback={i.branch ?? undefined}
          sessionIds={i.ss}
          onAttachRef={handleAttachRef}
        />
      )}
      {!desktop && mobileTab === "outputs" && (
        <OutputsWorkbenchPane outs={i.outs} anns={i.anns as RAnnotation[]} onOpenOutput={(o) => setMobilePreview({ o })} />
      )}
      {!desktop && mobileTab === "deps" && (
        <DepsWorkbenchPane item={i} dependents={dependents} />
      )}
    </Page>
  )

  return (
    <div className="flex h-full min-h-0">
      {/* B1: keep `leftPage` permanently anchored at child index 0 inside one stable ResizablePanelGroup
          so expanding/collapsing the workbench (manual or automatic) never unmounts `<Page>` or resets scroll. */}
      <ResizablePanelGroup direction="horizontal" className="h-full min-h-0 flex-1">
        <ResizablePanel
          key="stream"
          id="item-stream"
          defaultSize={WORKBENCH_STREAM_DEFAULT_PCT}
          minSize={WORKBENCH_STREAM_MIN_PCT}
          maxSize={WORKBENCH_STREAM_MAX_PCT}
          className="min-h-0 min-w-0"
          style={!desktop || !wb.workbenchOpen ? { flex: "1 1 0px" } : undefined}
        >
          {leftPage}
        </ResizablePanel>
        {desktop && wb.workbenchOpen ? (
          <ResizableHandle key="handle" withHandle aria-label={t("views:item.workbench.resizeAria")} />
        ) : null}
        <ResizablePanel
          key="workbench"
          id="item-workbench"
          defaultSize={WORKBENCH_PANE_DEFAULT_PCT}
          minSize={WORKBENCH_PANE_MIN_PCT}
          maxSize={WORKBENCH_PANE_MAX_PCT}
          className={cn("min-h-0 min-w-0", !desktop && "hidden")}
          style={!desktop ? { flex: "0 0 0px" } : !wb.workbenchOpen ? { flex: `0 0 ${SUMMARY_RAIL_WIDTH_PX}px` } : undefined}
        >
          {desktop && (
            wb.workbenchOpen ? (
              <RightWorkbench
                view="item"
                item={i}
                dependents={dependents}
                activeSessionId={effectiveSessionId}
                activeTab={wb.activeTab}
                onSelectTab={wb.setActiveTab}
                openTabs={wb.openTabs}
                onOpenOutputTab={wb.openOutputTab}
                onOpenDiffTab={wb.openDiffTab}
                onCloseTab={wb.closeTab}
                onSelectSession={enterSession}
                onAttachRef={handleAttachRef}
                onReviewOutput={handleReviewOutput}
                reviewLabel={reviewLabel}
                workflow={wfData}
                workflowLoading={wfQuery.loading}
                workflowError={wfQuery.error?.message ?? null}
                onRetryWorkflow={() => void wfQuery.reload()}
                git={gitData}
                gitLoading={gitQuery.loading}
                gitError={gitQuery.error?.message ?? null}
                onRetryGit={() => void gitQuery.retry()}
                propertiesSlot={propertiesNode}
                onCollapse={() => wb.setWorkbenchOpen(false)}
              />
            ) : (
              <CollapsedSummaryRail
                item={i}
                dependents={dependents}
                workflow={wfData}
                git={gitData}
                onExpandToTab={wb.focusPinnedTab}
                onOpenOutput={(o) => wb.openOutputTab(o)}
                propertiesSlot={propertiesNode}
              />
            )
          )}
        </ResizablePanel>
      </ResizablePanelGroup>

      {debugOpen && <ItemDebugDialog item={i.id} onClose={() => setDebugOpen(false)} />}

      <ItemActionConfirmDialog
        action={confirmAction}
        onClose={() => setConfirmAction(null)}
        onConfirm={handleConfirmExecute}
      />

      <AlertDialog open={confirmDel} onOpenChange={setConfirmDel}>
        <AlertDialogContent>
          <AlertDialogHeader><AlertDialogTitle>{t("views:item.deleteTitle", { id: i.id })}</AlertDialogTitle><AlertDialogDescription>{t("views:item.deleteDesc", { count: i.ss.length })}</AlertDialogDescription></AlertDialogHeader>
          <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel><AlertDialogAction variant="destructive" onClick={() => { go("#/items"); deleteItem(i.id) }}>{t("common:action.delete")}</AlertDialogAction></AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      {/* Mobile properties & plan bottom Sheet */}
      {!desktop && (
        <Sheet open={mobilePropsOpen} onOpenChange={setMobilePropsOpen}>
          <SheetContent side="bottom" showCloseButton={false} className="max-h-[88dvh] gap-0 overflow-hidden rounded-t-2xl bg-sidebar p-0" data-item-props-sheet>
            <div className="flex h-12 shrink-0 items-center gap-2 border-b border-sidebar-border px-4">
              <SheetTitle className="min-w-0 flex-1 truncate type-headline">{t("views:item.muse.propsButton")}</SheetTitle>
              <Button size="icon-sm" variant="ghost" className="text-muted-foreground" aria-label={t("common:action.close")} onClick={() => setMobilePropsOpen(false)}><XIcon /></Button>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 pb-[max(2rem,env(safe-area-inset-bottom))] pt-4" data-item-side>
              {(i.plan || i.rounds.length > 0) && (
                <section className="mb-6">
                  <h3 className="mb-2 type-label text-tertiary">{t("views:itemState.progress")}</h3>
                  <ItemPlanView item={i} />
                </section>
              )}
              <section data-details>
                <h3 className="mb-2 type-label text-tertiary">{t("views:itemState.details")}</h3>
                {propertiesNode}
              </section>
            </div>
          </SheetContent>
        </Sheet>
      )}

      {/* Mobile output preview bottom Sheet */}
      {!desktop && (
        <Sheet open={!!mobilePreview} onOpenChange={(o) => { if (!o) setMobilePreview(null) }}>
          <SheetContent side="bottom" showCloseButton={false} className="flex max-h-[92dvh] flex-col gap-0 overflow-hidden rounded-t-2xl p-0" data-mobile-output-sheet>
            <div className="flex h-11 shrink-0 items-center gap-2 border-b border-border/60 px-4">
              <SheetTitle className="min-w-0 flex-1 truncate type-callout font-medium">{mobilePreview?.o[1] ?? t("views:item.workbench.outputs.previewSheetTitle")}</SheetTitle>
              <Button size="icon-sm" variant="ghost" className="text-muted-foreground" aria-label={t("common:action.close")} onClick={() => setMobilePreview(null)}><XIcon /></Button>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 pb-[max(1.5rem,env(safe-area-inset-bottom))] pt-3">
              {mobilePreview && (
                <EmbeddedOutputPreview
                  item={i.id}
                  outs={i.outs}
                  anns={i.anns as RAnnotation[]}
                  out={mobilePreview.o}
                  focus={mobilePreview.focus}
                  onOpenOther={(o, focus) => setMobilePreview({ o, focus })}
                  onReview={handleReviewOutput}
                  reviewLabel={reviewLabel}
                />
              )}
            </div>
          </SheetContent>
        </Sheet>
      )}
    </div>
  )
}

/* ═════════ 设置 / Bot ═════════ */
export const PLUGIN_ICON: Record<string, any> = { mail: MailIcon, calendar: CalendarIcon, message: MessageSquareIcon, git: GitPullRequestIcon, shield: LockIcon, list: ListIcon, zap: ZapIcon }
/** Mobile 我的 page (compare-mobile.png): profile + publications, combined Workspace/Hub switch,
 *  the desktop sidebar's remaining groups (Work, Messages & people, Bots & automation), and quick rows
 *  for Appearance, Permissions, and Settings pointing at the current settings routes. */
export function MoreView() {
  useShellStore()
  const t = useT()
  const me = useMe()
  const { hubs, hubName, macApp, switchHub } = usePlaceHub()
  const themePref = getTheme()
  const hasHubUpdate = Boolean(st.update?.owner)
  const ws = st.workspace
  const meName = st.me?.name || me?.name || t("views:more.me")
  const meAvatar = st.me ? <ActorAvatar actorId="me" size={32} tooltip={false} /> : <ActorAvatar actor={me ? memberActor(me, true) : { kind: "person", name: "" }} size={32} tooltip={false} />
  const groups = [
    {
      key: "work",
      name: t("core:navGroup.work"),
      rows: [
        ["projects", t("views:more.projects"), t("views:more.projectsSub", { name: ws?.name }), FolderIcon],
        ["knowledge", t("views:more.knowledge"), t("views:more.knowledgeSub"), BookOpenIcon],
      ],
    },
    {
      key: "messages",
      name: t("core:navGroup.messages"),
      rows: [
        ["feed", t("views:more.feed"), t("views:more.feedSub"), NewspaperIcon],
        ["channels", t("views:more.channels"), t("views:more.channelsSub"), MessagesSquareIcon],
        ["mail", t("views:more.mail"), t("views:more.mailSub"), MailIcon],
        ["contacts", t("views:more.contacts"), t("views:more.contactsSub"), ContactRoundIcon],
      ],
    },
    {
      key: "automate",
      name: t("core:navGroup.automate"),
      rows: [
        ["bots", t("views:more.bots"), t("views:more.botsSub"), BotIcon],
        ["sessions", t("views:more.sessions"), t("views:more.sessionsSub"), SquareTerminalIcon],
        ["auto", t("views:more.auto"), t("views:more.autoSub"), WorkflowIcon],
        ["stats", t("views:more.stats"), t("views:more.statsSub"), ChartNoAxesColumnIcon],
      ],
    },
  ] as const
  return (
    <Page title={t("views:more.title")} max={640}>
      <div className="flex flex-col gap-8">
        <div className="flex flex-col gap-3">
          <Panel>
            <Row icon={meAvatar} title={meName} sub={t("views:more.meSub")} onClick={() => go("#/settings/profile")} data-more-me><Chevron /></Row>
            <Row icon={<Tile I={UploadIcon} />} title={t("views:more.publications")} sub={t("views:more.publicationsSub")} onClick={() => go("#/publications")} data-more-nav="publications"><Chevron /></Row>
          </Panel>
          {ws && (
            <Panel>
              <DropdownMenu>
                <DropdownMenuTrigger
                  render={
                    <button
                      type="button"
                      className="flex w-full min-w-0 items-center gap-3 rounded-lg px-3 py-2.5 text-left transition-colors hover:bg-accent"
                      data-more-place
                      data-ws-switch
                    />
                  }
                >
                  <span className="flex size-8 shrink-0 items-center justify-center"><ActorAvatar actorId="steve" size={26} tooltip={false} /></span>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate type-body font-medium text-foreground">{ws.name}</span>
                    <span className="block truncate type-footnote text-muted-foreground">{macApp ? t("shell:space.label") : `${t("shell:space.label")} · ${hubName}`}</span>
                  </span>
                  <ChevronsUpDownIcon className="size-4 shrink-0 text-tertiary" />
                </DropdownMenuTrigger>
                <DropdownMenuContent align="start" className="min-w-64" data-place-menu>
                  <PlaceMenuItems hubs={hubs} onSwitchHub={switchHub} macApp={macApp} />
                </DropdownMenuContent>
              </DropdownMenu>
            </Panel>
          )}
        </div>
        {groups.map((group) => (
          <Section key={group.key} label={group.name} data-more-group={group.key}>
            <Panel>
              {group.rows.map(([h, title, s, I]) => (
                <Row key={h} icon={<Tile I={I} />} title={title} sub={s} onClick={() => go("#/" + h)} data-more-nav={h}><Chevron /></Row>
              ))}
            </Panel>
          </Section>
        ))}
        <Panel data-more-settings-block>
          <Row icon={<Tile I={SunMoonIcon} />} title={t("views:more.appearance")} sub={t(`core:theme.${themePref}`)} onClick={() => go("#/settings/look")} data-more-nav="settings/look"><Chevron /></Row>
          <Row icon={<Tile I={ShieldCheckIcon} />} title={t("views:more.permissions")} sub={t("views:more.permissionsSub")} onClick={() => go("#/settings/permissions")} data-more-nav="settings/permissions"><Chevron /></Row>
          <Row
            icon={<Tile I={SettingsIcon} />}
            title={
              <span className="flex items-center gap-1.5">
                <span>{t("views:more.settings")}</span>
                {hasHubUpdate && <span className="size-1.5 shrink-0 rounded-full bg-blue" aria-label={t("core:sidebar.updateDotAria")} data-more-settings-dot />}
              </span>
            }
            sub={t(st.owner ? "views:more.settingsSubAdmin" : "views:more.settingsSub")}
            onClick={() => go("#/settings")}
            data-more-nav="settings"
          >
            <Chevron />
          </Row>
        </Panel>
      </div>
    </Page>
  )
}

/* ═════════ 视觉规范: the living specimen lives in design-view.tsx ═════════ */
export { DesignView } from "@/design-view"

export function ImportDialog() {
  useShellStore()
  const t = useT()
  const [pick, setPick] = useState<string[]>([]), [busy, setBusy] = useState(false)
  useEffect(() => { void loadLocalSessions() }, [])
  const left = st.localSessions.filter((x) => !x.imported)
  const groups = [...new Set(left.map((x) => x.harness))]
  return (
    <Modal open wide title={t("views:import.title")} desc={t("views:import.desc")}
      footer={<><Button variant="outline" onClick={closeSheet}>{t("common:action.cancel")}</Button><Button disabled={!pick.length || busy} data-testid="import-go" onClick={async () => { setBusy(true); await importSessions(pick); setBusy(false); closeSheet(); go("#/sessions") }}>{busy && <Spinner className="size-3.5" />}{pick.length ? t("views:import.go", { count: pick.length }) : t("views:import.goNone")}</Button></>}>
      <div className="max-h-[60vh] overflow-y-auto">
      {left.length ? groups.map((h) => (
        <section key={h} className="mb-4"><SectionLabel>{t("views:import.onHub", { harness: runtimeName(h) ?? h })}</SectionLabel>
          <Group>{left.filter((x) => x.harness === h).map((x) => (
            <label key={x.key} className="flex cursor-pointer items-center gap-3 px-4 py-2.5 hover:bg-accent" data-import-opt={x.key}>
              <Checkbox checked={pick.includes(x.key)} onCheckedChange={(v) => setPick(v ? [...pick, x.key] : pick.filter((k) => k !== x.key))} />
              <span className="min-w-0 flex-1"><span className="block truncate type-body">{x.title}</span><span className="block truncate type-footnote text-muted-foreground"><span className="font-mono">{homeTilde(x.cwd)}</span> · {num(Math.max(1, Math.round(x.size / 1024)), { useGrouping: false })} KB</span></span>
              <span className="type-footnote text-muted-foreground">{tm(x.when)}</span>
            </label>))}</Group>
        </section>)) : <Empty title={st.localSessions.length ? t("views:import.allDone") : t("views:import.reading")} />}
      </div>
    </Modal>
  )
}
