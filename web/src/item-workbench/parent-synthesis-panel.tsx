import { useMemo, useState } from "react"
import { ArrowUpRightIcon, ChevronDownIcon, ChevronRightIcon, CornerDownLeftIcon } from "lucide-react"
import { cn } from "cn"
import { proposalsApi } from "@/api/proposals"
import { AgentPlan, type PlanStep as AffectPlanStep } from "@/components/affect/agent-plan-clean"
import { Avatar, AvatarGroup } from "@/components/affect/avatar-clean"
import { Dialog } from "@/components/affect/dialog-clean"
import { HoverCard } from "@/components/affect/hover-card-clean"
import { ParallelAttempts, type Attempt, type PacLabels } from "@/components/affect/parallel-attempts-clean"
import { Popover } from "@/components/affect/popover-clean"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Button } from "@/components/ui/button"
import { Textarea } from "@/components/ui/textarea"
import { useTick } from "@/components/work-trail"
import { useViewKinds } from "@/data/sync"
import type { ItemProposalRef, ItemProposalsResponse, ItemWorkflowRun } from "@/gen"
import { useT } from "@/i18n"
import { clockDur, msDur } from "@/i18n/format"
import { PARENT_SYNTHESIS_SUBTASK_DONE_FOLD_THRESHOLD } from "@/proposals/constants"
import { externalLinkProps, isWorkspaceOwnerRef, quietStatusLabel, safeHref, sourceLabel, statusLabel } from "@/proposals/shared"
import { botName, getItem, st, toast, type Item } from "@/store"
import { go, ItemNo } from "@/ui"
import { planLabels } from "./diagram-labels"
import {
  buildWorkflowSubtaskModels,
  type WorkflowSubtaskLiveItem,
  type WorkflowSubtaskModel,
} from "./workflow-subtasks-model"

type ParentTab = "subtasks" | "plan" | "tree"

const MS_TEN_SECONDS = 10_000
const fmtTime = (ms: number) => (ms < MS_TEN_SECONDS ? msDur(Math.max(0, ms)) : clockDur(Math.max(0, ms)))

function summaryGoalText(item: Item): string {
  const raw = item.goals[0]?.trim() || ""
  if (!raw || /^\d+\.\s+\[P-/.test(raw) || raw.startsWith("- ") || raw.startsWith("#")) {
    return item.t.trim()
  }
  const firstLine = raw.split(/\r?\n/)[0]?.replace(/^#+\s*/, "").trim() ?? ""
  return firstLine || item.t
}

export function ParentSynthesisPanel({
  item,
  itemProposals,
  run,
  onReloadProposals,
}: {
  item: Item
  itemProposals: ItemProposalsResponse
  run: ItemWorkflowRun | null
  onReloadProposals: () => Promise<void>
  onOpenWorkflow?: () => void
}) {
  const t = useT()
  const viewEpoch = useViewKinds(["item"])
  const anyActive = !!run?.calls.some((c) => c.status === "dispatched")
  const now = useTick(anyActive)

  const [tab, setTab] = useState<ParentTab>("subtasks")
  const [sourcesOpen, setSourcesOpen] = useState(false)
  const [selectedCallId, setSelectedCallId] = useState<string | null>(null)
  const [showAllDone, setShowAllDone] = useState(false)
  const [unsplitOpen, setUnsplitOpen] = useState(false)

  const [returnTarget, setReturnTarget] = useState<ItemProposalRef | null>(null)
  const [returnReason, setReturnReason] = useState("")
  const [returnBusy, setReturnBusy] = useState(false)

  const labels = useMemo(
    () => ({
      botName,
      unassigned: t("views:item.workbench.workflow.unassigned"),
      reviewTag: t("views:item.workbench.workflow.reviewTag"),
      reviewApproved: t("views:item.workbench.workflow.reviewApproved"),
      reviewRejected: t("views:item.workbench.workflow.reviewRejected"),
      attemptRetry: (n: number) => t("views:item.workbench.workflow.attemptRetry", { n }),
      planProgress: (done: number, total: number) =>
        t("views:item.workbench.workflow.planProgress", { done, total }),
      waitingStatus: t("views:item.workbench.workflow.subtaskStatus.waiting"),
      callStatus: {
        queued: t("views:item.workbench.workflow.callStatus.queued"),
        dispatched: t("views:item.workbench.workflow.callStatus.dispatched"),
        completed: t("views:item.workbench.workflow.callStatus.completed"),
        failed: t("views:item.workbench.workflow.callStatus.failed"),
        cancelled: t("views:item.workbench.workflow.callStatus.cancelled"),
      },
    }),
    [t],
  )

  const models: WorkflowSubtaskModel[] = useMemo(() => {
    void viewEpoch
    if (!run) return []
    return buildWorkflowSubtaskModels(
      run,
      (childId): WorkflowSubtaskLiveItem | undefined => {
        const live = getItem(childId)
        if (!live) return undefined
        return {
          title: live.t,
          botId: live.b || undefined,
          st: live.st,
          progress: live.progress || undefined,
          planDone: live.planDone,
          planTotal: live.planTotal,
        }
      },
      labels,
      now,
    )
  }, [labels, now, run, viewEpoch])

  const externalParticipants = useMemo(() => {
    const map = new Map<string, string>()
    const meId = st.me?.party_id ?? st.me?.user_id
    const meName = st.me?.name
    for (const ref of itemProposals.proposals) {
      const candidates: Array<[string | null | undefined, string | null | undefined]> = [
        [ref.proposer_party_id, ref.proposer_name],
        [ref.owner_party_id, ref.owner_name],
      ]
      for (const [partyId, rawName] of candidates) {
        const name = rawName?.trim()
        if (!name || isWorkspaceOwnerRef(partyId, name, meId, meName)) continue
        if (!map.has(name)) map.set(name, name)
      }
    }
    return [...map.values()]
  }, [itemProposals.proposals])

  const doneModels = useMemo(() => models.filter((m) => m.status === "done"), [models])
  const shouldFoldDone =
    !showAllDone && doneModels.length > PARENT_SYNTHESIS_SUBTASK_DONE_FOLD_THRESHOLD

  const visibleModels = useMemo(() => {
    if (!shouldFoldDone) return models
    let seenDone = 0
    return models.filter((m) => {
      if (m.status !== "done") return true
      seenDone += 1
      return seenDone <= PARENT_SYNTHESIS_SUBTASK_DONE_FOLD_THRESHOLD
    })
  }, [models, shouldFoldDone])

  const proposalByCall = useMemo(() => {
    const map = new Map<string, ItemProposalRef>()
    for (const ref of itemProposals.proposals) {
      if (ref.matched_call_id) map.set(ref.matched_call_id, ref)
      if (ref.matched_child_item_id) {
        const matchedCall = models.find((m) => m.childItemId === ref.matched_child_item_id)
        if (matchedCall && !map.has(matchedCall.callId)) map.set(matchedCall.callId, ref)
      }
    }
    return map
  }, [itemProposals.proposals, models])

  const unsplitProposals = useMemo(() => {
    const activeCallIds = new Set(models.map((m) => m.callId))
    return itemProposals.proposals.filter(
      (ref) =>
        ref.status === "resting" ||
        !ref.matched_call_id ||
        !activeCallIds.has(ref.matched_call_id),
    )
  }, [itemProposals.proposals, models])

  const pacLabels: Partial<PacLabels> = useMemo(
    () => ({
      working: t("proposals:parent.statusQuiet.running"),
      list: t("proposals:parent.tabs.subtasks"),
      status: {
        running: t("proposals:parent.statusQuiet.running"),
        done: t("proposals:parent.statusQuiet.done"),
        failed: t("proposals:parent.statusQuiet.failed"),
        waiting: t("proposals:parent.statusQuiet.waiting"),
        rejected: t("proposals:parent.statusQuiet.rejected"),
        queued: t("proposals:parent.statusQuiet.queued"),
        stopped: t("proposals:parent.statusQuiet.stopped"),
      },
    }),
    [t],
  )

  const attempts: Attempt[] = visibleModels.map((m) => {
    const durText = m.durationMs !== undefined ? fmtTime(m.durationMs) : ""
    const isSel = selectedCallId === m.callId
    return {
      id: m.callId,
      name: m.title,
      approach: m.whoLabel,
      status: m.status,
      progress: m.progress,
      step: m.status === "running" ? m.stepText : "",
      figures: [quietStatusLabel(m.status, t), durText],
      action: m.childItemId ? (
        <a
          href={`#/items/${m.childItemId}`}
          onClick={(e) => e.stopPropagation()}
          data-parent-subtask-code={m.childItemId}
          className={cn(
            "inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 type-footnote font-mono text-muted-foreground transition-opacity hover:text-foreground",
            isSel ? "opacity-100" : "opacity-0 focus-visible:opacity-100",
          )}
        >
          <span>{t("proposals:parent.openChild", { code: m.childItemId })}</span>
          <ArrowUpRightIcon className="size-3 shrink-0" />
        </a>
      ) : undefined,
      attrs: {
        "data-parent-subtask": m.callId,
        "data-parent-subtask-status": m.status,
        ...(m.childItemId ? { "data-parent-subtask-child": m.childItemId } : {}),
      },
    }
  })

  const selectedModel = models.find((m) => m.callId === selectedCallId) ?? null
  const selectedSource = selectedModel ? proposalByCall.get(selectedModel.callId) ?? null : null

  const planSteps: AffectPlanStep[] = useMemo(() => {
    if ((item.plan?.length ?? 0) > 0) {
      const list = item.plan!
      const firstOpen = list.findIndex((x) => !x[1])
      return list.map(([title, done], idx) => ({
        id: `plan-${idx}`,
        title,
        status:
          done === 1
            ? "done"
            : done === 2
              ? "skipped"
              : idx === firstOpen && item.st === "run"
                ? "active"
                : "pending",
      }))
    }
    return models.map((m) => ({
      id: m.callId,
      title: m.title,
      detail: quietStatusLabel(m.status, t),
      status:
        m.status === "done"
          ? "done"
          : m.status === "failed"
            ? "failed"
            : m.status === "stopped"
              ? "skipped"
              : m.status === "running"
                ? "active"
                : "pending",
    }))
  }, [item.plan, item.st, models, t])

  const planDoneCount = planSteps.filter((s) => s.status === "done").length

  const handleConfirmReturn = async () => {
    if (!returnTarget || !returnReason.trim()) return
    setReturnBusy(true)
    try {
      await proposalsApi.returnFromParent(returnTarget.id, {
        reason: returnReason.trim(),
        parent_item_id: item.id,
      })
      toast(t("proposals:parent.returnedToast"))
      setReturnTarget(null)
      setReturnReason("")
      await onReloadProposals()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setReturnBusy(false)
    }
  }

  return (
    <section
      className="flex flex-col gap-4 rounded-xl border border-border/60 bg-card/50 p-4"
      data-parent-synthesis-panel={item.id}
    >
      <div
        className="flex flex-wrap items-center justify-between gap-3 border-b border-border/50 pb-3"
        data-parent-synthesis-strip
      >
        <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1.5">
          <p className="min-w-0 truncate text-sm text-foreground">
            <span className="text-muted-foreground">{t("proposals:parent.goalPrefix")}</span>
            <span>{summaryGoalText(item)}</span>
          </p>

          <span className="relative inline-flex shrink-0">
            <button
              type="button"
              onClick={() => setSourcesOpen((v) => !v)}
              data-parent-sources-trigger
              className="rounded-md border border-border/60 px-2 py-0.5 type-footnote text-muted-foreground hover:text-foreground"
            >
              {t("proposals:parent.sourcesButton", { count: itemProposals.proposals.length })}
            </button>
            <Popover
              open={sourcesOpen}
              onClose={() => setSourcesOpen(false)}
              title={t("proposals:parent.sourcesPopoverTitle", { count: itemProposals.proposals.length })}
              description={t("proposals:parent.sourcesHint")}
              width={360}
              data-parent-sources-popover
            >
              <ul className="mt-2 flex flex-col divide-y divide-border/50">
                {itemProposals.proposals.map((ref) => {
                  const href = safeHref(ref.source_link)
                  return (
                    <li key={ref.id} className="py-2">
                      <HoverCard
                        content={(
                          <div className="flex flex-col gap-1.5 text-xs">
                            <div className="font-medium text-foreground">
                              {sourceLabel(ref.source_kind, t)} · {ref.proposer_name || t("proposals:row.proposerUnknown")}
                            </div>
                            {ref.source_quote && (
                              <p className="text-muted-foreground">{ref.source_quote}</p>
                            )}
                            {(ref.chosen_option_title || ref.recommendation) && (
                              <p className="text-foreground">
                                {ref.chosen_option_title || ref.recommendation}
                              </p>
                            )}
                            {href && (
                              <a
                                href={href}
                                {...externalLinkProps(href)}
                                className="text-blue hover:underline"
                              >
                                {t("proposals:drawer.openSource")}
                              </a>
                            )}
                          </div>
                        )}
                      >
                        <button
                          type="button"
                          onClick={() => {
                            setSourcesOpen(false)
                            go(`#/proposals/${encodeURIComponent(ref.id)}`)
                          }}
                          data-parent-source-ref={ref.id}
                          className="w-full text-left text-sm font-medium text-foreground hover:text-blue"
                        >
                          {ref.code} · {ref.title}
                        </button>
                      </HoverCard>
                    </li>
                  )
                })}
              </ul>
            </Popover>
          </span>
        </div>

        {externalParticipants.length > 0 && (
          <div className="shrink-0" data-parent-participants>
            <AvatarGroup
              size={24}
              max={4}
              moreLabel={(n) => t("proposals:parent.participantsMore", { count: n })}
            >
              {externalParticipants.map((name) => (
                <Avatar key={name} name={name} size={24} />
              ))}
            </AvatarGroup>
          </div>
        )}
      </div>

      <SegmentedControl<ParentTab>
        variant="underline"
        kind="tabs"
        size="sm"
        value={tab}
        onChange={setTab}
        data={{ "data-parent-synthesis-tabs": tab }}
        options={[
          {
            value: "subtasks",
            label: t("proposals:parent.tabs.subtasks"),
            count: models.length,
            data: { "data-parent-tab": "subtasks" },
          },
          {
            value: "plan",
            label: t("proposals:parent.tabs.plan"),
            data: { "data-parent-tab": "plan" },
          },
          {
            value: "tree",
            label: t("proposals:parent.tabs.tree"),
            data: { "data-parent-tab": "tree" },
          },
        ]}
      />

      {tab === "subtasks" && (
        <div
          className="flex flex-col gap-3 [&_[data-parent-subtask]:hover_[data-parent-subtask-code]]:opacity-100"
          data-parent-subtasks-pane
        >
          {models.length === 0 ? (
            <p className="type-callout text-muted-foreground">{t("proposals:parent.treeNoChildren")}</p>
          ) : (
            <ParallelAttempts
              attempts={attempts}
              pickable={false}
              header={null}
              selected={selectedCallId}
              onSelect={(att) => setSelectedCallId((prev) => (prev === att.id ? null : att.id))}
              labels={pacLabels}
              footer={doneModels.length > PARENT_SYNTHESIS_SUBTASK_DONE_FOLD_THRESHOLD ? (
                <button
                  type="button"
                  onClick={() => setShowAllDone((v) => !v)}
                  className="type-footnote text-muted-foreground hover:text-foreground"
                  data-parent-done-fold
                >
                  {t("proposals:parent.doneFoldToggle", { count: doneModels.length })}
                </button>
              ) : undefined}
            />
          )}

          {selectedModel && (
            <div
              className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/60 bg-muted/25 px-3 py-2 type-footnote"
              data-parent-subtask-detail={selectedModel.callId}
            >
              <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-3 gap-y-1">
                {selectedModel.childItemId && (
                  <button
                    type="button"
                    onClick={() => go(`#/items/${selectedModel.childItemId}`)}
                    className="inline-flex items-center gap-1 font-mono text-blue hover:underline"
                  >
                    <span>{t("proposals:parent.openChild", { code: selectedModel.childItemId })}</span>
                    <ArrowUpRightIcon className="size-3" />
                  </button>
                )}
                {selectedSource && (
                  <button
                    type="button"
                    onClick={() => go(`#/proposals/${encodeURIComponent(selectedSource.id)}`)}
                    className="truncate text-muted-foreground hover:text-foreground"
                  >
                    {t("proposals:parent.sourceQuoteLabel", { title: selectedSource.title })}
                  </button>
                )}
              </div>
              {selectedSource && selectedSource.status !== "resting" && (
                <Button
                  size="sm"
                  variant="ghost"
                  data-parent-return-proposal={selectedSource.id}
                  onClick={() => {
                    setReturnTarget(selectedSource)
                    setReturnReason("")
                  }}
                >
                  <CornerDownLeftIcon className="size-3.5" />
                  <span>{t("proposals:parent.returnBtn")}</span>
                </Button>
              )}
            </div>
          )}

          {unsplitProposals.length > 0 && (
            <div className="flex flex-col gap-2 pt-1" data-parent-unsplit-line>
              <button
                type="button"
                onClick={() => setUnsplitOpen((v) => !v)}
                className="inline-flex items-center gap-1 self-start type-footnote text-muted-foreground hover:text-foreground"
                data-parent-unsplit-toggle
              >
                {unsplitOpen ? <ChevronDownIcon className="size-3.5" /> : <ChevronRightIcon className="size-3.5" />}
                <span>{t("proposals:parent.unsplitLine", { count: unsplitProposals.length })}</span>
              </button>
              {unsplitOpen && (
                <ul className="flex flex-col divide-y divide-border/50 rounded-lg border border-border/50">
                  {unsplitProposals.map((ref) => (
                    <li
                      key={ref.id}
                      className="flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-sm"
                    >
                      <button
                        type="button"
                        onClick={() => go(`#/proposals/${encodeURIComponent(ref.id)}`)}
                        className="min-w-0 flex-1 truncate text-left text-foreground hover:text-blue"
                      >
                        {ref.code} · {ref.title}
                      </button>
                      <div className="flex shrink-0 items-center gap-2">
                        {ref.status === "resting" ? (
                          <span className="rounded bg-muted px-1.5 py-0.5 type-footnote text-muted-foreground">
                            {t("proposals:parent.returnedTag")}
                          </span>
                        ) : (
                          <Button
                            size="sm"
                            variant="ghost"
                            data-parent-return-proposal={ref.id}
                            onClick={() => {
                              setReturnTarget(ref)
                              setReturnReason("")
                            }}
                          >
                            {t("proposals:parent.returnBtn")}
                          </Button>
                        )}
                      </div>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </div>
      )}

      {tab === "plan" && (
        <div className="flex flex-col gap-3" data-parent-plan-pane>
          {planSteps.length === 0 ? (
            <p className="type-callout text-muted-foreground">{t("proposals:parent.planEmpty")}</p>
          ) : (
            <>
              <div className="type-footnote tabular-nums text-muted-foreground">
                {t("proposals:parent.planProgress", { done: planDoneCount, total: planSteps.length })}
              </div>
              <AgentPlan
                steps={planSteps}
                status={item.st === "done" ? "done" : "running"}
                labels={planLabels(t)}
              />
            </>
          )}
        </div>
      )}

      {tab === "tree" && (
        <div className="flex flex-col gap-4 text-sm" data-parent-tree-pane>
          <div>
            <div className="type-footnote font-medium text-muted-foreground">
              {t("proposals:parent.treeParent")}
            </div>
            <div className="mt-1 flex items-center gap-2 font-medium text-foreground">
              <ItemNo id={item.id} />
              <span>{item.t}</span>
            </div>
          </div>

          <div>
            <div className="type-footnote font-medium text-muted-foreground">
              {t("proposals:parent.treeChildren", { count: models.filter((m) => m.childItemId).length })}
            </div>
            {models.some((m) => m.childItemId) ? (
              <ul className="mt-1.5 flex flex-col gap-1.5 border-l border-border pl-3">
                {models.map((m) => (
                  <li key={m.callId} className="flex items-center justify-between gap-2">
                    <button
                      type="button"
                      onClick={() => m.childItemId && go(`#/items/${m.childItemId}`)}
                      className="flex min-w-0 items-center gap-2 text-left hover:text-blue"
                    >
                      {m.childItemId && <ItemNo id={m.childItemId} />}
                      <span className="truncate text-foreground">{m.title}</span>
                    </button>
                    <span className="shrink-0 type-footnote text-muted-foreground">
                      {quietStatusLabel(m.status, t)}
                    </span>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="mt-1 type-footnote text-muted-foreground">{t("proposals:parent.treeNoChildren")}</p>
            )}
          </div>

          <div>
            <div className="type-footnote font-medium text-muted-foreground">
              {t("proposals:parent.treeSources", { count: itemProposals.proposals.length })}
            </div>
            <ul className="mt-1.5 flex flex-col gap-1.5 border-l border-border pl-3">
              {itemProposals.proposals.map((ref) => (
                <li key={ref.id} className="flex items-center justify-between gap-2">
                  <button
                    type="button"
                    onClick={() => go(`#/proposals/${encodeURIComponent(ref.id)}`)}
                    className="min-w-0 truncate text-left text-foreground hover:text-blue"
                  >
                    {ref.code} · {ref.title}
                  </button>
                  <span className="shrink-0 type-footnote text-muted-foreground">
                    {statusLabel(ref.status, t)}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        </div>
      )}

      <Dialog
        open={!!returnTarget}
        onOpenChange={(open) => {
          if (!open) setReturnTarget(null)
        }}
        title={returnTarget ? t("proposals:parent.returnTitle", { title: returnTarget.title }) : ""}
        description={t("proposals:parent.returnDesc")}
        data-parent-return-dialog
        footer={(
          <>
            <Button size="sm" variant="ghost" onClick={() => setReturnTarget(null)}>
              {t("common:action.cancel")}
            </Button>
            <Button
              size="sm"
              disabled={returnBusy || !returnReason.trim()}
              data-parent-return-confirm
              onClick={() => void handleConfirmReturn()}
            >
              {t("proposals:parent.returnConfirm")}
            </Button>
          </>
        )}
      >
        <Textarea
          value={returnReason}
          onChange={(e) => setReturnReason(e.target.value)}
          placeholder={t("proposals:parent.returnPlaceholder")}
          className="min-h-20"
          data-parent-return-reason
        />
      </Dialog>
    </section>
  )
}
