import { useMemo, useRef, useState } from "react"
import { cn } from "cn"
import { ArrowUpRightIcon, Link2Icon, NetworkIcon, XIcon } from "lucide-react"
import { AgentMetroMap, type MetroLine, type MetroStation } from "@/components/affect/agent-metro-map-clean"
import { HandoffSwimlanes, type SwimLane, type SwimTask } from "@/components/affect/handoff-swimlanes-clean"
import { Select, type SelectOption } from "@/components/affect/select-clean"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { useT } from "@/i18n"
import {
  addItemRelation,
  depsOpen,
  getItem,
  getItems,
  itemDisplayStatus,
  removeItemRelation,
  retypeItemRelation,
  type Item,
} from "@/store"
import type { ItemRelation, ItemRelationDirection, ItemRelationKind } from "@/gen"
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

const isCancelledItem = (x?: Item) => x?.st === "drop" || x?.closingKind === "cancel"

type LinkedRow = {
  id: string
  item?: Item
  reason?: string
  source?: string
  fromKind: ItemRelationKind
  direction: ItemRelationDirection
  section: "blocks" | "dependents" | "relates" | "from"
  selfReopen?: { prev: number; next: number }
}

function RelationAddMenu({
  kind,
  hasRows,
  excludedIds,
  disabled,
  dataAttr,
  optAttr,
  addLabel,
  emptyLabel,
  noCandidatesLabel,
  onPick,
}: {
  kind: ItemRelationKind
  hasRows: boolean
  excludedIds: Set<string>
  disabled: boolean
  dataAttr: Record<string, string>
  optAttr: "data-dep-opt" | "data-relates-opt" | "data-from-opt"
  addLabel: string
  emptyLabel: string
  noCandidatesLabel: string
  onPick: (target: string, kind: ItemRelationKind) => void
}) {
  // Cancelled or cancelling items cannot block active work, but remain valid targets for `relates` and `from` links.
  const candidates = getItems().filter((x) => !excludedIds.has(x.id) && (kind !== "blocks" || !isCancelledItem(x)))
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        disabled={disabled}
        render={
          <button
            type="button"
            className="cursor-pointer type-footnote text-muted-foreground hover:text-foreground disabled:opacity-50"
            {...dataAttr}
          />
        }
      >
        {hasRows ? addLabel : emptyLabel}
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="max-h-72 min-w-64">
        {candidates.length === 0 ? (
          <DropdownMenuItem disabled>{noCandidatesLabel}</DropdownMenuItem>
        ) : (
          candidates.map((x) => (
            <DropdownMenuItem key={x.id} onClick={() => onPick(x.id, kind)} {...{ [optAttr]: x.id }}>
              <ItemNo id={x.id} />
              <span className="truncate">{x.t}</span>
            </DropdownMenuItem>
          ))
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

export function DepsWorkbenchPane({
  item,
  dependents,
}: {
  item: Item
  dependents: Item[]
}) {
  const t = useT()
  const [mode, setMode] = useState<"route" | "lanes">("route")
  const [busyKey, setBusyKey] = useState<string | null>(null)
  const busyRef = useRef(false)

  const mutate = async (key: string, fn: () => Promise<unknown>) => {
    if (busyRef.current || busyKey) return
    busyRef.current = true
    setBusyKey(key)
    try {
      await fn()
    } finally {
      busyRef.current = false
      setBusyKey(null)
    }
  }

  const relations = item.relations ?? []

  const upstream = useMemo(() => {
    const ids = new Set(item.deps ?? [])
    for (const r of relations) {
      if (r.kind === "blocks") ids.add(r.item_id)
    }
    return [...ids].flatMap((id) => {
      const x = getItem(id)
      return x ? [x] : []
    })
  }, [item.deps, relations])

  const upstreamRows: LinkedRow[] = useMemo(() => {
    const ids = new Set(item.deps ?? [])
    for (const r of relations) {
      if (r.kind === "blocks") ids.add(r.item_id)
    }
    return [...ids].map((id) => {
      const meta = relations.find((r) => r.kind === "blocks" && r.item_id === id)
      return {
        id,
        item: getItem(id),
        reason: meta?.reason,
        source: meta?.source,
        fromKind: "blocks" as const,
        direction: "outgoing" as const,
        section: "blocks" as const,
      }
    })
  }, [item.deps, relations])

  const dependentRows: LinkedRow[] = useMemo(
    () =>
      dependents.map((d) => ({
        id: d.id,
        item: d,
        fromKind: "blocks" as const,
        direction: "incoming" as const,
        section: "dependents" as const,
      })),
    [dependents],
  )

  const relatesRows: LinkedRow[] = useMemo(
    () =>
      relations
        .filter((r: ItemRelation) => r.kind === "relates")
        .map((r) => ({
          id: r.item_id,
          item: getItem(r.item_id),
          reason: r.reason,
          source: r.source,
          fromKind: "relates" as const,
          direction: "outgoing" as const,
          section: "relates" as const,
        })),
    [relations],
  )

  const fromRows: LinkedRow[] = useMemo(
    () =>
      relations
        .filter((r: ItemRelation) => r.kind === "from")
        .map((r) => ({
          id: r.item_id,
          item: r.item_id === item.id ? item : getItem(r.item_id),
          reason: r.reason,
          source: r.source,
          fromKind: "from" as const,
          direction: "outgoing" as const,
          section: "from" as const,
          selfReopen:
            r.item_id === item.id
              ? {
                  prev: r.prev_cycle ?? Math.max(1, (item.cycle ?? 2) - 1),
                  next: r.new_cycle ?? (item.cycle ?? 2),
                }
              : undefined,
        })),
    [item, relations],
  )

  const blocked = item.st === "block"
  const hasFlow = upstream.length > 0 || dependents.length > 0
  const hasAny = upstreamRows.length > 0 || dependentRows.length > 0 || relatesRows.length > 0 || fromRows.length > 0

  const outgoingTypeOptions: SelectOption[] = useMemo(
    () => [
      { value: "blocks", label: t("views:item.workbench.deps.typeBlocks") },
      { value: "relates", label: t("views:item.workbench.deps.typeRelates") },
      { value: "from", label: t("views:item.workbench.deps.typeFrom") },
    ],
    [t],
  )

  const incomingTypeOptions: SelectOption[] = useMemo(
    () => [
      { value: "blocks", label: t("views:item.workbench.deps.typeDependent") },
      { value: "flip_blocks", label: t("views:item.workbench.deps.typeFlipBlocks") },
      { value: "relates", label: t("views:item.workbench.deps.typeRelates") },
      { value: "from", label: t("views:item.workbench.deps.typeIncomingFrom") },
    ],
    [t],
  )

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

  const renderRow = (row: LinkedRow) => {
    const key = `${row.section}:${row.direction}:${row.id}:${row.selfReopen?.next ?? ""}`
    const isBusy = busyKey !== null
    const linked = row.item
    const isSelfReopen = Boolean(row.selfReopen)
    return (
      <div key={key} className="group/dep flex items-center gap-2 py-2" data-relation-row={`${row.section}:${row.id}`}>
        {row.section === "dependents" ? (
          <Link2Icon className="size-3.5 shrink-0 text-tertiary" />
        ) : linked ? (
          <StatusDot s={itemDisplayStatus(linked)} />
        ) : (
          <Link2Icon className="size-3.5 shrink-0 text-tertiary" />
        )}
        <div className="flex min-w-0 flex-1 flex-col">
          {isSelfReopen ? (
            <span className="flex min-w-0 items-baseline gap-1.5" data-cycle-reopen-link>
              <ItemNo id={row.id} />
              <span className="truncate type-callout text-foreground">
                {t("views:item.workbench.deps.reopenCycle", {
                  prev: row.selfReopen!.prev,
                  next: row.selfReopen!.next,
                })}
              </span>
            </span>
          ) : (
            <a href={`#/items/${row.id}`} className="flex min-w-0 items-baseline gap-1.5 hover:underline">
              <ItemNo id={row.id} />
              <span className="truncate type-callout text-foreground">{linked?.t ?? row.id}</span>
              {row.section === "dependents" && <ArrowUpRightIcon className="size-3 shrink-0 text-tertiary" />}
            </a>
          )}
          {row.reason && <span className="truncate type-footnote text-muted-foreground">{row.reason}</span>}
        </div>
        {!isSelfReopen && (
          <div className="flex shrink-0 items-center gap-1.5">
            <Select
              size="sm"
              align="end"
              value={row.fromKind}
              options={
                row.direction === "incoming"
                  ? isCancelledItem(linked)
                    ? incomingTypeOptions.filter((o) => o.value !== "flip_blocks")
                    : incomingTypeOptions
                  : isCancelledItem(linked) && row.fromKind !== "blocks"
                    ? outgoingTypeOptions.filter((o) => o.value !== "blocks")
                    : outgoingTypeOptions
              }
              disabled={isBusy}
              aria-label={t("views:item.workbench.deps.changeType")}
              data-relation-retype={`${row.section}:${row.id}`}
              onChange={(next) => {
                if (next === row.fromKind) return
                const toKind: ItemRelationKind = next === "flip_blocks" ? "blocks" : (next as ItemRelationKind)
                void mutate(`retype:${key}`, () =>
                  retypeItemRelation(item.id, row.id, row.fromKind, toKind, row.direction),
                )
              }}
            />
            <button
              type="button"
              disabled={isBusy}
              aria-label={t("views:item.workbench.deps.removeRelation")}
              data-relation-remove={`${row.section}:${row.id}`}
              onClick={() =>
                void mutate(`rm:${key}`, () => removeItemRelation(item.id, row.id, row.fromKind, row.direction))
              }
              className="cursor-pointer rounded p-1 text-tertiary opacity-0 transition-opacity hover:bg-muted hover:text-foreground focus-visible:opacity-100 group-hover/dep:opacity-100 [@media(hover:none)]:opacity-100 disabled:opacity-40"
            >
              <XIcon className="size-3.5" />
            </button>
          </div>
        )}
      </div>
    )
  }

  const blocksExcluded = new Set([item.id, ...upstreamRows.map((r) => r.id)])
  const relatesExcluded = new Set([item.id, ...relatesRows.map((r) => r.id)])
  const fromExcluded = new Set([item.id, ...fromRows.map((r) => r.id)])
  const addFor = (target: string, kind: ItemRelationKind) => {
    void mutate(`add:${kind}:${target}`, () => addItemRelation(item.id, { target, kind }))
  }

  return (
    <div className="flex flex-col gap-4" data-workbench-deps>
      <div className="flex flex-col gap-3">
        <div data-deps-section="blocks">
          <div className="mb-1.5 flex items-center justify-between gap-2">
            <span className="type-label text-tertiary">
              {t("views:item.workbench.deps.blockedBy")} · {upstreamRows.length}
            </span>
            <RelationAddMenu
              kind="blocks"
              hasRows={upstreamRows.length > 0}
              excludedIds={blocksExcluded}
              disabled={busyKey !== null}
              dataAttr={{ "data-add-dep": "" }}
              optAttr="data-dep-opt"
              addLabel={t("views:item.addMore")}
              emptyLabel={t("views:item.addNone")}
              noCandidatesLabel={t("views:item.workbench.deps.noCandidates")}
              onPick={addFor}
            />
          </div>
          {upstreamRows.length > 0 && (
            <div className="flex flex-col divide-y divide-border/50" data-deps>
              {upstreamRows.map(renderRow)}
            </div>
          )}
          {blocked && (
            <p className="mt-1 type-footnote text-attention">{t("views:item.depsLeft", { count: depsOpen(item).length })}</p>
          )}
        </div>

        <div className="border-t border-border/50 pt-3" data-deps-section="dependents">
          <div className="mb-1.5 type-label text-tertiary">
            {t("views:item.workbench.deps.blocks")} · {dependentRows.length}
          </div>
          {dependentRows.length > 0 && (
            <div className="flex flex-col divide-y divide-border/50">
              {dependentRows.map(renderRow)}
            </div>
          )}
        </div>

        <div className="border-t border-border/50 pt-3" data-deps-section="relates">
          <div className="mb-1.5 flex items-center justify-between gap-2">
            <span className="type-label text-tertiary">
              {t("views:item.workbench.deps.relates")} · {relatesRows.length}
            </span>
            <RelationAddMenu
              kind="relates"
              hasRows={relatesRows.length > 0}
              excludedIds={relatesExcluded}
              disabled={busyKey !== null}
              dataAttr={{ "data-add-relates": "" }}
              optAttr="data-relates-opt"
              addLabel={t("views:item.addMore")}
              emptyLabel={t("views:item.workbench.deps.addRelates")}
              noCandidatesLabel={t("views:item.workbench.deps.noCandidates")}
              onPick={addFor}
            />
          </div>
          {relatesRows.length > 0 && (
            <div className="flex flex-col divide-y divide-border/50">
              {relatesRows.map(renderRow)}
            </div>
          )}
        </div>

        <div className="border-t border-border/50 pt-3" data-deps-section="from">
          <div className="mb-1.5 flex items-center justify-between gap-2">
            <span className="type-label text-tertiary">
              {t("views:item.workbench.deps.from")} · {fromRows.length}
            </span>
            <RelationAddMenu
              kind="from"
              hasRows={fromRows.length > 0}
              excludedIds={fromExcluded}
              disabled={busyKey !== null}
              dataAttr={{ "data-add-from": "" }}
              optAttr="data-from-opt"
              addLabel={t("views:item.addMore")}
              emptyLabel={t("views:item.workbench.deps.addFrom")}
              noCandidatesLabel={t("views:item.workbench.deps.noCandidates")}
              onPick={addFor}
            />
          </div>
          {fromRows.length > 0 && (
            <div className="flex flex-col divide-y divide-border/50">
              {fromRows.map(renderRow)}
            </div>
          )}
        </div>
      </div>

      {hasFlow && (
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
      )}

      {!hasAny && (
        <Empty compact icon={<NetworkIcon className="size-4" />} title={t("views:item.workbench.deps.empty")} />
      )}
    </div>
  )
}
