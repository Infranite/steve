import { useCallback, useEffect, useRef, useState } from "react"
import { api, type HubEvent } from "@/api"
import { useHubQuery } from "@/data/use-hub-query"
import type { ItemGitFileDiffResponse, ItemGitResponse, ItemWorkflowResponse } from "@/gen"
import type { ModuleEvent, Out } from "@/store"
import {
  DESKTOP_LG_BREAKPOINT_PX,
  GIT_QUERY_DEBOUNCE_MS,
  ITEM_GIT_DIFF_STALE_TIME_MS,
  WORKFLOW_QUERY_DEBOUNCE_MS,
} from "./constants"

export type WorkbenchPinnedTab = "plan" | "workflow" | "git" | "outputs" | "deps" | "session"

export interface OpenWorkbenchTab {
  id: string
  kind: "output" | "diff"
  title: string
  out?: Out
  focus?: string
  diffPath?: string
}

export interface ComposerRefAttachment {
  label: string
  hint?: string
}

/** Track browser tab visibility so background tabs do not refetch `/workflow` or `/git`. */
export function usePageVisible(): boolean {
  const [visible, setVisible] = useState<boolean>(() =>
    typeof document === "undefined" ? true : document.visibilityState !== "hidden",
  )
  useEffect(() => {
    const onChange = () => setVisible(document.visibilityState !== "hidden")
    document.addEventListener("visibilitychange", onChange)
    return () => document.removeEventListener("visibilitychange", onChange)
  }, [])
  return visible
}

/** Match only Hub SSE events that belong to `itemId` so unrelated workspace activity never triggers refetches. */
function eventMatchesItem(e: HubEvent | ModuleEvent, itemId: string): boolean {
  if (e.type === "workflow.run") return e.item_id === itemId
  if (e.type === "item") return e.id === itemId
  if (e.type === "session") return e.item_id === itemId
  if (e.type === "patch") {
    return e.ops.some(
      (op) =>
        (op.type === "item" && op.id === itemId) ||
        (op.type === "session" && op.view != null && "item_id" in op.view && op.view.item_id === itemId),
    )
  }
  return false
}

function eventMatchesChildIds(e: HubEvent | ModuleEvent, childIds: Set<string>): boolean {
  if (childIds.size === 0) return false
  if (e.type === "item") return childIds.has(e.id)
  if (e.type === "patch") {
    return e.ops.some((op) => op.type === "item" && childIds.has(op.id))
  }
  return false
}

const WORKFLOW_EVENTS = ["workflow.run", "item", "patch"] as const
const GIT_EVENTS = ["item", "session", "patch"] as const

/** Read `GET /api/items/{id}/workflow` with abort support, parent+child SSE filtering, visibility gating, and explicit errors. */
export function useItemWorkflow(itemId: string | null | undefined, revisionKey?: unknown, enabled = true) {
  const visible = usePageVisible()
  const childIdsRef = useRef<Set<string>>(new Set())
  useEffect(() => {
    childIdsRef.current = new Set()
  }, [itemId])

  const q = useHubQuery<ItemWorkflowResponse | null>(
    ["item-workflow", itemId ?? null, revisionKey ?? 0],
    (signal) => (itemId ? api.itemWorkflow(itemId, signal) : Promise.resolve(null)),
    {
      enabled: enabled && !!itemId && visible,
      events: WORKFLOW_EVENTS,
      filter: (e) =>
        !!itemId && (eventMatchesItem(e, itemId) || eventMatchesChildIds(e, childIdsRef.current)),
      debounceMs: WORKFLOW_QUERY_DEBOUNCE_MS,
    },
  )

  const nextChildIds = new Set<string>()
  for (const att of q.data?.run?.attempts ?? []) {
    if (att.child_item_id) nextChildIds.add(att.child_item_id)
  }
  childIdsRef.current = nextChildIds
  return q
}

/** Read `GET /api/items/{id}/git` only when Git/diff is visible, with stable queryKey so `up` ticks revalidate without clearing loaded data. */
export function useItemGit(itemId: string | null | undefined, revisionKey?: unknown, enabled = true) {
  const visible = usePageVisible()
  const refreshNextRef = useRef(false)
  const q = useHubQuery<ItemGitResponse | null>(
    ["item-git", itemId ?? null],
    (signal) => {
      if (!itemId) return Promise.resolve(null)
      const refresh = refreshNextRef.current
      refreshNextRef.current = false
      return api.itemGit(itemId, signal, refresh ? { refresh: true } : undefined)
    },
    {
      enabled: enabled && !!itemId && visible,
      events: GIT_EVENTS,
      filter: (e) => !!itemId && eventMatchesItem(e, itemId),
      debounceMs: GIT_QUERY_DEBOUNCE_MS,
    },
  )
  const reloadRef = useRef(q.reload)
  reloadRef.current = q.reload

  const prevRevRef = useRef<{ itemId: string | null | undefined; rev: unknown }>({
    itemId,
    rev: revisionKey,
  })
  useEffect(() => {
    const prev = prevRevRef.current
    if (prev.itemId !== itemId) {
      prevRevRef.current = { itemId, rev: revisionKey }
      return
    }
    if (prev.rev !== revisionKey) {
      prevRevRef.current = { itemId, rev: revisionKey }
      if (enabled && !!itemId && visible) {
        void reloadRef.current()
      }
    }
  }, [enabled, itemId, revisionKey, visible])

  const retry = useCallback(async () => {
    refreshNextRef.current = true
    try {
      await reloadRef.current()
    } finally {
      refreshNextRef.current = false
    }
  }, [])

  return { ...q, retry }
}

/** Lazy on-demand single-file diff query (`GET /api/items/{id}/git/diff`), only fired when a row or diff tab is opened. */
export function useItemGitDiff(
  itemId: string | null | undefined,
  path: string | null | undefined,
  opts: { oldPath?: string | null; head?: string | null; enabled: boolean },
) {
  const visible = usePageVisible()
  return useHubQuery<ItemGitFileDiffResponse | null>(
    ["item-git-diff", itemId ?? null, path ?? null, opts.oldPath ?? null, opts.head ?? null],
    (signal) =>
      itemId && path
        ? api.itemGitDiff(itemId, path, { oldPath: opts.oldPath ?? undefined, signal })
        : Promise.resolve(null),
    {
      enabled: opts.enabled && !!itemId && !!path && visible,
      live: false,
      staleTimeMs: ITEM_GIT_DIFF_STALE_TIME_MS,
    },
  )
}

export function useDesktopLayout(minWidth = DESKTOP_LG_BREAKPOINT_PX): boolean {
  const [wide, setWide] = useState<boolean>(() =>
    typeof window !== "undefined" ? window.innerWidth >= minWidth : true,
  )
  useEffect(() => {
    const mql = window.matchMedia(`(min-width: ${minWidth}px)`)
    const update = () => setWide(window.innerWidth >= minWidth)
    mql.addEventListener("change", update)
    update()
    return () => mql.removeEventListener("change", update)
  }, [minWidth])
  return wide
}

export function useWorkbenchState({
  view,
  itemId,
  hasActiveWorkflow,
  isBlocked,
}: {
  view: "item" | "session"
  itemId: string | null | undefined
  hasActiveWorkflow: boolean
  isBlocked: boolean
}) {
  const defaultTab = (): WorkbenchPinnedTab => {
    if (view === "session") return "session"
    if (hasActiveWorkflow) return "workflow"
    if (isBlocked) return "deps"
    return "plan"
  }

  /* Calm First, Power on Demand:
   * - Regular item opens quietly with the borderless 304px summary rail.
   * - Active dynamic workflow or blocked item expands directly to the relevant tab.
   * - Session view opens quietly with the borderless 320px SessionPanel, expanding on demand. */
  const shouldAutoOpen = view === "item" && (hasActiveWorkflow || isBlocked)

  const [workbenchOpen, setWorkbenchOpen] = useState<boolean>(shouldAutoOpen)
  const [userToggled, setUserToggled] = useState(false)
  const [activeTab, setActiveTab] = useState<string>(defaultTab)
  const [openTabs, setOpenTabs] = useState<OpenWorkbenchTab[]>([])

  useEffect(() => {
    setUserToggled(false)
    setOpenTabs([])
    setActiveTab(defaultTab())
    setWorkbenchOpen(view === "item" && (hasActiveWorkflow || isBlocked))
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [itemId, view])

  useEffect(() => {
    if (userToggled || view !== "item") return
    if (hasActiveWorkflow) {
      setWorkbenchOpen(true)
      setActiveTab("workflow")
    } else if (isBlocked) {
      setWorkbenchOpen(true)
      setActiveTab("deps")
    }
  }, [hasActiveWorkflow, isBlocked, userToggled, view])

  const toggleWorkbench = useCallback((next?: boolean | ((v: boolean) => boolean)) => {
    setUserToggled(true)
    setWorkbenchOpen((prev) => (typeof next === "function" ? next(prev) : next === undefined ? !prev : next))
  }, [])

  const focusPinnedTab = useCallback((tab: WorkbenchPinnedTab) => {
    setUserToggled(true)
    setWorkbenchOpen(true)
    setActiveTab(tab)
  }, [])

  const openOutputTab = useCallback((out: Out, focus?: string, replaceTabId?: string) => {
    const tabId = `out:${out[3]}`
    setUserToggled(true)
    setWorkbenchOpen(true)
    setOpenTabs((xs) => {
      const next: OpenWorkbenchTab = { id: tabId, kind: "output", title: out[1], out, focus }
      const existing = xs.findIndex((t) => t.id === tabId)
      if (existing >= 0) {
        const copy = [...xs]
        copy[existing] = next
        if (replaceTabId && replaceTabId !== tabId) {
          return copy.filter((t) => t.id !== replaceTabId)
        }
        return copy
      }
      if (replaceTabId) {
        const repl = xs.findIndex((t) => t.id === replaceTabId)
        if (repl >= 0) {
          const copy = [...xs]
          copy[repl] = next
          return copy
        }
      }
      return [...xs, next]
    })
    setActiveTab(tabId)
  }, [])

  const openDiffTab = useCallback((path: string) => {
    const tabId = `diff:${path}`
    const title = path.split("/").pop() || path
    setUserToggled(true)
    setWorkbenchOpen(true)
    setOpenTabs((xs) => (xs.some((t) => t.id === tabId) ? xs : [...xs, { id: tabId, kind: "diff", title, diffPath: path }]))
    setActiveTab(tabId)
  }, [])

  const closeTab = useCallback((tabId: string) => {
    setOpenTabs((xs) => xs.filter((t) => t.id !== tabId))
    setActiveTab((cur) => (cur === tabId ? (tabId.startsWith("diff:") ? "git" : "outputs") : cur))
  }, [])

  return {
    workbenchOpen,
    setWorkbenchOpen: toggleWorkbench,
    activeTab,
    setActiveTab,
    openTabs,
    focusPinnedTab,
    openOutputTab,
    openDiffTab,
    closeTab,
  }
}
