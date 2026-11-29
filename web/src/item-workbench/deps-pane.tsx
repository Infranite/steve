import { useMemo, useState } from "react"
import { cn } from "cn"
import { ArrowUpRightIcon, Link2Icon, NetworkIcon, XIcon } from "lucide-react"
import { AgentMetroMap, type MetroLine, type MetroStation } from "@/components/affect/agent-metro-map-clean"
import { HandoffSwimlanes, type SwimLane, type SwimTask } from "@/components/affect/handoff-swimlanes-clean"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { useT } from "@/i18n"
import { addDep, depsOpen, getItem, getItems, itemDisplayStatus, rmDep, type Item } from "@/store"
import { Empty, go, ItemNo, StatusDot } from "@/ui"
import {
  DEPS_SWIMLANE_HEIGHT_PX,
  METRO_STATION_LABEL_MAX_CHARS,
  SWIMLANE_ROLE_MAX_CHARS,
  SWIMLANE_TASK_TITLE_MAX_CHARS,
} from "./constants"
import { metroLabels, swimlanesLabels } from "./diagram-labels"

const TONE_SUCCESS = "var(--success)"
const TONE_ATTENTION = "var(--attention)"
const TONE_BLUE = "var(--blue)"
const TONE_MUTED = "var(--muted-foreground)"

export function DepsWorkbenchPane({
  item,
  dependents,
}: {
  item: Item
  dependents: Item[]
}) {
  const t = useT()
  const [mode, setMode] = useState<"route" | "lanes">("route")

  const upstream = useMemo(
    () => (item.deps ?? []).flatMap((id) => { const x = getItem(id); return x ? [x] : [] }),
    [item.deps],
  )
  const blocked = item.st === "block"
  const hasAny = upstream.length > 0 || dependents.length > 0

  const { stations, lines } = useMemo(() => {
    const stList: MetroStation[] = []
    upstream.forEach((u, idx) => {
      stList.push({
        id: u.id,
        label: `${u.id} ${u.t.slice(0, METRO_STATION_LABEL_MAX_CHARS)}`,
        col: 0,
        row: idx,
        labelSide: idx === 0 ? "above" : "below",
        status: u.st === "done" ? undefined : blocked ? "waiting" : undefined,
        detail: u.t,
      })
    })
    const curRow = Math.floor(Math.max(upstream.length, dependents.length, 1) / 2)
    stList.push({
      id: item.id,
      label: t("views:item.workbench.deps.currentLabel", { id: item.id }),
      col: upstream.length ? 1 : 0,
      row: curRow,
      labelSide: "above",
      status: blocked ? "waiting" : undefined,
      detail: item.t,
    })
    const downCol = (upstream.length ? 1 : 0) + 1
    dependents.forEach((d, idx) => {
      stList.push({
        id: d.id,
        label: `${d.id} ${d.t.slice(0, METRO_STATION_LABEL_MAX_CHARS)}`,
        col: downCol,
        row: idx,
        labelSide: idx === 0 ? "above" : "below",
        detail: d.t,
      })
    })

    const mLines: MetroLine[] = []
    const doneUp = upstream.filter((u) => u.st === "done")
    const openUp = upstream.filter((u) => u.st !== "done")
    if (doneUp.length || (!openUp.length && dependents.length)) {
      mLines.push({
        id: "ready",
        name: t("views:item.workbench.deps.readyLine"),
        color: TONE_SUCCESS,
        stations: [...doneUp.map((u) => u.id), item.id, ...(dependents[0] ? [dependents[0].id] : [])],
        at: item.id,
        status: blocked ? "idle" : "running",
      })
    }
    if (openUp.length) {
      mLines.push({
        id: "blocked",
        name: t("views:item.workbench.deps.blockedLine"),
        color: blocked ? TONE_ATTENTION : TONE_BLUE,
        stations: [...openUp.map((u) => u.id), item.id, ...(dependents.slice(1).map((d) => d.id))],
        at: openUp[0].id,
        status: "running",
      })
    }
    if (!mLines.length && dependents.length) {
      mLines.push({
        id: "out",
        name: t("views:item.workbench.deps.blocks"),
        color: TONE_BLUE,
        stations: [item.id, ...dependents.map((d) => d.id)],
        at: item.id,
        status: "running",
      })
    }
    return { stations: stList, lines: mLines }
  }, [blocked, dependents, item.id, item.t, t, upstream])

  const { swimLanes, swimTasks } = useMemo(() => {
    const lanes: SwimLane[] = []
    const tasks: SwimTask[] = []
    const upIds: string[] = []
    upstream.forEach((u) => {
      const lid = `up-${u.id}`
      lanes.push({ id: lid, name: u.id, kind: "tool", role: u.t.slice(0, SWIMLANE_ROLE_MAX_CHARS), color: u.st === "done" ? TONE_SUCCESS : TONE_ATTENTION })
      tasks.push({ id: `t-${u.id}`, lane: lid, title: u.t.slice(0, SWIMLANE_TASK_TITLE_MAX_CHARS), status: u.st === "done" ? "done" : blocked ? "waiting" : "active", after: [] })
      upIds.push(`t-${u.id}`)
    })
    lanes.push({ id: "cur", name: item.id, kind: "agent", role: item.t.slice(0, SWIMLANE_ROLE_MAX_CHARS), color: TONE_BLUE })
    if (upIds.length) {
      tasks.push({ id: "t-gate", lane: "cur", title: blocked ? t("views:item.depsLeft", { count: depsOpen(item).length }) : t("views:item.workbench.deps.readyLine"), kind: "gate", status: blocked ? "waiting" : "done", after: upIds })
      tasks.push({ id: "t-cur", lane: "cur", title: item.t.slice(0, SWIMLANE_TASK_TITLE_MAX_CHARS), status: blocked ? "queued" : item.st === "done" ? "done" : "active", after: ["t-gate"] })
    } else {
      tasks.push({ id: "t-cur", lane: "cur", title: item.t.slice(0, SWIMLANE_TASK_TITLE_MAX_CHARS), status: item.st === "done" ? "done" : "active", after: [] })
    }
    dependents.forEach((d) => {
      const lid = `dn-${d.id}`
      lanes.push({ id: lid, name: d.id, kind: "tool", role: t("views:item.workbench.deps.waitingMe"), color: TONE_MUTED })
      tasks.push({ id: `t-${d.id}`, lane: lid, title: d.t.slice(0, SWIMLANE_TASK_TITLE_MAX_CHARS), status: "queued", after: ["t-cur"] })
    })
    return { swimLanes: lanes, swimTasks: tasks }
  }, [blocked, dependents, item, t, upstream])

  return (
    <div className="flex flex-col gap-4" data-workbench-deps>
      {/* Quiet borderless Blocked-by / Blocks matrix (DependencyWaitPanel renders once in MuseItemStage) */}
      <div className="flex flex-col gap-3">
        <div>
          <div className="mb-1.5 flex items-center justify-between gap-2">
            <span className="type-label text-tertiary">
              {t("views:item.workbench.deps.blockedBy")} · {upstream.length}
            </span>
            <DropdownMenu>
              <DropdownMenuTrigger
                render={<button type="button" className="cursor-pointer type-footnote text-muted-foreground hover:text-foreground" data-add-dep />}
              >
                {upstream.length ? t("views:item.addMore") : t("views:item.addNone")}
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="max-h-72 min-w-64">
                {getItems()
                  .filter((x) => x.id !== item.id && !(item.deps ?? []).includes(x.id) && x.st !== "drop")
                  .map((x) => (
                    <DropdownMenuItem key={x.id} onClick={() => addDep(item.id, x.id)} data-dep-opt={x.id}>
                      <ItemNo id={x.id} />
                      <span className="truncate">{x.t}</span>
                    </DropdownMenuItem>
                  ))}
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
          {upstream.length > 0 && (
            <div className="flex flex-col divide-y divide-border/50" data-deps>
              {upstream.map((u) => (
                <div key={u.id} className="group/dep flex items-center gap-2 py-2">
                  <StatusDot s={itemDisplayStatus(u)} />
                  <a href={`#/items/${u.id}`} className="flex min-w-0 flex-1 items-baseline gap-1.5 hover:underline">
                    <ItemNo id={u.id} />
                    <span className="truncate type-callout text-foreground">{u.t}</span>
                  </a>
                  <button
                    type="button"
                    aria-label={t("views:item.removeDep", { id: u.id })}
                    onClick={() => rmDep(item.id, u.id)}
                    className="cursor-pointer text-tertiary opacity-0 transition-opacity hover:text-foreground group-hover/dep:opacity-100 [@media(hover:none)]:opacity-100"
                  >
                    <XIcon className="size-3.5" />
                  </button>
                </div>
              ))}
            </div>
          )}
          {blocked && (
            <p className="mt-1 type-footnote text-attention">{t("views:item.depsLeft", { count: depsOpen(item).length })}</p>
          )}
        </div>

        {dependents.length > 0 && (
          <div className="border-t border-border/50 pt-3">
            <div className="mb-1.5 type-label text-tertiary">
              {t("views:item.workbench.deps.blocks")} · {dependents.length}
            </div>
            <div className="flex flex-col divide-y divide-border/50">
              {dependents.map((d) => (
                <a key={d.id} href={`#/items/${d.id}`} className="flex items-center gap-2 py-2 hover:text-foreground">
                  <Link2Icon className="size-3.5 shrink-0 text-tertiary" />
                  <ItemNo id={d.id} />
                  <span className="min-w-0 flex-1 truncate type-callout text-foreground/90">{d.t}</span>
                  <ArrowUpRightIcon className="size-3.5 shrink-0 text-tertiary" />
                </a>
              ))}
            </div>
          </div>
        )}
      </div>

      {hasAny ? (
        <div className="flex flex-col gap-2.5 border-t border-border/50 pt-3">
          <div className="flex items-center justify-between gap-2">
            <span className="type-label text-tertiary">{t("views:item.workbench.deps.flowTitle")}</span>
            <div className="inline-flex rounded-lg bg-muted p-0.5 type-footnote">
              <button
                type="button"
                onClick={() => setMode("route")}
                className={cn(
                  "cursor-pointer rounded-md px-2 py-0.5 transition-colors",
                  mode === "route" ? "bg-card font-medium text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
                )}
              >
                {t("views:item.workbench.deps.route")}
              </button>
              <button
                type="button"
                onClick={() => setMode("lanes")}
                className={cn(
                  "cursor-pointer rounded-md px-2 py-0.5 transition-colors",
                  mode === "lanes" ? "bg-card font-medium text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
                )}
              >
                {t("views:item.workbench.deps.lanes")}
              </button>
            </div>
          </div>

          {mode === "route" ? (
            <AgentMetroMap
              title={t("views:item.workbench.deps.flowTitle")}
              lines={lines}
              stations={stations}
              labels={metroLabels(t)}
              onSelect={(sel) => {
                if (sel && "station" in sel && sel.station.id !== item.id) go(`#/items/${sel.station.id}`)
              }}
            />
          ) : (
            <HandoffSwimlanes
              title={t("views:item.workbench.deps.flowTitle")}
              lanes={swimLanes}
              tasks={swimTasks}
              laneHeight={DEPS_SWIMLANE_HEIGHT_PX}
              labels={swimlanesLabels(t)}
            />
          )}
        </div>
      ) : (
        <Empty compact icon={<NetworkIcon className="size-4" />} title={t("views:item.workbench.deps.empty")} />
      )}
    </div>
  )
}
