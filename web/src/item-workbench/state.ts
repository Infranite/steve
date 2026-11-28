import { useCallback, useEffect, useState } from "react"
import { api } from "@/api"
import { useHubQuery } from "@/data/use-hub-query"
import type { ItemGitResponse, ItemWorkflowResponse } from "@/gen"
import type { Out } from "@/store"
import { DESKTOP_LG_BREAKPOINT_PX, GIT_QUERY_DEBOUNCE_MS, WORKFLOW_QUERY_DEBOUNCE_MS } from "./constants"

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

/** Read `GET /api/items/{id}/workflow` gracefully (returns `null` when unavailable or in minimal fixtures). */
export function useItemWorkflow(itemId: string | null | undefined, revisionKey?: unknown, enabled = true) {
  return useHubQuery<ItemWorkflowResponse | null>(
    ["item-workflow", itemId ?? null, revisionKey ?? 0],
    async () => {
      if (!itemId) return null
      try {
        return await api.itemWorkflow(itemId)
      } catch {
        return null
      }
    },
    { enabled: enabled && !!itemId, events: ["item", "work"], debounceMs: WORKFLOW_QUERY_DEBOUNCE_MS },
  )
}

/** Read `GET /api/items/{id}/git` gracefully (returns `null` when unavailable or in minimal fixtures). */
export function useItemGit(itemId: string | null | undefined, revisionKey?: unknown, enabled = true) {
  return useHubQuery<ItemGitResponse | null>(
    ["item-git", itemId ?? null, revisionKey ?? 0],
    async () => {
      if (!itemId) return null
      try {
        return await api.itemGit(itemId)
      } catch {
        return null
      }
    },
    { enabled: enabled && !!itemId, events: ["item", "work"], debounceMs: GIT_QUERY_DEBOUNCE_MS },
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
