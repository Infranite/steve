import { SessionPermission } from "@/approval"
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { cn } from "cn"
import { ArrowLeftIcon, ArrowRightLeftIcon, ChevronRightIcon, DownloadIcon, GitBranchIcon, InfoIcon, LockIcon, MoreHorizontalIcon, NetworkIcon, PackageIcon, PanelRightIcon, PencilIcon, SquareIcon, TrashIcon, WorkflowIcon, XIcon } from "lucide-react"
import { api, type RAnnotation } from "@/api"
import { stats } from "@/api/stats"
import type { HeroCue } from "@/bus"
import { SessionCards } from "@/thread/decision-card"
import { HarnessMark } from "@/components/harness-mark"
import { PlacementWhy } from "@/bot-dispatch"
import { SessionIdentity } from "@/components/session-identity"
import { Popover as AffectPopover } from "@/components/affect/popover-clean"
import { ResizableHandle, ResizablePanel, ResizablePanelGroup } from "@/components/affect/resizable-clean"
import { RunningNow, type RunningTask } from "@/components/affect/running-now"
import { Button } from "@/components/ui/button"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Input } from "@/components/ui/input"
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import { draftKey } from "@/composer-draft"
import { readFullTranscript, useTranscriptSelector } from "@/data/transcript"
import { activeSubtasksOf, autoModeWarningOf, type ActiveSubtask, type AutoModeClassifierWarning } from "@/data/transcript-model"
import { useIsMobile } from "@/hooks/use-mobile"
import { useT } from "@/i18n"
import {
  COMPOSER_REF_FOCUS_DELAY_MS,
  DESKTOP_XL_BREAKPOINT_PX,
  MUSE_MASCOT_PHONE_PX,
  MUSE_MASCOT_PX,
  MUSE_POKE_DISMISS_MS,
  SESSION_RAIL_WIDTH_PX,
  SHEET_CLOSE_FOCUS_DELAY_MS,
  WORKBENCH_PANE_DEFAULT_PCT,
  WORKBENCH_PANE_MAX_PCT,
  WORKBENCH_PANE_MIN_PCT,
  WORKBENCH_STREAM_DEFAULT_PCT,
  WORKBENCH_STREAM_MAX_PCT,
  WORKBENCH_STREAM_MIN_PCT,
} from "@/item-workbench/constants"
import { useDesktopLayout, useItemGit, useItemWorkflow, useWorkbenchState, type ComposerRefAttachment, type WorkbenchPinnedTab } from "@/item-workbench/state"
import { lazyView } from "@/lazy"
import { queueNote, QueueStrip } from "@/queue"
import { useHubQuery } from "@/data/use-hub-query"
import { Robot } from "@/robot"
import { botName, closedSt, getItem, getItems, getSession, hm, interrupt, sessPatch, sessRemove, sessSend, st, toast, useItem, useItemDetail, useSessionQueue, type Item, type Out, type Sess, useDeviceInventory } from "@/store"
import { Empty, go, openSheet, Page, Status, StatusDot } from "@/ui"
import { Composer, type ComposerHandle } from "@/composer"
import { formatEffortMapping } from "@/effort-picker"
import { AutoModeClassifierAlert, RunBar, Transcript } from "@/thread/transcript"
import { ProjectChip } from "@/view-shared"

const SessionPanel = lazyView(() => import("@/session/panel").then((m) => ({ default: m.SessionPanel })))
const ItemDebugDialog = lazyView(() => import("@/debug-panel").then((m) => ({ default: m.ItemDebugDialog })))
const RightWorkbench = lazyView(() => import("@/item-workbench/workbench").then((m) => ({ default: m.RightWorkbench })))
const WorkflowWorkbenchPane = lazyView(() => import("@/item-workbench/workflow-pane").then((m) => ({ default: m.WorkflowWorkbenchPane })))
const GitWorkbenchPane = lazyView(() => import("@/item-workbench/git-pane").then((m) => ({ default: m.GitWorkbenchPane })))
const OutputsWorkbenchPane = lazyView(() => import("@/item-workbench/outputs-pane").then((m) => ({ default: m.OutputsWorkbenchPane })))
const EmbeddedOutputPreview = lazyView(() => import("@/item-workbench/outputs-pane").then((m) => ({ default: m.EmbeddedOutputPreview })))
const DepsWorkbenchPane = lazyView(() => import("@/item-workbench/deps-pane").then((m) => ({ default: m.DepsWorkbenchPane })))

function activeSubtasksEqual(a: ActiveSubtask[], b: ActiveSubtask[]): boolean {
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    const x = a[i], y = b[i]
    if (x.childSteps !== y.childSteps || x.subtask.id !== y.subtask.id || x.subtask.status !== y.subtask.status
      || x.subtask.title !== y.subtask.title || x.subtask.progress !== y.subtask.progress
      || x.subtask.origin !== y.subtask.origin || x.subtask.can_cancel !== y.subtask.can_cancel) return false
  }
  return true
}

function SessionSubtasksPill({ k, run, ro }: { k: string; run: boolean; ro?: boolean }) {
  const t = useT()
  const activeSubtasks = useTranscriptSelector(ro || !run ? null : k, activeSubtasksOf, activeSubtasksEqual)
  if (ro || !run || !activeSubtasks.length) return null
  const runningTasks: RunningTask[] = activeSubtasks.map(({ subtask, childSteps }) => ({
    id: subtask.id,
    title: subtask.title || t(`core:subtask.origin.${subtask.origin}`),
    step: subtask.progress || t(`core:subtask.origin.${subtask.origin}`),
    done: childSteps,
    total: 0,
    state: subtask.status === "needs_you" ? "needs-you" : subtask.status === "queued" ? "paused" : "running",
    resumable: false,
    pausable: !!subtask.can_cancel,
  }))
  const anyCancellable = activeSubtasks.some(({ subtask }) => !!subtask.can_cancel)
  const focusSubtask = (id: string) => {
    const el = document.querySelector(`[data-subtask-id="${CSS.escape(id)}"]`)
    el?.scrollIntoView({ behavior: "smooth", block: "center" })
  }
  const cancelSubtask = async (id: string) => {
    try { await api.cancelSubtask(k, id) }
    catch (err) { toast((err as Error).message || t("core:error.generic")) }
  }
  /* the bar's quiet count of subtasks under way: flat (no lifted button), and on a phone left to the transcript's
   * subtask list (which can cancel them too). The wrapper hides it: the component's own unlayered display rule would
   * win over a utility on it */
  return <span className="max-sm:hidden"><RunningNow className="steve-rn-flat" tasks={runningTasks} align="end" onOpen={focusSubtask} onPause={anyCancellable ? cancelSubtask : undefined} labels={{ title: t("core:subtask.runningTitle"), pause: t("core:subtask.cancel") }} /></span>
}

function autoModeWarningEqual(a: AutoModeClassifierWarning | null, b: AutoModeClassifierWarning | null): boolean {
  if (a === b) return true
  if (!a || !b) return false
  return a.stopped === b.stopped && a.harness === b.harness && a.text === b.text
}

function SessionAutoModeWarning({ k, harness }: { k: string; harness?: string }) {
  const warning = useTranscriptSelector(k, autoModeWarningOf, autoModeWarningEqual)
  if (!warning) return null
  return <AutoModeClassifierAlert warning={warning} harnessFallback={harness} className="mb-2" />
}

function sessionStateToCue(stVal: Sess["st"]): HeroCue {
  if (stVal === "run") return "think"
  if (stVal === "wait") return "inspect"
  if (stVal === "ended") return "success"
  return "idle"
}

/**
 * Quiet, single-mascot Muse header at the top of SessionView.
 * - Includes an explicit, touch-friendly "回到事项 · <ID> <Title>" back link when linked to an item.
 * - Renders the ONLY live mascot on the session page (powered by Steve's shared
 *   MascotScheduler clock) — assistant turns in <Transcript> render zero mascots.
 */
function SessionMuseHeader({
  s,
  item,
  siblingIds,
  phone,
}: {
  s: Sess
  item: Item | null
  siblingIds: string[]
  phone: boolean
}) {
  const t = useT()
  const [pokeMsg, setPokeMsg] = useState<string | null>(null)
  const [pokeCue, setPokeCue] = useState<HeroCue | null>(null)
  const timer = useRef<number | null>(null)
  const botId = s.b ?? "steve"

  useEffect(() => {
    setPokeMsg(null)
    setPokeCue(null)
  }, [s.id])

  useEffect(() => () => {
    if (timer.current != null) window.clearTimeout(timer.current)
  }, [])

  if (s.ro && !item) return null

  const poke = () => {
    const msg =
      s.st === "run"
        ? t("views:item.muse.pokeRunning")
        : s.st === "wait"
          ? t("views:item.muse.pokeWaiting")
          : s.st === "ended"
            ? t(phone ? "views:item.muse.pokeDoneMobile" : "views:item.muse.pokeDone")
            : t("views:item.muse.pokeDefault")
    setPokeMsg(msg)
    setPokeCue(s.st === "ended" ? "love" : "affirm")
    if (timer.current != null) window.clearTimeout(timer.current)
    timer.current = window.setTimeout(() => {
      setPokeMsg(null)
      setPokeCue(null)
      timer.current = null
    }, MUSE_POKE_DISMISS_MS)
  }

  return (
    <div
      className="mb-5 flex flex-col gap-3 border-b border-border pb-4"
      data-session-muse-header
    >
      {item && (
        <div className="flex min-w-0 flex-wrap items-center gap-x-3" data-session-item-line>
        <a
          href={"#/items/" + item.id}
          title={`${item.id} · ${item.t}`}
          data-session-back-item={item.id}
          className="-ml-1 inline-flex min-h-8 max-w-full items-center gap-1.5 self-start rounded-md px-1 type-footnote text-muted-foreground transition-colors hover:text-foreground max-sm:min-h-9"
        >
          <ArrowLeftIcon className="size-3.5 shrink-0" />
          <span className="shrink-0">{t("views:session.backToItem")}</span>
          <span className="shrink-0 font-mono tabular-nums">{item.id}</span>
          <span className="min-w-0 truncate">{item.t}</span>
        </a>
        {/* the project the item belongs to: said here once, the bar keeps to the session */}
        {item.project && <ProjectChip id={item.project} className="type-footnote text-muted-foreground" />}
        </div>
      )}

      {!s.ro && (
        <div className="flex flex-wrap items-center gap-3">
          <button
            type="button"
            onClick={poke}
            aria-label={t("views:item.muse.pokeTitle", { bot: botName(botId) })}
            title={t("views:item.muse.pokeTitle", { bot: botName(botId) })}
            data-muse-mascot="session"
            data-muse-poke
            className="shrink-0 cursor-pointer rounded-full outline-none transition-transform duration-180 hover:scale-[1.04] active:scale-95 focus-visible:ring-2 focus-visible:ring-ring"
          >
            <Robot k={botId} size={phone ? MUSE_MASCOT_PHONE_PX : MUSE_MASCOT_PX} live cue={pokeCue ?? sessionStateToCue(s.st)} listenGlobalCue={false} />
          </button>

          <div className="min-w-0 flex-1">
            {/* who, which session and its state; the harness and model are the composer's label, the details the panel's */}
            <div className="flex flex-wrap items-baseline gap-2">
              <span className="type-headline text-foreground">{botName(botId)}</span>
              {s.n > 0 && <span className="type-footnote tabular-nums text-tertiary">#{s.n}</span>}
              <Status s={s.st} sess pill className="type-footnote" />
            </div>
            {pokeMsg && (
              <p className="mt-0.5 type-callout text-foreground/85 anim-in" data-muse-speech>
                {pokeMsg}
              </p>
            )}
          </div>

          {siblingIds.length > 1 && (
            <div className="flex flex-wrap items-center gap-3" data-session-siblings>
              {siblingIds.map((sid) => {
                const sib = getSession(sid)
                if (!sib) return null
                const on = sid === s.id
                return (
                  <button
                    key={sid}
                    type="button"
                    onClick={() => !on && go("#/sessions/" + sid)}
                    data-sibling-session={sid}
                    aria-current={on ? "page" : undefined}
                    className={cn(
                      "inline-flex h-6 cursor-pointer items-center gap-1.5 type-footnote tabular-nums transition-colors",
                      on ? "font-medium text-foreground" : "text-muted-foreground hover:text-foreground",
                    )}
                  >
                    <StatusDot s={sib.st} />
                    <span>#{sib.n}</span>
                  </button>
                )
              })}
            </div>
          )}
        </div>
      )}
    </div>
  )
}

export default function SessionView({ k, s }: { k: string; s?: Sess }) {
  const t = useT()
  const [renaming, setRenaming] = useState(false)
  const [exporting, setExporting] = useState(false)
  const [infoOpen, setInfoOpen] = useState(false)
  const [sheetTab, setSheetTab] = useState<WorkbenchPinnedTab>("session")
  const [sheetPreview, setSheetPreview] = useState<{ o: Out; focus?: string } | null>(null)
  const [composerRef, setComposerRef] = useState<ComposerRefAttachment | null>(null)
  const [debugOpen, setDebugOpen] = useState(false)
  const [devicePop, setDevicePop] = useState(false)
  const phone = useIsMobile()
  const wideXl = useDesktopLayout(DESKTOP_XL_BREAKPOINT_PX)
  const composer = useRef<ComposerHandle | null>(null)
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
  const totalsResult = useHubQuery(["stats", "session", k, !!s, s?.st === "run" ? 0 : s?.at], () => (s ? stats.session(k) : Promise.resolve(null)), { events: ["stats"], debounceMs: 200, live: !!s })
  const totals = totalsResult.data ?? undefined
  useSessionQueue(s?.id)
  const scroller = useRef<HTMLDivElement>(null)
  useEffect(() => {
    cancelScheduledFocus()
    setDebugOpen(false)
    setInfoOpen(false)
    setSheetTab("session")
    setSheetPreview(null)
    setComposerRef(null)
    setDevicePop(false)
    return cancelScheduledFocus
  }, [k])
  const devices = useDeviceInventory(!!s?.node)
  const itemSummary = useItem(s?.item) ?? null

  const wb = useWorkbenchState({
    view: "session",
    itemId: s?.item ?? k,
    hasActiveWorkflow: false,
    isBlocked: false,
  })
  const needItemExtras = !!s?.item && (wb.workbenchOpen || infoOpen)
  const itemDetail = useItemDetail(s?.item ?? "", needItemExtras)
  const i = itemDetail ?? itemSummary
  const wfTabVisible = !!s?.item && (wideXl ? wb.workbenchOpen && wb.activeTab === "workflow" : infoOpen && sheetTab === "workflow")
  const gitTabVisible = !!s?.item && (wideXl ? wb.workbenchOpen && (wb.activeTab === "git" || wb.activeTab.startsWith("diff:")) : infoOpen && sheetTab === "git")
  const wfQuery = useItemWorkflow(s?.item, i?.up, wfTabVisible)
  const gitQuery = useItemGit(s?.item, i?.up, gitTabVisible)
  const wfData = wfQuery.data ?? null
  const gitData = gitQuery.data ?? null

  const dependents = useMemo(() => {
    if (!i) return []
    return [...new Set([...i.dependents, ...getItems().filter((x) => x.deps?.includes(i.id)).map((x) => x.id)])].flatMap((depId) => getItem(depId) ?? [])
  }, [i])

  if (!s) return <Page title={t("views:session.title")} back={["#/sessions", t("views:sessions.title")]}><Empty title={t("views:session.notFound")} /></Page>
  const run = s.st === "run"
  const canHandoff = !s.ro && !!s.item && (!i || !closedSt(i.st))
  const device = s.node && devices.find((d) => d.node_id === s.node || d.id === s.node)
  const siblingIds = i?.ss ?? []

  const handleAttachRef = (ref: ComposerRefAttachment) => {
    cancelScheduledFocus()
    setComposerRef(ref)
    if (infoOpen) {
      setInfoOpen(false)
      scheduleFocus(() => composer.current?.focus(), COMPOSER_REF_FOCUS_DELAY_MS)
    } else {
      // When the sheet is not open, the composer is already mounted; focus synchronously.
      composer.current?.focus()
    }
  }

  const exportMd = async () => {
    setExporting(true)
    try {
      const turns = await readFullTranscript(k)
      const lines = turns.flatMap((turn) => turn.ev.map((e) => e[0] === "u" ? t("views:session.exportYou") + e[1] : e[0] === "hi" ? "> " + e[1] : e[0] === "a" ? e[1] : e[0] === "tool" ? "- " + e[2] + " " + e[3] : e[0] === "sys" ? "_" + e[1] + "_" : "").filter(Boolean))
      const a = document.createElement("a")
      const url = URL.createObjectURL(new Blob([`# ${s.title}\n\n`, lines.join("\n\n")], { type: "text/markdown" }))
      a.href = url; a.download = `${s.title.slice(0, 40)}.md`; a.click()
      setTimeout(() => URL.revokeObjectURL(url), 0)
      toast(t("views:session.exported"))
    } catch (error) { toast((error as Error).message || t("core:error.generic")) }
    finally { setExporting(false) }
  }
  const menu = (
    <DropdownMenu>
      <DropdownMenuTrigger render={<Button variant="ghost" size="icon-sm" aria-label={t("common:action.more")} className="text-muted-foreground" data-session-menu />}><MoreHorizontalIcon /></DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-40">
        {canHandoff && <DropdownMenuItem onClick={() => openSheet("handoff", { item: s.item, session: k })} data-handoff><ArrowRightLeftIcon />{t("views:session.handoff")}</DropdownMenuItem>}
        {!s.ro && <DropdownMenuItem onClick={() => setRenaming(true)} data-rename><PencilIcon />{t("views:session.rename")}</DropdownMenuItem>}
        <DropdownMenuItem disabled={exporting} onClick={exportMd} data-export><DownloadIcon />{t("views:session.export")}</DropdownMenuItem>
        {s.item && <DropdownMenuItem onClick={() => setDebugOpen(true)} data-session-debug>{t("views:debug.open")}</DropdownMenuItem>}
        {!s.ro && s.st === "idle" && <DropdownMenuItem onClick={() => sessPatch(k, { st: "ended" }, t("views:session.ended"))} data-end><SquareIcon />{t("views:session.end")}</DropdownMenuItem>}
        {s.ro && <><DropdownMenuSeparator /><DropdownMenuItem variant="destructive" onClick={() => { go("#/sessions"); sessRemove(k) }} data-remove-import><TrashIcon />{t("views:session.remove")}</DropdownMenuItem></>}
      </DropdownMenuContent>
    </DropdownMenu>
  )

  const sessionPage = (
    <Page key={k} virtual noTitle title={t("views:session.numbered", { n: s.n })} back={i ? ["#/items/" + i.id, i.id] : ["#/sessions", t("views:sessions.title")]} max={720} center scrollRef={scroller}
      bar={<div className="flex min-w-0 items-center gap-2" data-session-bar><span className="truncate type-headline">{s.n ? t("views:session.numberedBar", { n: s.n }) : ""}{renaming ? <Input autoFocus defaultValue={s.title} className="inline-flex h-7 w-56 rounded-md" data-rename-input onBlur={(e) => { const v = e.target.value.trim(); if (v && v !== s.title) sessPatch(k, { title: v }, t("views:session.renamed")); setRenaming(false) }} onKeyDown={(e) => e.key === "Enter" && (e.target as HTMLInputElement).blur()} /> : s.title}</span></div>}
      actions={<>
        <SessionSubtasksPill k={k} run={run} ro={s.ro} />
        {wideXl && (
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  size="icon-sm"
                  variant="ghost"
                  className={cn("text-muted-foreground", wb.workbenchOpen && "bg-accent text-foreground")}
                  aria-label={wb.workbenchOpen ? t("views:item.workbench.collapse") : t("views:item.workbench.expand")}
                  onClick={() => wb.setWorkbenchOpen((v) => !v)}
                  data-session-workbench-toggle
                />
              }
            >
              <PanelRightIcon />
            </TooltipTrigger>
            <TooltipContent>{wb.workbenchOpen ? t("views:item.workbench.collapse") : t("views:item.workbench.expand")}</TooltipContent>
          </Tooltip>
        )}
        <Button size="icon-sm" variant="ghost" className="text-muted-foreground sm:hidden" aria-label={t("views:session.info")} onClick={() => setInfoOpen(true)} data-session-info><PanelRightIcon /></Button>
        <Button size="sm" variant="ghost" className="hidden text-muted-foreground sm:inline-flex xl:hidden" onClick={() => setInfoOpen(true)} data-session-info-wide><PanelRightIcon />{t("views:session.info")}</Button>
        {s.ro && <span className="inline-flex items-center gap-1 type-footnote text-muted-foreground"><LockIcon className="size-3" />{t("views:session.readOnly")}</span>}
        {menu}
      </>}
      footer={
        /* full-width quiet dock boundary separating the transcript from runtime + RunBar + composer, while keeping the
         * inner reading column aligned and centered with the transcript */
        <div className="w-full shrink-0 border-t border-border bg-sidebar/95 backdrop-blur-xl" data-session-footer>
          <div className="mx-auto w-full max-w-[824px] px-4 pb-[76px] pt-2 sm:px-8 lg:pb-5"><div>
            {/* where it runs and what it may do, in one quiet line; the reasoning effort, an unreported context and why it
              *  was placed there open under 运行细节 (the panel has the rest). The Bot is the header's */}
            <Collapsible data-session-runtime-wrap>
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-2 type-footnote text-tertiary" data-session-runtime>
                {s.ro && <span data-runtime-harness><SessionIdentity session={s} showNode={false} showStatus={false} /></span>}
                {device
                  ? (
                    <span className="relative inline-flex">
                      <button
                        type="button"
                        onClick={() => setDevicePop((x) => !x)}
                        className="cursor-pointer underline decoration-current/35 underline-offset-3 hover:text-foreground"
                        data-runtime-device
                      >
                        {t("views:session.runsOn", { device: device.name })}
                      </button>
                      <AffectPopover
                        open={devicePop}
                        onClose={() => setDevicePop(false)}
                        side="bottom"
                        align="start"
                        width={280}
                        data-runtime-device-popover
                      >
                        <div className="flex flex-col gap-2 type-footnote">
                          {s.placement
                            ? <PlacementWhy value={s.placement} detail />
                            : <p className="text-muted-foreground">{t("views:session.runsOnTip")}</p>}
                          <a
                            href={"#/settings/mydevices/nodes/" + encodeURIComponent(device.id)}
                            onClick={() => setDevicePop(false)}
                            className="w-fit font-medium text-foreground underline decoration-current/35 underline-offset-3"
                            data-runtime-device-link
                          >
                            {t("views:session.openDevice")}
                          </a>
                        </div>
                      </AffectPopover>
                    </span>
                  )
                  : s.node ? <span data-runtime-device>{t("views:session.runsOn", { device: s.node })}</span> : null}
                <SessionPermission id={k} showApplied={false} />
                {!s.ro && (
                  <CollapsibleTrigger className="group/rt inline-flex cursor-pointer items-center gap-0.5 hover:text-foreground" data-session-runtime-more>
                    {t("views:session.runtimeMore")}<ChevronRightIcon className="size-3 transition-transform duration-180 group-data-[panel-open]/rt:rotate-90" />
                  </CollapsibleTrigger>
                )}
                {composerRef && (
                  <span className="inline-flex items-center gap-1 rounded-md bg-muted px-2 py-0.5 text-foreground/85" data-composer-ref>
                    <span className="max-w-48 truncate">{t("views:item.workbench.refAttach.label", { title: composerRef.label })}</span>
                    <button type="button" aria-label={t("views:item.workbench.refAttach.clear")} onClick={() => setComposerRef(null)} className="cursor-pointer rounded hover:bg-accent"><XIcon className="size-3" /></button>
                  </span>
                )}
              </div>
              {!s.ro && (
                <CollapsibleContent>
                  <div className="mb-2 flex flex-col gap-1 border-l border-border/60 pl-2 type-footnote text-tertiary" data-session-runtime-details>
                    <span>{t("views:session.effortLabel")} <span className="text-muted-foreground" data-session-effort-mapping>{formatEffortMapping(t, s.effortMapping, s.h, s.reasoningEffort)}</span></span>
                    {!s.contextKnown && <span data-session-ctx-unreported>{t("views:session.ctxLabel")} <span className="text-muted-foreground">{t("views:session.unreported")}</span></span>}
                    {s.placement && <PlacementWhy value={s.placement} />}
                  </div>
                </CollapsibleContent>
              )}
            </Collapsible>
            {!s.ro && <SessionAutoModeWarning k={k} harness={s.h} />}
            <RunBar k={k} />
            {s.ro ? (
              <div className="flex flex-wrap items-center gap-3 rounded-xl bg-muted/60 px-4 py-3" data-readonly>
                <LockIcon className="size-4 text-muted-foreground" /><span className="min-w-0 flex-1 type-callout text-muted-foreground">{t("views:session.readOnlyNote", { src: s.h ? t("views:session.srcLocal", { h: s.h }) : s.src })}</span>
                <Button size="sm" variant="outline" onClick={() => openSheet("fork", { k })}>{t("views:session.toItem")}</Button>
              </div>
            ) : <Composer key={k} draftKey={draftKey(st.workspace?.id, "session", k)} handle={composer} testId="session" model={hm(s)} modelIcon={<HarnessMark harness={s.harness ?? s.h} />} placeholder={s.st === "ended" ? t("views:session.endedPlaceholder") : t("views:session.placeholder")}
              /* while a turn runs Enter steers it (插话) and ⌥ Enter queues (排队); Stop and Esc interrupt it */
              busy={run} steers onStop={() => interrupt(k)} onSend={(text, files, _refs, _mentions, _id, how) => {
                const body = composerRef ? `[${composerRef.label}] ${text}`.trim() : text
                setComposerRef(null)
                return sessSend(k, body, how, files)
              }}
              queue={<QueueStrip sid={k} rows={s.queue} note={queueNote(s)} starting={s.starting} composer={composer} />}
              context={s.contextKnown ? { value: s.ctx / 100, title: t("views:session.ctxUsed", { pct: s.ctx }) } : undefined} />}
          </div></div>
        </div>
      }>
      <div className="pt-5">
        <SessionMuseHeader s={s} item={i} siblingIds={siblingIds} phone={phone} />
        <Transcript k={k} scroll={scroller} />
        <SessionCards k={k} />
      </div>
    </Page>
  )

  const sheetTabs: { id: WorkbenchPinnedTab; label: string; icon: ReactNode }[] = [
    { id: "session", label: t("views:item.workbench.tabs.session"), icon: <InfoIcon className="size-3.5" /> },
    { id: "git", label: t("views:item.workbench.tabs.git"), icon: <GitBranchIcon className="size-3.5" /> },
    ...(i
      ? [
          { id: "outputs" as const, label: t("views:item.workbench.tabs.outputs"), icon: <PackageIcon className="size-3.5" /> },
          { id: "workflow" as const, label: t("views:item.workbench.tabs.workflow"), icon: <WorkflowIcon className="size-3.5" /> },
          { id: "deps" as const, label: t("views:item.workbench.tabs.deps"), icon: <NetworkIcon className="size-3.5" /> },
        ]
      : []),
  ]

  return (
    <div className="flex h-full min-h-0">
      {/* B1: keep `sessionPage` permanently anchored at child index 0 inside one stable ResizablePanelGroup
          so toggling the workbench never unmounts `<Transcript>` or resets scroll. */}
      <ResizablePanelGroup direction="horizontal" className="h-full min-h-0 flex-1">
        <ResizablePanel
          key="stream"
          id="session-stream"
          defaultSize={WORKBENCH_STREAM_DEFAULT_PCT}
          minSize={WORKBENCH_STREAM_MIN_PCT}
          maxSize={WORKBENCH_STREAM_MAX_PCT}
          className="min-h-0 min-w-0"
          style={!wideXl || !wb.workbenchOpen ? { flex: "1 1 0px" } : undefined}
        >
          {sessionPage}
        </ResizablePanel>
        {wideXl && wb.workbenchOpen ? (
          <ResizableHandle key="handle" withHandle aria-label={t("views:item.workbench.resizeAria")} />
        ) : null}
        <ResizablePanel
          key="workbench"
          id="session-workbench"
          defaultSize={WORKBENCH_PANE_DEFAULT_PCT}
          minSize={WORKBENCH_PANE_MIN_PCT}
          maxSize={WORKBENCH_PANE_MAX_PCT}
          className={cn(
            "min-h-0 min-w-0",
            !wideXl ? "hidden" : !wb.workbenchOpen && "flex flex-col border-l border-border bg-sidebar",
          )}
          style={!wideXl ? { flex: "0 0 0px" } : !wb.workbenchOpen ? { flex: `0 0 ${SESSION_RAIL_WIDTH_PX}px` } : undefined}
          data-session-panel={wideXl ? "" : undefined}
        >
          {wideXl && (
            wb.workbenchOpen ? (
              <RightWorkbench
                view="session"
                item={i}
                dependents={dependents}
                activeSessionId={k}
                activeTab={wb.activeTab}
                onSelectTab={wb.setActiveTab}
                openTabs={wb.openTabs}
                onOpenOutputTab={wb.openOutputTab}
                onOpenDiffTab={wb.openDiffTab}
                onCloseTab={wb.closeTab}
                onSelectSession={(sid) => go("#/sessions/" + sid)}
                onAttachRef={handleAttachRef}
                onReviewOutput={() => { cancelScheduledFocus(); wb.closeTab(wb.activeTab); composer.current?.focus() }}
                workflow={wfData}
                workflowLoading={wfQuery.loading}
                workflowError={wfQuery.error?.message ?? null}
                onRetryWorkflow={() => void wfQuery.reload()}
                git={gitData}
                gitLoading={gitQuery.loading}
                gitError={gitQuery.error?.message ?? null}
                onRetryGit={() => void gitQuery.retry()}
                sessionPanelSlot={!infoOpen ? <SessionPanel k={k} tot={totals} showOutputs={false} /> : null}
                onCollapse={() => wb.setWorkbenchOpen(false)}
              />
            ) : (
              <>
                <div className="flex h-12 shrink-0 items-center justify-between gap-2 border-b border-border px-4" data-session-panel-head>
                  <div className="flex min-w-0 items-center gap-0.5 overflow-x-auto [scrollbar-width:none]" role="tablist">
                    <button
                      type="button"
                      role="tab"
                      aria-selected={true}
                      aria-label={t("views:session.info")}
                      data-session-rail-tab="session"
                      className="shrink-0 rounded-md bg-accent/80 px-1.5 py-0.5 type-footnote font-medium text-foreground"
                    >
                      {t("views:session.info")}
                    </button>
                    {([
                      ["git", t("views:item.workbench.tabs.git")],
                      ...(i
                        ? ([
                            ["outputs", t("views:item.workbench.tabs.outputs")],
                            ["workflow", t("views:item.workbench.tabs.workflow")],
                          ] as const)
                        : []),
                    ] as const).map(([tabId, label]) => (
                      <button
                        key={tabId}
                        type="button"
                        role="tab"
                        aria-selected={false}
                        aria-label={label}
                        onClick={() => wb.focusPinnedTab(tabId)}
                        data-session-rail-tab={tabId}
                        className="shrink-0 cursor-pointer rounded-md px-1.5 py-0.5 type-footnote text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>
                <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-5 pb-8 pt-5" data-session-panel-scroll>{!infoOpen && <SessionPanel k={k} tot={totals} onOpenOutput={i ? (o) => wb.openOutputTab(o) : undefined} />}</div>
              </>
            )
          )}
        </ResizablePanel>
      </ResizablePanelGroup>

      {debugOpen && s.item && <ItemDebugDialog item={s.item} session={k} onClose={() => setDebugOpen(false)} />}

      {/* narrower than the panel's room: the same panel + workbench tabs as a sheet */}
      <Sheet open={infoOpen} onOpenChange={(o) => { setInfoOpen(o); if (!o) setSheetPreview(null) }}>
        <SheetContent side={phone ? "bottom" : "right"} showCloseButton={false} className={cn("gap-0 overflow-hidden bg-sidebar p-0", phone ? "max-h-[88dvh] rounded-t-2xl" : "w-[92vw] max-w-[380px]!")} data-session-sheet>
          <div className="flex h-12 shrink-0 items-center gap-2 border-b border-sidebar-border px-4"><SheetTitle className="min-w-0 flex-1 truncate type-headline">{t("views:sessionPanel.sheet")}</SheetTitle><Button size="icon-sm" variant="ghost" className="text-muted-foreground" aria-label={t("common:action.close")} onClick={() => setInfoOpen(false)}><XIcon /></Button></div>
          <div className="flex shrink-0 items-center gap-1 overflow-x-auto border-b border-sidebar-border px-3 py-1.5 [scrollbar-width:none]" role="tablist">
            {sheetTabs.map((tab) => {
              const on = sheetTab === tab.id && !sheetPreview
              return (
                <button
                  key={tab.id}
                  type="button"
                  role="tab"
                  aria-selected={on}
                  onClick={() => { setSheetPreview(null); setSheetTab(tab.id) }}
                  className={cn(
                    "inline-flex h-7 shrink-0 cursor-pointer items-center gap-1 rounded-md px-2 type-footnote transition-colors",
                    on ? "bg-accent font-medium text-foreground" : "text-muted-foreground hover:bg-accent/70 hover:text-foreground",
                  )}
                >
                  {tab.icon}
                  <span>{tab.label}</span>
                </button>
              )
            })}
          </div>
          <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 pb-[max(2rem,env(safe-area-inset-bottom))] pt-4" data-session-sheet-body>
            {infoOpen && (
              sheetPreview && i ? (
                <EmbeddedOutputPreview
                  item={i.id}
                  outs={i.outs}
                  anns={i.anns as RAnnotation[]}
                  out={sheetPreview.o}
                  focus={sheetPreview.focus}
                  onOpenOther={(o, focus) => setSheetPreview({ o, focus })}
                  onReview={() => { setSheetPreview(null); setInfoOpen(false); scheduleFocus(() => composer.current?.focus(), SHEET_CLOSE_FOCUS_DELAY_MS) }}
                />
              ) : sheetTab === "session" ? (
                <SessionPanel k={k} tot={totals} showOutputs={!i} />
              ) : sheetTab === "git" ? (
                <GitWorkbenchPane
                  itemId={i?.id ?? null}
                  resetKey={i?.id ?? k}
                  git={gitData}
                  loading={gitQuery.loading}
                  error={gitQuery.error?.message ?? null}
                  onRetry={() => void gitQuery.retry()}
                  branchFallback={i?.branch ?? undefined}
                  sessionIds={i?.ss ?? [k]}
                  onAttachRef={handleAttachRef}
                />
              ) : sheetTab === "outputs" && i ? (
                <OutputsWorkbenchPane outs={i.outs} anns={i.anns as RAnnotation[]} onOpenOutput={(o) => setSheetPreview({ o })} />
              ) : sheetTab === "workflow" ? (
                <WorkflowWorkbenchPane run={wfData?.run ?? null} loading={wfQuery.loading} error={wfQuery.error?.message ?? null} onRetry={() => void wfQuery.reload()} showSubtasks />
              ) : sheetTab === "deps" && i ? (
                <DepsWorkbenchPane item={i} dependents={dependents} />
              ) : null
            )}
          </div>
        </SheetContent>
      </Sheet>
    </div>
  )
}

