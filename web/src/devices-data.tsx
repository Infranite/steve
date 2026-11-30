/* Shared Devices state provider: nodes registry (with ghost-archive toggle), devices, clients,
 * vitals, per-Node harness probe inventory, maintenance/automation log, and Hub defaults. */
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { useQuery } from "@tanstack/react-query"
import { api, HubError, type RDevice, type RNodeHarnessReport, type RUpgradeDefault, type RVitals } from "@/api"
import { access, type AccessView } from "@/api/access"
import { systemApi } from "@/api/system"
import { qc, scopeKey } from "@/data/sync"
import { nodeViews, type NodeView } from "@/device-model"
import type { NodeMaintenanceLogEntry } from "@/gen"
import type { HubHealth } from "@/health"
import { st, useHubEvents, useStore } from "@/store"

const EVERY = 10_000, VITALS_EVERY = 60_000, LOG_EVERY = 30_000
type Defaults = { upgrade: RUpgradeDefault | null; context: "on" | "off" | null }
let lastDevices: RDevice[] | null = null, lastAccess: AccessView | null = null
let lastVitals: Record<string, RVitals> | null = null, lastDefaults: Defaults | null = null
let lastHarnesses: Record<string, RNodeHarnessReport> | null = null
let lastHealth: HubHealth | null = null
let lastMaintenanceLog: NodeMaintenanceLogEntry[] | null = null

/** Reads `load` now, again on `every` interval while visible, and immediately on return to tab. */
function usePoll<T>(load: () => Promise<T>, initial: T | null, keep: (v: T) => void, deps: unknown[] = [], every = EVERY) {
  const [value, setValue] = useState<T | null>(initial), [error, setError] = useState(""), [rev, setRev] = useState(0)
  useEffect(() => {
    let live = true, busy = false, timer: ReturnType<typeof setTimeout> | undefined
    const read = async () => {
      if (!live || busy) return
      if (document.hidden) { timer = setTimeout(() => void read(), every); return }
      busy = true
      try { const v = await load(); if (live) { keep(v); setValue(v); setError("") } }
      catch (e) { if (live) setError((e as Error).message) }
      finally { if (live) { busy = false; timer = setTimeout(() => void read(), every) } }
    }
    const visible = () => { if (!document.hidden && !busy) { clearTimeout(timer); void read() } }
    void read()
    document.addEventListener("visibilitychange", visible)
    return () => { live = false; clearTimeout(timer); document.removeEventListener("visibilitychange", visible) }
  }, [rev, ...deps])
  const replace = useCallback((v: T) => { keep(v); setValue(v) }, []) // eslint-disable-line react-hooks/exhaustive-deps
  const reload = useCallback(() => setRev((x) => x + 1), [])
  return { value, error, replace, reload }
}

export type DevicesData = {
  /** Every Node (local first); empty until the registry is read once. */
  views: NodeView[]
  archivedCount: number
  includeArchived: boolean
  setIncludeArchived: (next: boolean) => void
  nodesRead: boolean
  nodesError: string
  harnesses: Record<string, RNodeHarnessReport> | null
  harnessesError: string
  refreshHarnesses: (id: string) => Promise<void>
  reloadHarnesses: () => void
  /** The Hub does not listen for remote Nodes. */
  nodesOff: boolean
  devicesError: string
  access: AccessView | null
  accessError: string
  hubVersion: string
  /** Every Node's day of samples, by Node id; null until read once. */
  vitals: Record<string, RVitals> | null
  vitalsError: string
  /** Hub system health (15m summary for owner only); null for non-owners or before first read. */
  health: HubHealth | null
  healthError: string
  /** Unified automation & maintenance timeline (owner only). */
  maintenanceLog: NodeMaintenanceLogEntry[]
  maintenanceLogError: string
  reloadMaintenanceLog: () => void
  /** Hub upgrade policy default for Nodes; null when unread. */
  upgradeDefault: RUpgradeDefault | null
  /** Hub default for personal agent config; null when unread. */
  contextDefault: "on" | "off" | null
  reloadNodes: () => void
  reloadAccess: () => void
  reloadDefaults: () => void
  reloadHealth: () => void
  replaceHealth: (v: HubHealth) => void
}
const Ctx = createContext<DevicesData | null>(null)

export function DevicesProvider({ children }: { children: ReactNode }) {
  useStore()
  const [includeArchived, setIncludeArchived] = useState(false)
  const { data: nodes, error: nodesError, refetch: readNodes } = useQuery({
    queryKey: ["detail", scopeKey(), "nodes", includeArchived ? "all" : "active"],
    queryFn: () => api.nodes(includeArchived),
    staleTime: 0,
    refetchInterval: EVERY,
  }, qc)
  useEffect(() => {
    const visible = () => { if (!document.hidden) void readNodes() }
    document.addEventListener("visibilitychange", visible)
    return () => document.removeEventListener("visibilitychange", visible)
  }, [readNodes])
  const devices = usePoll(async () => (await api.devices()).devices, lastDevices, (v) => { lastDevices = v })
  const harnesses = usePoll(async () => (await api.nodeHarnesses()).nodes, lastHarnesses, (v) => { lastHarnesses = v })
  const acc = usePoll(() => access.get(st.owner), lastAccess, (v) => { lastAccess = v }, [st.owner])
  const vit = usePoll(async () => (await api.vitals()).nodes, lastVitals, (v) => { lastVitals = v }, [], VITALS_EVERY)
  const maintLog = usePoll(
    async () => {
      if (!st.owner) return [] as NodeMaintenanceLogEntry[]
      try {
        return (await api.nodeMaintenanceLog(undefined, 80)).entries
      } catch (e) {
        if (e instanceof HubError && e.status === 403) return []
        throw e
      }
    },
    st.owner ? lastMaintenanceLog : [],
    (v) => { lastMaintenanceLog = v },
    [st.owner],
    LOG_EVERY,
  )

  const [healthState, setHealthState] = useState<{ value: HubHealth | null; error: string }>(() => ({
    value: st.owner ? lastHealth : null,
    error: "",
  }))
  const [healthRev, setHealthRev] = useState(0)
  useEffect(() => {
    if (!st.owner) {
      lastHealth = null
      setHealthState({ value: null, error: "" })
      return
    }
    let live = true, busy = false, timer: ReturnType<typeof setTimeout> | undefined
    const read = async () => {
      if (!live || busy) return
      if (document.hidden) { timer = setTimeout(() => void read(), VITALS_EVERY); return }
      busy = true
      try {
        const v = await systemApi.health("15m")
        if (live) { lastHealth = v; setHealthState({ value: v, error: "" }) }
      } catch (e) {
        if (!live) return
        if (e instanceof HubError && e.status === 403) {
          lastHealth = null
          setHealthState({ value: null, error: "" })
        } else {
          setHealthState((prev) => ({ value: prev.value, error: (e as Error).message }))
        }
      } finally {
        if (live) { busy = false; timer = setTimeout(() => void read(), VITALS_EVERY) }
      }
    }
    const visible = () => { if (!document.hidden && !busy) { clearTimeout(timer); void read() } }
    void read()
    document.addEventListener("visibilitychange", visible)
    return () => { live = false; clearTimeout(timer); document.removeEventListener("visibilitychange", visible) }
  }, [st.owner, healthRev])
  const reloadHealth = useCallback(() => setHealthRev((x) => x + 1), [])
  const replaceHealth = useCallback((v: HubHealth) => {
    lastHealth = v
    setHealthState({ value: v, error: "" })
  }, [])
  const defs = usePoll<Defaults>(async () => {
    const [upgrade, context] = await Promise.all([api.nodeUpgradeDefault().catch(() => null), api.nodeContextDefault().then((r) => r.owner_context, () => null)])
    return { upgrade, context }
  }, lastDefaults, (v) => { lastDefaults = v }, [], 10 * 60_000)
  useHubEvents(["node", "device"], () => { void readNodes(); devices.reload(); harnesses.reload(); maintLog.reload() })
  useHubEvents(["client"], () => acc.reload())
  const hubVersion = nodes?.hub_version || st.version || ""
  const ds = devices.value ?? []
  const views = useMemo(() => nodeViews(ds, nodes?.nodes ?? null, hubVersion), [ds, nodes, hubVersion])
  const harnessesRef = useRef(harnesses.value)
  harnessesRef.current = harnesses.value
  const refreshHarnesses = useCallback(async (id: string) => {
    const r = await api.refreshNodeHarnesses(id)
    harnesses.replace({ ...(harnessesRef.current ?? {}), [id]: r.report })
    harnesses.reload()
  }, [harnesses.replace, harnesses.reload])
  const reloadNodes = useCallback(() => { void readNodes(); devices.reload(); maintLog.reload() }, [readNodes, devices.reload, maintLog.reload])
  const value: DevicesData = {
    views,
    archivedCount: nodes?.archived_count ?? 0,
    includeArchived,
    setIncludeArchived,
    nodesRead: nodes != null,
    nodesError: nodesError?.message ?? "",
    nodesOff: !!nodes?.off,
    devicesError: devices.error,
    harnesses: harnesses.value,
    harnessesError: harnesses.error,
    refreshHarnesses,
    reloadHarnesses: harnesses.reload,
    access: acc.value,
    accessError: acc.error,
    hubVersion,
    vitals: vit.value,
    vitalsError: vit.error,
    health: healthState.value,
    healthError: healthState.error,
    maintenanceLog: maintLog.value ?? [],
    maintenanceLogError: maintLog.error,
    reloadMaintenanceLog: maintLog.reload,
    upgradeDefault: defs.value?.upgrade ?? null,
    contextDefault: defs.value?.context ?? null,
    reloadNodes,
    reloadAccess: acc.reload,
    reloadDefaults: defs.reload,
    reloadHealth,
    replaceHealth,
  }
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>
}

export function useDevices(): DevicesData {
  const v = useContext(Ctx)
  if (!v) throw new Error("useDevices outside DevicesProvider")
  return v
}

/** One Node's samples: undefined while unread, null when the Hub has none for it. */
export function useNodeVitals(id: string) {
  const { vitals, vitalsError } = useDevices()
  const value = vitals ? vitals[id] ?? null : undefined
  const stale = !!value?.sampling && Date.now() - value.latest.at > value.sampling.stale_after_ms
  return { value, stale, error: vitalsError }
}
