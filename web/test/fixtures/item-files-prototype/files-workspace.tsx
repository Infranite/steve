import { useEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { cn } from "cn"
import {
  ChevronDownIcon,
  ChevronLeftIcon,
  ChevronRightIcon,
  CircleCheckIcon,
  Columns2Icon,
  FileArchiveIcon,
  FileCodeIcon,
  FileImageIcon,
  FileSpreadsheetIcon,
  FileTextIcon,
  FilterIcon,
  FolderIcon,
  FolderOpenIcon,
  GitBranchIcon,
  GlobeIcon,
  MoreHorizontalIcon,
  PanelLeftIcon,
  PauseIcon,
  PlayIcon,
  PresentationIcon,
  StarIcon,
  XIcon,
} from "lucide-react"
import { Breadcrumb } from "@/components/affect/breadcrumb-clean"
import { ResizableHandle, ResizablePanel, ResizablePanelGroup } from "@/components/affect/resizable-clean"
import { HarnessMark } from "@/components/harness-mark"
import { Button } from "@/components/ui/button"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet"
import { itemState } from "@/item-state"
import { DESKTOP_LG_BREAKPOINT_PX } from "@/item-workbench/constants"
import { useDesktopLayout } from "@/item-workbench/state"
import { Robot } from "@/robot"
import { botName, closedSt, getSession, hm, star, toast, useItemDetail, useSession } from "@/store"
import { useItemState } from "@/data/sync"
import { useT } from "@/i18n"
import { Meta, Segmented, Status, StatusDot } from "@/ui"
import { ProjectChip } from "@/view-shared"
import type { FileKind, ProtoFile, ScenarioData } from "./data"
import { FilePreviewPane } from "./file-viewers"
import { EmbeddedSessionPane, type QuotedRefItem } from "./session-pane"

export type PaneTab =
  | { id: string; kind: "session"; sessionId: string }
  | { id: string; kind: "file"; path: string; preview: boolean }

export interface PaneState {
  id: string
  tabs: PaneTab[]
  activeTabId: string
}

type TreeNode =
  | { kind: "dir"; name: string; path: string; children: TreeNode[] }
  | { kind: "file"; name: string; file: ProtoFile }

function buildFileTree(files: ProtoFile[]): TreeNode[] {
  type DirMut = { dirs: Map<string, DirMut>; files: ProtoFile[] }
  const root: DirMut = { dirs: new Map(), files: [] }

  for (const f of files) {
    const parts = f.path.split("/")
    let cur = root
    for (let i = 0; i < parts.length - 1; i++) {
      const seg = parts[i]
      let sub = cur.dirs.get(seg)
      if (!sub) {
        sub = { dirs: new Map(), files: [] }
        cur.dirs.set(seg, sub)
      }
      cur = sub
    }
    cur.files.push(f)
  }

  const toNodes = (dir: DirMut, prefix: string): TreeNode[] => {
    const dirNodes: TreeNode[] = [...dir.dirs.entries()].map(([name, child]) => {
      const path = prefix ? `${prefix}/${name}` : name
      return { kind: "dir", name, path, children: toNodes(child, path) }
    })
    const fileNodes: TreeNode[] = dir.files.map((file) => ({
      kind: "file",
      name: file.path.split("/").pop() || file.path,
      file,
    }))
    return [...dirNodes, ...fileNodes]
  }

  return toNodes(root, "")
}

function fileIcon(kind: FileKind, className = "size-3.5 shrink-0 text-muted-foreground") {
  switch (kind) {
    case "code":
      return <FileCodeIcon className={className} />
    case "markdown":
    case "word":
    case "pdf":
      return <FileTextIcon className={className} />
    case "image":
      return <FileImageIcon className={className} />
    case "html":
      return <GlobeIcon className={className} />
    case "sheet":
      return <FileSpreadsheetIcon className={className} />
    case "ppt":
      return <PresentationIcon className={className} />
    default:
      return <FileArchiveIcon className={className} />
  }
}

function fileBadgeTone(label?: string): string {
  if (!label) return ""
  if (label === "A" || label === "新" || label === "交付·新") return "text-success"
  if (label === "D" || label === "删") return "text-destructive"
  if (label === "交付") return "text-blue"
  return "text-attention"
}

function hasLiveDotInNode(node: TreeNode, editingActive: boolean, refreshedFiles: Set<string>): boolean {
  if (!editingActive) return false
  if (node.kind === "file") return !!node.file.updatedByAgent && !refreshedFiles.has(node.file.path)
  return node.children.some((c) => hasLiveDotInNode(c, editingActive, refreshedFiles))
}

function SessionTabChip({ sid }: { sid: string }) {
  const s = useSession(sid) ?? getSession(sid)
  if (!s) return <span>会话</span>
  return (
    <>
      <Robot k={s.b ?? "steve"} size={15} />
      <span className="font-mono text-tertiary">#{s.n}</span>
      <span className="truncate">{botName(s.b ?? "steve")}</span>
      <StatusDot s={s.st} className="size-1.5" />
    </>
  )
}

function SessionRailRow({
  sid,
  filtered,
  onToggleFilter,
  onOpenSplit,
}: {
  sid: string
  filtered: boolean
  onToggleFilter: () => void
  onOpenSplit: () => void
}) {
  const s = useSession(sid) ?? getSession(sid)
  if (!s) return null
  return (
    <div
      className={cn(
        "group/srow flex items-center gap-1 rounded-lg px-1.5 py-1 transition-colors",
        filtered ? "bg-blue/[0.08]" : "hover:bg-accent/65",
      )}
      data-rail-session={sid}
    >
      <button
        type="button"
        onClick={onOpenSplit}
        className="flex min-w-0 flex-1 cursor-pointer items-center gap-2 text-left"
      >
        <Robot k={s.b ?? "steve"} size={24} />
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5">
            <span className="font-mono type-footnote text-tertiary">#{s.n}</span>
            <span className="truncate type-callout font-medium text-foreground">{botName(s.b ?? "steve")}</span>
            <Status s={s.st} sess className="ml-auto shrink-0" />
          </div>
          <div className="flex items-center gap-1.5 truncate type-footnote text-muted-foreground">
            <HarnessMark harness={s.harness ?? s.h} className="size-3 shrink-0" />
            <span className="truncate">{s.title || hm(s)}</span>
          </div>
        </div>
      </button>

      <div className="flex shrink-0 items-center gap-0.5">
        <button
          type="button"
          title={filtered ? "取消按会话筛选" : `仅看 #${s.n} 改动`}
          aria-label={`按 #${s.n} 筛选`}
          aria-pressed={filtered}
          onClick={onToggleFilter}
          data-filter-session={sid}
          className={cn(
            "flex size-6 cursor-pointer items-center justify-center rounded-md transition-colors",
            filtered ? "bg-blue/15 text-blue" : "text-tertiary hover:bg-accent hover:text-foreground",
          )}
        >
          <FilterIcon className="size-3" />
        </button>
        <button
          type="button"
          title={`分屏并排打开 #${s.n}`}
          aria-label={`分屏打开 #${s.n}`}
          onClick={onOpenSplit}
          data-split-session={sid}
          className="flex size-6 cursor-pointer items-center justify-center rounded-md text-tertiary transition-colors hover:bg-accent hover:text-foreground"
        >
          <Columns2Icon className="size-3" />
        </button>
      </div>
    </div>
  )
}

export function FilesWorkspace({
  scenario,
  isDark,
  layout,
  editingActive,
  initialPreviewPath,
  initialQuoted,
  initialDrawerOpen,
  headerExtra,
  onSwitchToOverview,
  onToggleEditing,
}: {
  scenario: ScenarioData
  isDark: boolean
  layout: "default" | "split-sessions"
  editingActive: boolean
  initialPreviewPath?: string
  initialQuoted: boolean
  initialDrawerOpen: boolean
  headerExtra: ReactNode
  onSwitchToOverview: () => void
  onToggleEditing: () => void
}) {
  const t = useT()
  const desktop = useDesktopLayout(DESKTOP_LG_BREAKPOINT_PX)
  const item = useItemDetail(scenario.itemId)
  const work = useItemState(scenario.itemId)

  const primarySess = scenario.sessions[0]
  const secondarySess = scenario.sessions[1]
  const drawerBodyRef = useRef<HTMLDivElement | null>(null)

  const buildInitialPanes = (): PaneState[] => {
    if (layout === "split-sessions" && secondarySess) {
      return [
        {
          id: "pane-1",
          tabs: [{ id: `sess:${primarySess.id}`, kind: "session", sessionId: primarySess.id }],
          activeTabId: `sess:${primarySess.id}`,
        },
        {
          id: "pane-2",
          tabs: [{ id: `sess:${secondarySess.id}`, kind: "session", sessionId: secondarySess.id }],
          activeTabId: `sess:${secondarySess.id}`,
        },
      ]
    }
    const openFile = initialPreviewPath || scenario.defaultOpenFilePath
    return [
      {
        id: "pane-1",
        tabs: [{ id: `sess:${primarySess.id}`, kind: "session", sessionId: primarySess.id }],
        activeTabId: `sess:${primarySess.id}`,
      },
      {
        id: "pane-2",
        tabs: [{ id: `file:${openFile}`, kind: "file", path: openFile, preview: false }],
        activeTabId: `file:${openFile}`,
      },
    ]
  }

  const [panes, setPanes] = useState<PaneState[]>(buildInitialPanes)
  const [focusedPaneId, setFocusedPaneId] = useState<string>("pane-1")
  const [treeFilter, setTreeFilter] = useState<"changed" | "all">("changed")
  const [sessionFilter, setSessionFilter] = useState<string | null>(null)
  const [scopeId, setScopeId] = useState<string>(scenario.scopeOptions[0]?.id ?? "main")
  const [collapsedDirs, setCollapsedDirs] = useState<Record<string, boolean>>({})
  const [refreshedFiles, setRefreshedFiles] = useState<Set<string>>(() => new Set())
  const [drawerOpen, setDrawerOpen] = useState<boolean>(initialDrawerOpen)
  const [focusTickBySession, setFocusTickBySession] = useState<Record<string, number>>({})
  const [refsBySession, setRefsBySession] = useState<Record<string, QuotedRefItem[]>>(() =>
    initialQuoted
      ? {
          [primarySess.id]: [
            {
              id: "init-ref",
              label: scenario.initialQuoteLabel,
            },
          ],
        }
      : {},
  )

  useEffect(() => {
    setPanes(buildInitialPanes())
    setFocusedPaneId("pane-1")
    setTreeFilter(initialPreviewPath && !scenario.files.find((f) => f.path === initialPreviewPath)?.changed ? "all" : "changed")
    setSessionFilter(null)
    setCollapsedDirs({})
    setRefreshedFiles(new Set())
    setDrawerOpen(initialDrawerOpen)
  }, [scenario.id, layout, initialPreviewPath, initialDrawerOpen]) // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (!editingActive) setRefreshedFiles(new Set())
  }, [editingActive])

  const changedCount = useMemo(() => scenario.files.filter((f) => f.changed).length, [scenario.files])
  const visibleFiles = useMemo(() => {
    return scenario.files.filter((f) => {
      if (treeFilter === "changed" && !f.changed) return false
      if (sessionFilter && f.sessionId !== sessionFilter) return false
      return true
    })
  }, [scenario.files, treeFilter, sessionFilter])

  const treeNodes = useMemo(() => buildFileTree(visibleFiles), [visibleFiles])
  const activeSessionFilterObj = scenario.sessions.find((s) => s.id === sessionFilter)

  const openFileTab = (path: string, pin: boolean) => {
    const tabId = `file:${path}`
    setPanes((prev) => {
      // If already open in any pane, focus it (and pin if double-clicked)
      const existingIdx = prev.findIndex((p) => p.tabs.some((t) => t.id === tabId))
      if (existingIdx >= 0) {
        return prev.map((p, idx) =>
          idx !== existingIdx
            ? p
            : {
                ...p,
                activeTabId: tabId,
                tabs: p.tabs.map((t) => (t.id === tabId && t.kind === "file" ? { ...t, preview: pin ? false : t.preview } : t)),
              },
        )
      }

      // Auto-split second pane on desktop when only 1 pane exists
      if (desktop && prev.length === 1) {
        const newPane: PaneState = {
          id: "pane-2",
          tabs: [{ id: tabId, kind: "file", path, preview: !pin }],
          activeTabId: tabId,
        }
        setFocusedPaneId("pane-2")
        return [...prev, newPane]
      }

      // Target pane: prefer right pane on desktop if opening a file, or focused pane on mobile
      const targetIdx = desktop && prev.length > 1 ? 1 : 0
      return prev.map((p, idx) => {
        if (idx !== targetIdx) return p
        if (pin) {
          return {
            ...p,
            activeTabId: tabId,
            tabs: [...p.tabs.filter((t) => !(t.kind === "file" && t.preview)), { id: tabId, kind: "file", path, preview: false }],
          }
        }
        const previewIdx = p.tabs.findIndex((t) => t.kind === "file" && t.preview)
        const nextTabs =
          previewIdx >= 0
            ? p.tabs.map((t, ti) => (ti === previewIdx ? { id: tabId, kind: "file" as const, path, preview: true } : t))
            : [...p.tabs, { id: tabId, kind: "file" as const, path, preview: true }]
        return { ...p, tabs: nextTabs, activeTabId: tabId }
      })
    })
    if (!desktop) setDrawerOpen(false)
  }

  const openSessionSplit = (sid: string) => {
    const tabId = `sess:${sid}`
    setPanes((prev) => {
      const existingIdx = prev.findIndex((p) => p.tabs.some((t) => t.id === tabId))
      if (existingIdx >= 0) {
        setFocusedPaneId(prev[existingIdx].id)
        return prev.map((p, idx) => (idx === existingIdx ? { ...p, activeTabId: tabId } : p))
      }
      if (desktop) {
        if (prev.length === 1) {
          setFocusedPaneId("pane-2")
          return [...prev, { id: "pane-2", tabs: [{ id: tabId, kind: "session", sessionId: sid }], activeTabId: tabId }]
        }
        setFocusedPaneId("pane-2")
        return prev.map((p, idx) =>
          idx === 1 ? { ...p, tabs: [{ id: tabId, kind: "session", sessionId: sid }, ...p.tabs.filter((t) => t.id !== tabId)], activeTabId: tabId } : p,
        )
      }
      return prev.map((p, idx) =>
        idx === 0 ? { ...p, tabs: [{ id: tabId, kind: "session", sessionId: sid }, ...p.tabs.filter((t) => t.id !== tabId)], activeTabId: tabId } : p,
      )
    })
    if (!desktop) setDrawerOpen(false)
  }

  const closeTab = (paneId: string, tabId: string) => {
    setPanes((prev) => {
      const next = prev
        .map((p) => {
          if (p.id !== paneId) return p
          const tabs = p.tabs.filter((t) => t.id !== tabId)
          const activeTabId = p.activeTabId === tabId ? tabs[tabs.length - 1]?.id ?? "" : p.activeTabId
          return { ...p, tabs, activeTabId }
        })
        .filter((p, idx) => idx === 0 || p.tabs.length > 0)
      return next.length ? next : prev
    })
  }

  const pinTab = (paneId: string, tabId: string) => {
    setPanes((prev) =>
      prev.map((p) =>
        p.id !== paneId
          ? p
          : {
              ...p,
              tabs: p.tabs.map((t) => (t.id === tabId && t.kind === "file" ? { ...t, preview: false } : t)),
            },
      ),
    )
  }

  const handleQuoteToSession = (sessionId: string, label: string) => {
    setRefsBySession((prev) => {
      const cur = prev[sessionId] ?? []
      if (cur.some((x) => x.label === label)) return prev
      return { ...prev, [sessionId]: [...cur, { id: `${Date.now()}-${cur.length}`, label }] }
    })
    setPanes((prev) => {
      const tabId = `sess:${sessionId}`
      const idx = prev.findIndex((p) => p.tabs.some((t) => t.id === tabId))
      if (idx >= 0) {
        setFocusedPaneId(prev[idx].id)
        return prev.map((p, pi) => (pi === idx ? { ...p, activeTabId: tabId } : p))
      }
      setFocusedPaneId(prev[0].id)
      return prev.map((p, pi) =>
        pi === 0 ? { ...p, tabs: [{ id: tabId, kind: "session", sessionId }, ...p.tabs], activeTabId: tabId } : p,
      )
    })
    setFocusTickBySession((prev) => ({ ...prev, [sessionId]: (prev[sessionId] ?? 0) + 1 }))
    toast(`已引用到 #${scenario.sessions.find((s) => s.id === sessionId)?.no ?? 2} 输入框`)
  }

  const liveBanner = (() => {
    const runningSession = scenario.sessions.find((s) => s.status === "running") ?? primarySess
    const openDec = work.decisions[0]
    if (openDec) {
      return {
        tone: "wait" as const,
        stateLabel: "等你处理",
        stepText: openDec.question.kind === "raw" ? openDec.question.text : scenario.liveStepNormal,
        sessionId: openDec.session_id ?? runningSession.id,
        sessionNo: scenario.sessions.find((s) => s.id === (openDec.session_id ?? runningSession.id))?.no ?? 2,
      }
    }
    return {
      tone: "run" as const,
      stateLabel: "正在执行",
      stepText: editingActive ? scenario.liveStepActive : scenario.liveStepNormal,
      sessionId: runningSession.id,
      sessionNo: runningSession.no,
    }
  })()

  const itemStateVal = item ? itemState(item, work.running) : null
  const stageBotId = primarySess.bot_id ?? item?.b ?? "dev"
  const activeStepFileCount = editingActive ? scenario.files.filter((f) => !!f.updatedByAgent && !refreshedFiles.has(f.path)).length : 0

  const renderTreeNodes = (nodes: TreeNode[], depth = 0): ReactNode => {
    return nodes.map((node) => {
      if (node.kind === "dir") {
        const open = !collapsedDirs[node.path]
        const liveDot = !open && hasLiveDotInNode(node, editingActive, refreshedFiles)
        return (
          <div key={node.path}>
            <button
              type="button"
              onClick={() => setCollapsedDirs((prev) => ({ ...prev, [node.path]: open }))}
              style={{ paddingLeft: 8 + depth * 12 }}
              className="flex w-full cursor-pointer items-center gap-1.5 rounded-md py-1 pr-2 text-left type-footnote text-muted-foreground hover:bg-accent/60 hover:text-foreground"
            >
              {open ? <ChevronDownIcon className="size-3 shrink-0 text-tertiary" /> : <ChevronRightIcon className="size-3 shrink-0 text-tertiary" />}
              {open ? <FolderOpenIcon className="size-3.5 shrink-0 text-tertiary" /> : <FolderIcon className="size-3.5 shrink-0 text-tertiary" />}
              <span className="min-w-0 flex-1 truncate">{node.name}</span>
              {liveDot && <span className="size-2 shrink-0 rounded-full bg-blue dot-running" title="Agent 正在改" />}
            </button>
            {open && <div>{renderTreeNodes(node.children, depth + 1)}</div>}
          </div>
        )
      }

      const f = node.file
      const isEditingNow = editingActive && !!f.updatedByAgent && !refreshedFiles.has(f.path)
      const isOpen = panes.some((p) => p.activeTabId === `file:${f.path}`)
      return (
        <button
          key={f.path}
          type="button"
          onClick={() => openFileTab(f.path, false)}
          onDoubleClick={() => openFileTab(f.path, true)}
          style={{ paddingLeft: 20 + depth * 12 }}
          data-tree-file={f.path}
          className={cn(
            "flex w-full cursor-pointer items-center gap-1.5 rounded-md py-1 pr-2 text-left type-footnote transition-colors",
            isOpen ? "bg-accent font-medium text-foreground" : "text-foreground/85 hover:bg-accent/60",
          )}
        >
          {isEditingNow ? (
            <span className="flex size-3.5 shrink-0 items-center justify-center" title="Agent 正在修改">
              <span className="size-2 rounded-full bg-blue dot-running" data-tree-breathing-dot={f.path} />
            </span>
          ) : (
            fileIcon(f.kind)
          )}
          <span className="min-w-0 flex-1 truncate font-mono text-[12px]">{node.name}</span>
          {f.added != null && f.added > 0 && (
            <span className="shrink-0 font-mono text-[10.5px] tabular-nums text-success">+{f.added}</span>
          )}
          {f.changeLabel && (
            <span className={cn("shrink-0 font-mono text-[10.5px] font-medium", fileBadgeTone(f.changeLabel))}>
              {f.changeLabel}
            </span>
          )}
        </button>
      )
    })
  }

  const railContent = (
    <div className="flex h-full min-h-0 flex-col bg-sidebar" data-files-rail>
      {/* Scope selector */}
      <div className="flex shrink-0 items-center justify-between gap-2 border-b border-sidebar-border px-3 py-2">
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <button
                type="button"
                className="flex min-w-0 flex-1 cursor-pointer items-center justify-between gap-1 rounded-lg px-2 py-1 type-footnote font-medium text-foreground hover:bg-sidebar-accent"
              />
            }
          >
            <span className="truncate">{scenario.scopeOptions.find((o) => o.id === scopeId)?.label}</span>
            <ChevronDownIcon className="size-3.5 shrink-0 text-tertiary" />
          </DropdownMenuTrigger>
          <DropdownMenuContent align="start" className="min-w-44">
            {scenario.scopeOptions.map((opt) => (
              <DropdownMenuItem key={opt.id} onClick={() => setScopeId(opt.id)}>
                {opt.label}
              </DropdownMenuItem>
            ))}
          </DropdownMenuContent>
        </DropdownMenu>
      </div>

      {/* Sessions list (matching ItemView / workbench style with real Robot + Status) */}
      <div className="shrink-0 border-b border-sidebar-border px-2.5 py-2.5" data-files-sessions>
        <div className="mb-1.5 flex items-center justify-between px-1">
          <span className="type-label text-tertiary">会话 ({scenario.sessions.length})</span>
        </div>
        <div className="flex flex-col gap-1">
          {scenario.sessions.map((s) => (
            <SessionRailRow
              key={s.id}
              sid={s.id}
              filtered={sessionFilter === s.id}
              onToggleFilter={() => setSessionFilter((cur) => (cur === s.id ? null : s.id))}
              onOpenSplit={() => openSessionSplit(s.id)}
            />
          ))}
        </div>
      </div>

      {/* File tree filter + branch summary + tree */}
      <div className="flex min-h-0 flex-1 flex-col px-2.5 py-2.5" data-files-tree-panel>
        <Segmented
          size="sm"
          full
          pressed
          value={treeFilter}
          onChange={(v) => setTreeFilter(v as "changed" | "all")}
          options={[
            ["changed", `仅改动 (${changedCount})`],
            ["all", `全部 (${scenario.files.length})`],
          ]}
          label="文件筛选"
        />

        {activeSessionFilterObj && (
          <div className="mt-2 flex items-center justify-between gap-2 rounded-lg bg-blue/[0.08] px-2.5 py-1 type-footnote text-blue" data-session-filter-pill>
            <span className="truncate">仅看 #{activeSessionFilterObj.no} 改动</span>
            <button
              type="button"
              aria-label="清除会话筛选"
              onClick={() => setSessionFilter(null)}
              className="cursor-pointer rounded hover:bg-blue/15"
            >
              <XIcon className="size-3" />
            </button>
          </div>
        )}

        <div className="mt-2 flex items-center justify-between gap-2 px-1 py-1 type-footnote text-muted-foreground">
          <span className="inline-flex min-w-0 items-center gap-1 truncate font-mono text-[11.5px]">
            {scenario.branch ? <GitBranchIcon className="size-3 shrink-0 text-tertiary" /> : null}
            <span className="truncate">{scenario.branch ?? "事项产出与文件"}</span>
          </span>
          <span className="shrink-0 font-mono text-[11px] tabular-nums text-foreground/80">{scenario.summaryStats}</span>
        </div>

        <div className="mt-1 min-h-0 flex-1 overflow-y-auto overscroll-contain pr-0.5" data-file-tree>
          {renderTreeNodes(treeNodes)}
        </div>
      </div>
    </div>
  )

  const renderPane = (pane: PaneState, paneIndex: number) => {
    const activeTab = pane.tabs.find((t) => t.id === pane.activeTabId) ?? pane.tabs[0]
    const activeFile = activeTab?.kind === "file" ? scenario.files.find((f) => f.path === activeTab.path) : undefined

    return (
      <div
        className="flex h-full min-h-0 flex-col bg-background"
        data-editor-pane={pane.id}
        onMouseDown={() => setFocusedPaneId(pane.id)}
      >
        {/* Tab strip */}
        <div className="flex h-9 shrink-0 items-center gap-1 border-b border-border bg-sidebar/55 px-2">
          <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto [scrollbar-width:none]" role="tablist">
            {pane.tabs.map((tab) => {
              const on = tab.id === activeTab?.id
              const isPreview = tab.kind === "file" && tab.preview
              return (
                <div
                  key={tab.id}
                  className={cn(
                    "inline-flex h-7 max-w-[200px] shrink-0 items-center gap-1 rounded-md pl-2 pr-1 type-footnote transition-colors",
                    on
                      ? "bg-card font-medium text-foreground shadow-xs ring-1 ring-border/75"
                      : "text-muted-foreground hover:bg-accent/70 hover:text-foreground",
                  )}
                  data-editor-tab={tab.id}
                  data-preview-tab={tab.kind === "file" ? String(isPreview) : undefined}
                >
                  <button
                    type="button"
                    role="tab"
                    aria-selected={on}
                    onClick={() =>
                      setPanes((prev) => prev.map((p) => (p.id === pane.id ? { ...p, activeTabId: tab.id } : p)))
                    }
                    onDoubleClick={() => {
                      if (tab.kind === "file" && tab.preview) pinTab(pane.id, tab.id)
                    }}
                    className={cn("inline-flex min-w-0 cursor-pointer items-center gap-1.5 truncate", isPreview && "italic")}
                  >
                    {tab.kind === "session" ? (
                      <SessionTabChip sid={tab.sessionId} />
                    ) : (
                      <>
                        {fileIcon(scenario.files.find((f) => f.path === tab.path)?.kind ?? "code", "size-3 shrink-0")}
                        <span className="truncate font-mono text-[12px]">{tab.path.split("/").pop()}</span>
                      </>
                    )}
                  </button>
                  {(pane.tabs.length > 1 || paneIndex > 0) && (
                    <button
                      type="button"
                      aria-label="关闭标签"
                      onClick={() => closeTab(pane.id, tab.id)}
                      className="flex size-4 shrink-0 cursor-pointer items-center justify-center rounded text-tertiary hover:bg-foreground/10 hover:text-foreground"
                    >
                      <XIcon className="size-3" />
                    </button>
                  )}
                </div>
              )
            })}
          </div>

          {desktop && panes.length === 1 && secondarySess && (
            <Button
              size="icon-xs"
              variant="ghost"
              className="text-muted-foreground"
              aria-label="分屏并排"
              title="分屏并排"
              onClick={() => openSessionSplit(secondarySess.id)}
            >
              <Columns2Icon className="size-3.5" />
            </Button>
          )}
        </div>

        {/* Pane content */}
        <div className="min-h-0 flex-1 overflow-hidden">
          {activeTab?.kind === "session" && (
            <EmbeddedSessionPane
              sid={activeTab.sessionId}
              refs={refsBySession[activeTab.sessionId] ?? []}
              onRemoveRef={(refId) =>
                setRefsBySession((prev) => ({
                  ...prev,
                  [activeTab.sessionId]: (prev[activeTab.sessionId] ?? []).filter((r) => r.id !== refId),
                }))
              }
              onClearRefs={() => setRefsBySession((prev) => ({ ...prev, [activeTab.sessionId]: [] }))}
              focusTick={focusTickBySession[activeTab.sessionId] ?? 0}
            />
          )}
          {activeTab?.kind === "file" && activeFile && (
            <FilePreviewPane
              file={activeFile}
              isDark={isDark}
              targetSessionId={primarySess.id}
              targetSessionNo={primarySess.no}
              editingActive={editingActive}
              refreshed={refreshedFiles.has(activeFile.path)}
              onRefreshUpdated={(path) => setRefreshedFiles((prev) => new Set([...prev, path]))}
              onQuoteToSession={handleQuoteToSession}
            />
          )}
        </div>
      </div>
    )
  }

  const mobileActivePane = panes.find((p) => p.id === focusedPaneId) ?? panes[0]

  return (
    <div className="flex h-full min-h-0 flex-col bg-background" data-files-workspace={scenario.id}>
      {/* 1. Real ItemView-aligned top bar */}
      <header
        className="relative z-10 flex h-12 shrink-0 items-center gap-2 border-b border-border bg-background/85 px-3 backdrop-blur-xl sm:px-5"
        data-page-bar
      >
        <Breadcrumb
          aria-label={t("core:sidebar.breadcrumb")}
          separator="chevron"
          currentLast={false}
          className="steve-crumbs shrink-0 type-callout"
          items={[
            {
              label: t("views:items.title"),
              href: "#/items",
              icon: <ChevronLeftIcon className="size-4" />,
              onClick: (e) => {
                e.preventDefault()
                onSwitchToOverview()
              },
              data: { "data-back": "" },
            },
          ]}
        />
        <span className="min-w-0 truncate type-headline text-foreground" data-title>
          {item?.t ?? scenario.itemId}
        </span>
        {item && (
          <Meta one className="hidden shrink-0 xl:flex">
            <span className="font-mono tabular-nums">{item.id}</span>
            <ProjectChip id={item.project} />
            <span>{t("views:item.updated", { time: item.up })}</span>
          </Meta>
        )}

        <span className="flex-1" />

        <div className="flex shrink-0 items-center gap-1.5">
          {desktop && item && !closedSt(item.st) && (
            <div className="hidden items-center gap-1 md:flex" data-quick-actions>
              <Button
                variant="ghost"
                size="sm"
                className="text-muted-foreground"
                onClick={() => toast(`已暂停 ${item.id}`)}
              >
                {item.st === "pause" ? <PlayIcon /> : <PauseIcon />}
                <span>{item.st === "pause" ? t("views:item.resume") : t("views:item.pause")}</span>
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => toast(`已请求完成 ${item.id}`)}
              >
                <CircleCheckIcon />
                <span>{t("views:item.markDone")}</span>
              </Button>
            </div>
          )}

          {headerExtra}

          <DropdownMenu>
            <DropdownMenuTrigger
              render={<Button variant="ghost" size="icon-sm" aria-label={t("common:action.more")} className="text-muted-foreground" />}
            >
              <MoreHorizontalIcon />
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-44">
              {item && (
                <DropdownMenuItem onClick={() => star(item.id)}>
                  <StarIcon className={cn(item.star && "fill-current")} />
                  {item.star ? t("views:item.unstar") : t("views:item.star")}
                </DropdownMenuItem>
              )}
              <DropdownMenuSeparator />
              <DropdownMenuItem onClick={onToggleEditing}>
                {editingActive ? "停止模拟 Agent 改文件" : "模拟 Agent 正在改文件"}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </header>

      {/* 2. Real ItemView-aligned status line + persistent live execution strip (NO bottom status bar!) */}
      <section
        className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2 border-b border-border bg-background px-3 py-2 sm:px-5"
        data-now
        data-state={itemStateVal?.kind ?? "working"}
        data-muse-stage="files"
      >
        <div className="flex items-center gap-2.5">
          <Robot k={stageBotId} size={28} live cue={liveBanner.tone === "wait" ? "inspect" : "think"} listenGlobalCue={false} />
          <div className="flex items-center gap-1.5">
            <StatusDot s={liveBanner.tone} />
            <span className={cn("type-callout font-semibold", liveBanner.tone === "wait" ? "text-attention" : "text-foreground")} data-state-title>
              {liveBanner.tone === "wait" ? "等你处理" : "正在处理"}
            </span>
          </div>
        </div>

        <div
          role="status"
          aria-live="polite"
          data-runbar={liveBanner.tone}
          data-files-live-bar
          className={cn(
            "flex min-h-8 basis-full items-center gap-2 rounded-xl border px-3 py-1 type-footnote sm:basis-auto sm:min-w-[240px] sm:flex-1",
            liveBanner.tone === "wait"
              ? "border-attention/25 bg-attention/[0.08]"
              : "border-blue/20 bg-blue/[0.07] dark:border-blue/25 dark:bg-blue/[0.11]",
          )}
        >
          <span
            className={cn(
              "inline-flex shrink-0 items-center gap-1.5 font-medium",
              liveBanner.tone === "wait" ? "text-attention" : "text-blue",
            )}
            data-runbar-state
          >
            <StatusDot s={liveBanner.tone} />
            <span>{liveBanner.stateLabel}</span>
          </span>
          <span
            className={cn("h-3.5 w-px shrink-0", liveBanner.tone === "wait" ? "bg-attention/30" : "bg-blue/25")}
            aria-hidden
          />
          <span className="min-w-0 flex-1 truncate text-foreground" data-doing title={liveBanner.stepText}>
            {liveBanner.stepText}
          </span>
          <button
            type="button"
            onClick={() => openSessionSplit(liveBanner.sessionId)}
            className="ml-auto shrink-0 cursor-pointer font-mono tabular-nums text-muted-foreground hover:text-foreground"
          >
            #{liveBanner.sessionNo} · 01:24
          </button>
        </div>
      </section>

      {/* 3. Mobile secondary bar for drawer trigger + tab switcher */}
      {!desktop && (
        <div className="flex h-10 shrink-0 items-center gap-2 border-b border-border bg-sidebar/60 px-3" data-mobile-files-bar>
          <Button
            size="xs"
            variant="outline"
            onClick={() => setDrawerOpen(true)}
            data-mobile-drawer-trigger
          >
            <PanelLeftIcon className="size-3.5" />
            <span>文件 ({changedCount})</span>
            {activeStepFileCount > 0 && <span className="size-1.5 rounded-full bg-blue dot-running" />}
          </Button>
          <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto [scrollbar-width:none]">
            {scenario.sessions.map((s) => {
              const on = mobileActivePane.activeTabId === `sess:${s.id}`
              return (
                <button
                  key={s.id}
                  type="button"
                  onClick={() => openSessionSplit(s.id)}
                  className={cn(
                    "inline-flex h-6 shrink-0 cursor-pointer items-center gap-1 rounded-md px-2 type-footnote",
                    on ? "bg-card font-medium text-foreground shadow-xs ring-1 ring-border" : "text-muted-foreground",
                  )}
                >
                  <StatusDot s={s.status === "running" ? "run" : s.status === "waiting" ? "wait" : "idle"} className="size-1.5" />
                  <span>#{s.no}</span>
                </button>
              )
            })}
          </div>
        </div>
      )}

      {/* 4. Main workspace body: desktop rail + 1-2 resizable panes, or mobile single pane + Sheet drawer */}
      <div className="flex min-h-0 flex-1">
        {desktop ? (
          <>
            <aside className="w-[248px] shrink-0 overflow-hidden border-r border-border">{railContent}</aside>
            <div className="min-w-0 flex-1">
              {panes.length === 1 ? (
                renderPane(panes[0], 0)
              ) : (
                <ResizablePanelGroup direction="horizontal" className="h-full min-h-0">
                  <ResizablePanel id={panes[0].id} defaultSize={50} minSize={30} maxSize={70} className="min-h-0 min-w-0">
                    {renderPane(panes[0], 0)}
                  </ResizablePanel>
                  <ResizableHandle withHandle aria-label="调整分栏宽度" />
                  <ResizablePanel id={panes[1].id} defaultSize={50} minSize={30} maxSize={70} className="min-h-0 min-w-0">
                    {renderPane(panes[1], 1)}
                  </ResizablePanel>
                </ResizablePanelGroup>
              )}
            </div>
          </>
        ) : (
          <>
            <div className="min-h-0 min-w-0 flex-1 pb-15">{renderPane(mobileActivePane, 0)}</div>
            <Sheet open={drawerOpen} onOpenChange={setDrawerOpen}>
              <SheetContent side="left" showCloseButton={false} initialFocus={drawerBodyRef} className="w-[82vw] max-w-[320px] gap-0 bg-sidebar p-0 outline-none" data-mobile-files-drawer>
                <div className="flex h-11 shrink-0 items-center justify-between border-b border-sidebar-border px-3">
                  <SheetTitle className="type-headline">事项文件空间</SheetTitle>
                  <Button size="icon-xs" variant="ghost" aria-label="关闭文件树" onClick={() => setDrawerOpen(false)}>
                    <XIcon className="size-4" />
                  </Button>
                </div>
                <div ref={drawerBodyRef} tabIndex={-1} className="min-h-0 flex-1 overflow-hidden outline-none">{railContent}</div>
              </SheetContent>
            </Sheet>
          </>
        )}
      </div>
    </div>
  )
}
