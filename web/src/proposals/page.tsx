import { useMemo, useState } from "react"
import { ChevronDownIcon, ChevronRightIcon, MoreHorizontalIcon, PlusIcon } from "lucide-react"
import { proposalsApi, type ProposalListResponse, type ProposalView } from "@/api/proposals"
import { Checkbox } from "@/components/affect/checkbox-clean"
import { Dialog } from "@/components/affect/dialog-clean"
import { DropdownMenu } from "@/components/affect/dropdown-menu-clean"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Select, type SelectOption } from "@/components/affect/select-clean"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Textarea } from "@/components/ui/textarea"
import { useHubQuery } from "@/data/use-hub-query"
import { useT } from "@/i18n"
import {
  DEFAULT_ATTENTION_DISPLAY_CAP,
  MIN_SYNTHESIS_SELECTION,
  UNASSIGNED_PROJECT_KEY,
} from "@/proposals/constants"
import { projectName, st, tagName, toast, useStore } from "@/store"
import { Disclosure, Empty, go, Loading, Page, Panel, SearchField, Section, SectionLabel, Tags } from "@/ui"
import { ProposalAuditViewPage } from "./audit"
import { ProposalCleanupViewPage } from "./cleanup"
import { ProposalDetailDrawer } from "./drawer"
import { attentionReasonLabel, capabilityLabel, formatProposalAge, isOwnerTodoTarget, sourceLabel, statusLabel } from "./shared"

const PROPOSAL_EVENTS = ["proposal", "item", "project"] as const

type RestingGroupMode = "project" | "tag"

interface ProposalGroup {
  key: string
  label: string
  items: ProposalView[]
}

function defaultSynthesisTitle(items: ProposalView[]): string {
  const first = items[0]?.title.trim() ?? ""
  const second = items[1]?.title.trim() ?? ""
  if (!first) return ""
  if (items.length === 1) return first
  if (items.length === 2 && second) return `${first} · ${second}`
  return `${first} (+${items.length - 1})`
}

function ProposalRowItem({
  p,
  showAttentionReason = false,
  selecting = false,
  checked = false,
  onToggleCheck,
  onSuggestAction,
  trailing,
}: {
  p: ProposalView
  showAttentionReason?: boolean
  selecting?: boolean
  checked?: boolean
  onToggleCheck?: (next: boolean) => void
  onSuggestAction?: (id: string, accept: boolean) => void
  trailing?: React.ReactNode
}) {
  const t = useT()
  const parts = [
    p.proposer_name || t("proposals:row.proposerUnknown"),
    sourceLabel(p.source_kind, t),
    t("proposals:row.mentionsCount", { count: p.occurrences }),
    formatProposalAge(p.created_at, t),
    capabilityLabel(p.capability_kind, t),
  ]
  if (showAttentionReason && p.attention_reason) {
    parts.unshift(attentionReasonLabel(p.attention_reason, t))
  }

  return (
    <div
      className="flex items-start gap-3 px-4 py-3 transition-colors hover:bg-muted/25"
      data-proposal-row={p.id}
    >
      {selecting && (
        <div className="pt-0.5">
          <Checkbox
            checked={checked}
            aria-label={p.title}
            data-proposal-select-box={p.id}
            onChange={(e) => onToggleCheck?.(e.currentTarget.checked)}
          />
        </div>
      )}
      <button
        type="button"
        onClick={() => {
          if (selecting) {
            onToggleCheck?.(!checked)
          } else {
            go(`#/proposals/${encodeURIComponent(p.id)}`)
          }
        }}
        className="min-w-0 flex-1 text-left"
      >
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-medium text-foreground [overflow-wrap:anywhere]">{p.title}</span>
          {p.tags.length > 0 && <Tags ids={p.tags} max={3} />}
        </div>
        <div className="mt-0.5 flex flex-wrap items-center gap-x-1.5 gap-y-0.5 type-footnote text-muted-foreground">
          {parts.join(" · ")}
        </div>
        {p.started_item_id && (
          <div className="mt-1 type-footnote text-blue">
            {isOwnerTodoTarget(p)
              ? t("proposals:row.startedTodo")
              : t("proposals:row.startedLink", { target: p.started_item_id })}
          </div>
        )}
      </button>
      {p.suggested_tag && onSuggestAction && (
        <div className="flex shrink-0 items-center gap-1.5 type-footnote">
          <span className="text-muted-foreground">
            {t("proposals:row.suggestedTag", { tag: tagName(p.suggested_tag) })}
          </span>
          <Button
            size="sm"
            variant="outline"
            onClick={(e) => {
              e.stopPropagation()
              onSuggestAction(p.id, true)
            }}
          >
            {t("proposals:row.acceptTag")}
          </Button>
          <Button
            size="sm"
            variant="ghost"
            onClick={(e) => {
              e.stopPropagation()
              onSuggestAction(p.id, false)
            }}
          >
            {t("proposals:row.ignoreTag")}
          </Button>
        </div>
      )}
      {trailing}
    </div>
  )
}

export function ProposalsRoute({ sub, query }: { sub?: string; query?: string }) {
  void query
  if (sub === "audit") return <ProposalAuditViewPage />
  if (sub === "cleanup") return <ProposalCleanupViewPage />
  return <ProposalsMainPage activeProposalId={sub || null} />
}

function ProposalsMainPage({ activeProposalId }: { activeProposalId: string | null }) {
  useStore()
  const t = useT()

  const [search, setSearch] = useState("")
  const [showAllAttention, setShowAllAttention] = useState(false)
  const [groupMode, setGroupMode] = useState<RestingGroupMode>("project")
  const [expandedGroups, setExpandedGroups] = useState<Record<string, boolean>>({})
  const [observingOpen, setObservingOpen] = useState(false)

  const [selectingProjectId, setSelectingProjectId] = useState<string | null>(null)
  const [selectedIds, setSelectedIds] = useState<string[]>([])
  const [unassignedProjectTarget, setUnassignedProjectTarget] = useState<string>("")
  const [assignBusy, setAssignBusy] = useState(false)

  const [newOpen, setNewOpen] = useState(false)
  const [newTitle, setNewTitle] = useState("")
  const [newQuote, setNewQuote] = useState("")
  const [newWhy, setNewWhy] = useState("")
  const [newWakeDate, setNewWakeDate] = useState("")
  const [newBusy, setNewBusy] = useState(false)

  const [synthOpen, setSynthOpen] = useState(false)
  const [synthProjectId, setSynthProjectId] = useState<string | null>(null)
  const [synthProposalIds, setSynthProposalIds] = useState<string[]>([])
  const [synthTitle, setSynthTitle] = useState("")
  const [synthBusy, setSynthBusy] = useState(false)

  const q = useHubQuery<ProposalListResponse>(
    ["proposals-list", search.trim()],
    (signal) => proposalsApi.list(search, signal),
    { events: PROPOSAL_EVENTS },
  )

  const data = q.data

  const projectLabelById = useMemo(() => {
    const map = new Map<string, string>()
    for (const p of data?.projects ?? []) {
      map.set(p.id, p.name)
    }
    for (const p of st.projects) {
      if (!map.has(p.id)) map.set(p.id, p.name)
    }
    return map
  }, [data?.projects, st.projects])

  const projectSelectOptions: SelectOption[] = useMemo(() => {
    const opts: SelectOption[] = []
    for (const [id, name] of projectLabelById.entries()) {
      opts.push({ value: id, label: name })
    }
    return opts
  }, [projectLabelById])

  const allPoolCandidates = useMemo(() => {
    if (!data) return []
    const byId = new Map<string, ProposalView>()
    for (const item of [...data.attention, ...data.resting, ...data.observing]) {
      byId.set(item.id, item)
    }
    return [...byId.values()]
  }, [data])

  const visibleAttention = useMemo(() => {
    const list = data?.attention ?? []
    if (showAllAttention) return list
    return list.slice(0, DEFAULT_ATTENTION_DISPLAY_CAP)
  }, [data?.attention, showAllAttention])

  const attentionSameProjectSuggestion = useMemo(() => {
    const counts = new Map<string, ProposalView[]>()
    for (const p of data?.attention ?? []) {
      if (!p.project_id) continue
      const arr = counts.get(p.project_id) ?? []
      arr.push(p)
      counts.set(p.project_id, arr)
    }
    for (const [projectId, items] of counts.entries()) {
      if (items.length >= MIN_SYNTHESIS_SELECTION) {
        return {
          projectId,
          projectLabel: projectLabelById.get(projectId) ?? projectName(projectId),
          items,
        }
      }
    }
    return null
  }, [data?.attention, projectLabelById])

  const restingGroups: ProposalGroup[] = useMemo(() => {
    const list = data?.resting ?? []
    if (groupMode === "project") {
      const buckets = new Map<string, ProposalView[]>()
      for (const p of list) {
        const key = p.project_id ?? UNASSIGNED_PROJECT_KEY
        const arr = buckets.get(key) ?? []
        arr.push(p)
        buckets.set(key, arr)
      }
      const out: ProposalGroup[] = []
      for (const [key, items] of buckets.entries()) {
        out.push({
          key,
          label:
            key === UNASSIGNED_PROJECT_KEY
              ? t("proposals:resting.unassigned")
              : projectLabelById.get(key) ?? items[0]?.project_name ?? projectName(key),
          items,
        })
      }
      return out.sort((a, b) => {
        if (a.key === UNASSIGNED_PROJECT_KEY) return 1
        if (b.key === UNASSIGNED_PROJECT_KEY) return -1
        return b.items.length - a.items.length
      })
    }

    const tagBuckets = new Map<string, ProposalView[]>()
    for (const p of list) {
      const keys = p.tags.length > 0 ? p.tags : [UNASSIGNED_PROJECT_KEY]
      for (const tk of keys) {
        const arr = tagBuckets.get(tk) ?? []
        arr.push(p)
        tagBuckets.set(tk, arr)
      }
    }
    const out: ProposalGroup[] = []
    for (const [key, items] of tagBuckets.entries()) {
      out.push({
        key,
        label: key === UNASSIGNED_PROJECT_KEY ? t("proposals:resting.untagged") : tagName(key),
        items,
      })
    }
    return out.sort((a, b) => {
      if (a.key === UNASSIGNED_PROJECT_KEY) return 1
      if (b.key === UNASSIGNED_PROJECT_KEY) return -1
      return b.items.length - a.items.length
    })
  }, [data?.resting, groupMode, projectLabelById, t])

  const toggleGroupExpanded = (key: string) => {
    setExpandedGroups((prev) => ({ ...prev, [key]: !prev[key] }))
  }

  const toggleSelectMode = (projectId: string) => {
    if (selectingProjectId === projectId) {
      setSelectingProjectId(null)
      setSelectedIds([])
      return
    }
    setSelectingProjectId(projectId)
    setSelectedIds([])
    setExpandedGroups((prev) => ({ ...prev, [projectId]: true }))
  }

  const toggleProposalSelected = (id: string, next: boolean) => {
    setSelectedIds((prev) => {
      if (next) return prev.includes(id) ? prev : [...prev, id]
      return prev.filter((item) => item !== id)
    })
  }

  const openSynthesisDialog = (projectId: string | null, items: ProposalView[]) => {
    if (items.length < MIN_SYNTHESIS_SELECTION) return
    setSynthProjectId(projectId)
    setSynthProposalIds(items.map((p) => p.id))
    setSynthTitle(defaultSynthesisTitle(items))
    setSynthOpen(true)
  }

  const selectedProposals = useMemo(() => {
    const idSet = new Set(synthProposalIds)
    return allPoolCandidates.filter((p) => idSet.has(p.id))
  }, [allPoolCandidates, synthProposalIds])

  const synthUnionTags = useMemo(() => {
    const set = new Set<string>()
    for (const p of selectedProposals) {
      for (const tg of p.tags) set.add(tg)
    }
    return [...set]
  }, [selectedProposals])

  const handleSuggestTagAction = async (id: string, accept: boolean) => {
    try {
      await proposalsApi.patch(
        id,
        accept ? { accept_suggested_tag: true } : { clear_suggested_tag: true },
      )
      await q.reload()
    } catch (error) {
      toast((error as Error).message)
    }
  }

  const handleCreateManual = async () => {
    const title = newTitle.trim()
    if (!title) return
    setNewBusy(true)
    try {
      const wakeAtMs = newWakeDate ? new Date(`${newWakeDate}T09:00:00`).getTime() : null
      await proposalsApi.ingest({
        title,
        source_kind: "manual",
        source_quote: newQuote.trim(),
        why_parked: newWhy.trim(),
        wake_kind: wakeAtMs && Number.isFinite(wakeAtMs) ? "date" : "none",
        wake_at: wakeAtMs && Number.isFinite(wakeAtMs) ? wakeAtMs : null,
      })
      setNewOpen(false)
      setNewTitle("")
      setNewQuote("")
      setNewWhy("")
      setNewWakeDate("")
      await q.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setNewBusy(false)
    }
  }

  const handleBatchAssignUnassigned = async (ids: string[]) => {
    if (!unassignedProjectTarget || ids.length === 0) return
    setAssignBusy(true)
    try {
      const res = await proposalsApi.batchAssignProject({
        proposal_ids: ids,
        project_id: unassignedProjectTarget,
      })
      toast(
        t("proposals:resting.batchAssigned", {
          project: projectLabelById.get(unassignedProjectTarget) ?? projectName(unassignedProjectTarget),
          count: res.updated,
        }),
      )
      setUnassignedProjectTarget("")
      await q.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setAssignBusy(false)
    }
  }

  const handlePullObserving = async (id: string) => {
    try {
      await proposalsApi.pullObserving(id)
      toast(t("proposals:resting.pulled"))
      await q.reload()
    } catch (error) {
      toast((error as Error).message)
    }
  }

  const handleSynthesizeSubmit = async () => {
    if (synthProposalIds.length < MIN_SYNTHESIS_SELECTION || !synthTitle.trim()) return
    setSynthBusy(true)
    try {
      const res = await proposalsApi.synthesize({
        proposal_ids: synthProposalIds,
        title: synthTitle.trim(),
        project_id: synthProjectId,
        dispatch: true,
      })
      toast(t("proposals:synthesize.done"))
      setSynthOpen(false)
      setSelectingProjectId(null)
      setSelectedIds([])
      await q.reload()
      go(`#/items/${res.item_id}`)
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setSynthBusy(false)
    }
  }

  const selectingGroupItems = useMemo(() => {
    if (!selectingProjectId) return []
    const grp = restingGroups.find((g) => g.key === selectingProjectId)
    if (!grp) return []
    const set = new Set(selectedIds)
    return grp.items.filter((p) => set.has(p.id))
  }, [restingGroups, selectedIds, selectingProjectId])

  const totalOpenCount =
    (data?.attention.length ?? 0) + (data?.resting.length ?? 0) + (data?.observing.length ?? 0)
  const isCompletelyEmpty =
    !!data &&
    totalOpenCount === 0 &&
    data.started_or_closed.length === 0

  return (
    <>
      <Page
        title={t("proposals:page.title")}
        sub={t("proposals:page.subtitle")}
        actions={(
          <div className="flex items-center gap-1.5">
            <Button
              size="sm"
              variant="outline"
              data-proposals-new
              onClick={() => setNewOpen(true)}
            >
              <PlusIcon className="size-3.5" />
              <span>{t("proposals:page.newProposal")}</span>
            </Button>
            <DropdownMenu
              align="end"
              trigger={({ toggle, triggerProps }) => (
                <Button
                  size="icon-sm"
                  variant="ghost"
                  aria-label={t("proposals:page.moreMenu")}
                  data-proposals-more
                  {...triggerProps}
                  onClick={toggle}
                >
                  <MoreHorizontalIcon className="size-4" />
                </Button>
              )}
              items={[
                { label: t("proposals:page.menuAudit"), onSelect: () => go("#/proposals/audit") },
                { label: t("proposals:page.menuCleanup"), onSelect: () => go("#/proposals/cleanup") },
                { label: t("proposals:page.menuSettings"), divider: true, onSelect: () => go("#/settings/proposals") },
              ]}
            />
          </div>
        )}
        toolbar={(
          <SearchField
            value={search}
            clearable
            onClear={() => setSearch("")}
            onChange={(e) => setSearch(e.currentTarget.value)}
            placeholder={t("proposals:page.searchPlaceholder")}
            data-proposals-search
          />
        )}
        footer={selectingProjectId ? (
          <div className="mx-auto w-full max-w-[824px] shrink-0 px-4 pb-[calc(4.75rem+env(safe-area-inset-bottom))] sm:px-8 md:pb-5">
            <div
              className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border/70 bg-card px-4 py-3 shadow-sm"
              data-synthesis-bar
            >
              <span className="type-callout text-muted-foreground">
                {t("proposals:resting.synthesizeBarHint", {
                  project: projectLabelById.get(selectingProjectId) ?? projectName(selectingProjectId),
                  count: selectedIds.length,
                })}
              </span>
              <Button
                size="sm"
                disabled={selectedIds.length < MIN_SYNTHESIS_SELECTION}
                data-synthesis-open
                onClick={() => openSynthesisDialog(selectingProjectId, selectingGroupItems)}
              >
                {t("proposals:resting.synthesizeBtn", { count: selectedIds.length })}
              </Button>
            </div>
          </div>
        ) : undefined}
      >
        {q.loading && !data ? (
          <Loading />
        ) : q.error ? (
          <Empty title={t("proposals:page.loadFailed", { error: q.error.message })} />
        ) : isCompletelyEmpty ? (
          <Empty
            title={search.trim() ? t("proposals:page.searchEmpty") : t("proposals:page.emptyTitle")}
            sub={search.trim() ? undefined : t("proposals:page.emptySub")}
            data-proposals-empty
          />
        ) : (
          <div className="flex flex-col gap-6">
            <Section data-proposals-attention>
              <SectionLabel
                right={(data?.attention.length ?? 0) > DEFAULT_ATTENTION_DISPLAY_CAP ? (
                  <button
                    type="button"
                    onClick={() => setShowAllAttention((v) => !v)}
                    className="type-footnote text-muted-foreground hover:text-foreground"
                    data-attention-toggle
                  >
                    {showAllAttention
                      ? t("proposals:attention.showTop", { count: DEFAULT_ATTENTION_DISPLAY_CAP })
                      : t("proposals:attention.showAll", { count: data!.attention.length })}
                  </button>
                ) : undefined}
              >
                {t("proposals:attention.title")}
              </SectionLabel>
              {visibleAttention.length === 0 ? (
                <p className="type-callout text-muted-foreground" data-attention-empty>
                  {t("proposals:attention.empty")}
                </p>
              ) : (
                <Panel className="divide-y divide-border/60">
                  {visibleAttention.map((p) => (
                    <ProposalRowItem
                      key={p.id}
                      p={p}
                      showAttentionReason
                      onSuggestAction={(id, accept) => void handleSuggestTagAction(id, accept)}
                    />
                  ))}
                  {attentionSameProjectSuggestion && (
                    <div
                      className="flex flex-wrap items-center justify-between gap-2 bg-muted/20 px-4 py-2.5 type-footnote"
                      data-attention-synthesis-suggest
                    >
                      <span className="text-muted-foreground">
                        {t("proposals:attention.suggestSynthesize", {
                          project: attentionSameProjectSuggestion.projectLabel,
                          count: attentionSameProjectSuggestion.items.length,
                        })}
                      </span>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() =>
                          openSynthesisDialog(
                            attentionSameProjectSuggestion.projectId,
                            attentionSameProjectSuggestion.items,
                          )
                        }
                      >
                        {t("proposals:attention.suggestAction")}
                      </Button>
                    </div>
                  )}
                </Panel>
              )}
            </Section>

            {(data?.stale_cleanup_hint && data.stale_cleanup_hint.stale_count > 0) && (
              <button
                type="button"
                onClick={() => go("#/proposals/cleanup")}
                className="self-start text-left type-footnote text-muted-foreground hover:text-foreground"
                data-proposals-stale-hint
              >
                {t("proposals:hint.staleCleanup", {
                  count: data.stale_cleanup_hint.stale_count,
                  days: data.stale_cleanup_hint.threshold_days,
                })}
              </button>
            )}

            {(data?.observing.length ?? 0) > 0 && (
              <div className="flex flex-col gap-2" data-proposals-observing-hint>
                <div className="flex flex-wrap items-center gap-2 type-footnote text-muted-foreground">
                  <span>{t("proposals:hint.observing", { count: data!.observing.length })}</span>
                  <button
                    type="button"
                    onClick={() => setObservingOpen((v) => !v)}
                    className="text-blue hover:underline"
                    data-proposals-observing-toggle
                  >
                    {t("proposals:hint.observingAction")}
                  </button>
                </div>
                {observingOpen && (
                  <Panel className="divide-y divide-border/60" data-proposals-observing-list>
                    <div className="px-4 py-2 type-footnote font-medium text-muted-foreground">
                      {t("proposals:resting.observingTitle", { count: data!.observing.length })}
                    </div>
                    {data!.observing.map((p) => (
                      <ProposalRowItem
                        key={p.id}
                        p={p}
                        trailing={(
                          <Button
                            size="sm"
                            variant="outline"
                            data-proposal-pull={p.id}
                            onClick={(e) => {
                              e.stopPropagation()
                              void handlePullObserving(p.id)
                            }}
                          >
                            {t("proposals:resting.pullObserving")}
                          </Button>
                        )}
                      />
                    ))}
                  </Panel>
                )}
              </div>
            )}

            <Section data-proposals-resting>
              <SectionLabel
                right={(
                  <SegmentedControl<RestingGroupMode>
                    size="sm"
                    value={groupMode}
                    onChange={(mode) => {
                      setGroupMode(mode)
                      setSelectingProjectId(null)
                      setSelectedIds([])
                    }}
                    data={{ "data-resting-mode": groupMode }}
                    options={[
                      {
                        value: "project",
                        label: t("proposals:resting.byProject"),
                        data: { "data-resting-tab": "project" },
                      },
                      {
                        value: "tag",
                        label: t("proposals:resting.byTag"),
                        data: { "data-resting-tab": "tag" },
                      },
                    ]}
                  />
                )}
              >
                {t("proposals:resting.title")}
              </SectionLabel>

              {restingGroups.length === 0 ? (
                <p className="type-callout text-muted-foreground">
                  {search.trim() ? t("proposals:page.searchEmpty") : t("proposals:attention.empty")}
                </p>
              ) : (
                <Panel className="divide-y divide-border/60">
                  {restingGroups.map((group) => {
                    const isExpanded = !!expandedGroups[group.key]
                    const isSelecting = groupMode === "project" && selectingProjectId === group.key
                    const isRealProject = groupMode === "project" && group.key !== UNASSIGNED_PROJECT_KEY
                    const isUnassignedProject = groupMode === "project" && group.key === UNASSIGNED_PROJECT_KEY
                    return (
                      <div key={group.key} data-proposal-group={group.key}>
                        <div className="flex items-center gap-2 px-4 py-3">
                          <button
                            type="button"
                            onClick={() => toggleGroupExpanded(group.key)}
                            className="flex min-w-0 flex-1 items-center gap-2 text-left"
                            data-proposal-group-toggle={group.key}
                          >
                            {isExpanded ? (
                              <ChevronDownIcon className="size-4 shrink-0 text-muted-foreground" />
                            ) : (
                              <ChevronRightIcon className="size-4 shrink-0 text-muted-foreground" />
                            )}
                            <span className="truncate font-medium text-foreground">{group.label}</span>
                            <span className="shrink-0 type-footnote text-muted-foreground">
                              {t("proposals:resting.countLabel", { count: group.items.length })}
                            </span>
                            {!isExpanded && group.items[0] && (
                              <span className="min-w-0 flex-1 truncate type-footnote text-tertiary">
                                {t("proposals:resting.latestPrefix")}{group.items[0].title}
                              </span>
                            )}
                          </button>
                          {isRealProject && (
                            <Button
                              size="sm"
                              variant={isSelecting ? "secondary" : "ghost"}
                              data-project-select={group.key}
                              onClick={() => toggleSelectMode(group.key)}
                            >
                              {isSelecting
                                ? t("proposals:resting.cancelSelect")
                                : t("proposals:resting.selectAction")}
                            </Button>
                          )}
                        </div>

                        {isExpanded && (
                          <div className="border-t border-border/50 divide-y divide-border/50">
                            {isUnassignedProject && projectSelectOptions.length > 0 && (
                              <div className="flex flex-wrap items-center gap-2 bg-muted/20 px-4 py-2.5">
                                <div className="min-w-48 flex-1">
                                  <Select
                                    size="sm"
                                    value={unassignedProjectTarget}
                                    options={projectSelectOptions}
                                    placeholder={t("proposals:resting.batchAssignPlaceholder")}
                                    onChange={(v) => setUnassignedProjectTarget(v)}
                                  />
                                </div>
                                <Button
                                  size="sm"
                                  variant="outline"
                                  disabled={assignBusy || !unassignedProjectTarget}
                                  data-unassigned-batch-assign
                                  onClick={() =>
                                    void handleBatchAssignUnassigned(group.items.map((x) => x.id))
                                  }
                                >
                                  {t("proposals:resting.batchAssignBtn")}
                                </Button>
                              </div>
                            )}

                            {group.items.map((p) => (
                              <ProposalRowItem
                                key={p.id}
                                p={p}
                                selecting={isSelecting}
                                checked={selectedIds.includes(p.id)}
                                onToggleCheck={(next) => toggleProposalSelected(p.id, next)}
                                onSuggestAction={(id, accept) => void handleSuggestTagAction(id, accept)}
                              />
                            ))}
                          </div>
                        )}
                      </div>
                    )
                  })}
                </Panel>
              )}
            </Section>

            {(data?.started_or_closed.length ?? 0) > 0 && (
              <Disclosure
                label={t("proposals:resting.closedTitle", { count: data!.started_or_closed.length })}
                data-proposals-closed-disclosure
              >
                <Panel className="mt-2 divide-y divide-border/60">
                  {data!.started_or_closed.map((p) => (
                    <ProposalRowItem
                      key={p.id}
                      p={p}
                      trailing={(
                        <span className="shrink-0 type-footnote text-muted-foreground">
                          {statusLabel(p.status, t)}
                        </span>
                      )}
                    />
                  ))}
                </Panel>
              </Disclosure>
            )}
          </div>
        )}
      </Page>

      <ProposalDetailDrawer
        proposalId={activeProposalId}
        mergeCandidates={allPoolCandidates}
        onClose={() => go("#/proposals")}
        onChanged={q.reload}
      />

      <Dialog
        open={newOpen}
        onOpenChange={setNewOpen}
        title={t("proposals:page.newProposal")}
        data-proposal-new-dialog
        footer={(
          <>
            <Button size="sm" variant="ghost" onClick={() => setNewOpen(false)}>
              {t("common:action.cancel")}
            </Button>
            <Button
              size="sm"
              disabled={newBusy || !newTitle.trim()}
              data-proposal-new-submit
              onClick={() => void handleCreateManual()}
            >
              {t("proposals:page.newSubmit")}
            </Button>
          </>
        )}
      >
        <div className="flex flex-col gap-3">
          <Input
            value={newTitle}
            onChange={(e) => setNewTitle(e.target.value)}
            placeholder={t("proposals:page.newTitlePlaceholder")}
            data-proposal-new-title
          />
          <Textarea
            value={newQuote}
            onChange={(e) => setNewQuote(e.target.value)}
            placeholder={t("proposals:page.newQuotePlaceholder")}
            className="min-h-16"
          />
          <Input
            value={newWhy}
            onChange={(e) => setNewWhy(e.target.value)}
            placeholder={t("proposals:page.newWhyPlaceholder")}
          />
          <label className="flex flex-col gap-1 type-footnote text-muted-foreground">
            <span>{t("proposals:page.newWakeLabel")}</span>
            <Input
              type="date"
              value={newWakeDate}
              onChange={(e) => setNewWakeDate(e.target.value)}
            />
          </label>
        </div>
      </Dialog>

      <Dialog
        open={synthOpen}
        onOpenChange={setSynthOpen}
        title={t("proposals:synthesize.dialogTitle")}
        description={t("proposals:synthesize.dialogDesc", {
          project: synthProjectId
            ? projectLabelById.get(synthProjectId) ?? projectName(synthProjectId)
            : t("proposals:resting.unassigned"),
          count: selectedProposals.length,
        })}
        data-synthesis-dialog
        footer={(
          <>
            <Button size="sm" variant="ghost" onClick={() => setSynthOpen(false)}>
              {t("common:action.cancel")}
            </Button>
            <Button
              size="sm"
              disabled={synthBusy || !synthTitle.trim() || selectedProposals.length < MIN_SYNTHESIS_SELECTION}
              data-synthesis-submit
              onClick={() => void handleSynthesizeSubmit()}
            >
              {synthBusy ? t("proposals:synthesize.submitting") : t("proposals:synthesize.submit")}
            </Button>
          </>
        )}
      >
        <div className="flex flex-col gap-4">
          <label className="flex flex-col gap-1.5">
            <span className="type-footnote font-medium text-muted-foreground">
              {t("proposals:synthesize.titleLabel")}
            </span>
            <Input
              value={synthTitle}
              onChange={(e) => setSynthTitle(e.target.value)}
              placeholder={t("proposals:synthesize.titlePlaceholder")}
              data-synthesis-title
            />
          </label>

          {synthUnionTags.length > 0 && (
            <div className="flex flex-col gap-1.5">
              <span className="type-footnote font-medium text-muted-foreground">
                {t("proposals:synthesize.tagsLabel")}
              </span>
              <Tags ids={synthUnionTags} />
            </div>
          )}

          <div className="flex flex-col gap-1.5">
            <span className="type-footnote font-medium text-muted-foreground">
              {t("proposals:synthesize.sourcesLabel", { count: selectedProposals.length })}
            </span>
            <ul className="max-h-48 divide-y divide-border/50 overflow-y-auto rounded-lg border border-border/60">
              {selectedProposals.map((p) => (
                <li key={p.id} className="px-3 py-2 text-sm">
                  <div className="font-medium text-foreground">{p.title}</div>
                  <div className="type-footnote text-muted-foreground">
                    {p.code} · {p.proposer_name || t("proposals:row.proposerUnknown")}
                  </div>
                </li>
              ))}
            </ul>
          </div>
        </div>
      </Dialog>
    </>
  )
}
