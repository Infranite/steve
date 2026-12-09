import { useMemo, useState } from "react"
import { proposalsApi, type ProposalListResponse, type ProposalView } from "@/api/proposals"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useHubQuery } from "@/data/use-hub-query"
import type { ProposalCleanupActionKind } from "@/gen"
import { useT } from "@/i18n"
import { STALE_CLEANUP_PROMPT_DAYS } from "@/proposals/constants"
import { toast } from "@/store"
import { Empty, go, Loading, Page, Panel } from "@/ui"
import { formatProposalAge, proposalAgeDays, sourceLabel } from "./shared"

const PROPOSAL_EVENTS = ["proposal"] as const

export function ProposalCleanupViewPage() {
  const t = useT()
  const q = useHubQuery<ProposalListResponse>(
    ["proposals-list", ""],
    (signal) => proposalsApi.list(undefined, signal),
    { events: PROPOSAL_EVENTS },
  )

  const [choices, setChoices] = useState<Record<string, ProposalCleanupActionKind>>({})
  const [reasons, setReasons] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)

  const candidates: ProposalView[] = useMemo(() => {
    const resting = q.data?.resting ?? []
    const threshold = q.data?.stale_cleanup_hint?.threshold_days ?? STALE_CLEANUP_PROMPT_DAYS
    const stale = resting.filter((p) => proposalAgeDays(p.last_mentioned_at) >= threshold)
    return stale.length > 0 ? stale : resting
  }, [q.data])

  const actionOf = (id: string): ProposalCleanupActionKind => choices[id] ?? "keep_resting"

  const applyBatch = async () => {
    const actionable = candidates
      .filter((p) => actionOf(p.id) !== "keep_resting")
      .map((p) => ({
        proposal_id: p.id,
        action: actionOf(p.id),
        reason: (reasons[p.id] ?? "").trim(),
      }))
    if (actionable.length === 0) return
    setBusy(true)
    try {
      const res = await proposalsApi.batchCleanup({ actions: actionable })
      toast(t("proposals:cleanup.applied", { count: res.processed }))
      setChoices({})
      setReasons({})
      await q.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setBusy(false)
    }
  }

  const actionableCount = candidates.filter((p) => actionOf(p.id) !== "keep_resting").length

  return (
    <Page
      title={t("proposals:cleanup.title")}
      sub={t("proposals:cleanup.sub")}
      back={["#/proposals", t("proposals:cleanup.back")]}
      actions={(
        <Button
          size="sm"
          disabled={busy || actionableCount === 0}
          data-cleanup-apply
          onClick={() => void applyBatch()}
        >
          {t("proposals:cleanup.apply", { count: actionableCount })}
        </Button>
      )}
    >
      {q.loading && !q.data ? (
        <Loading />
      ) : q.error ? (
        <Empty title={t("proposals:page.loadFailed", { error: q.error.message })} />
      ) : candidates.length === 0 ? (
        <Empty title={t("proposals:cleanup.empty")} data-proposals-cleanup-empty />
      ) : (
        <Panel className="divide-y divide-border/60" data-proposals-cleanup-list>
          {candidates.map((p) => {
            const act = actionOf(p.id)
            return (
              <div key={p.id} className="flex flex-col gap-2.5 px-4 py-3" data-cleanup-row={p.id}>
                <div className="flex flex-wrap items-start justify-between gap-3">
                  <button
                    type="button"
                    onClick={() => go(`#/proposals/${p.id}`)}
                    className="min-w-0 flex-1 text-left"
                  >
                    <div className="truncate font-medium text-foreground">{p.title}</div>
                    <div className="mt-0.5 type-footnote text-muted-foreground">
                      {[p.proposer_name || t("proposals:row.proposerUnknown"), sourceLabel(p.source_kind, t), formatProposalAge(p.created_at, t)].join(" · ")}
                    </div>
                  </button>
                  <SegmentedControl<ProposalCleanupActionKind>
                    size="sm"
                    value={act}
                    onChange={(v) => setChoices((prev) => ({ ...prev, [p.id]: v }))}
                    options={[
                      { value: "keep_resting", label: t("proposals:cleanup.keep") },
                      { value: "start", label: t("proposals:cleanup.start") },
                      { value: "dismiss", label: t("proposals:cleanup.dismiss") },
                    ]}
                  />
                </div>
                {act === "dismiss" && (
                  <Input
                    value={reasons[p.id] ?? ""}
                    onChange={(e) => setReasons((prev) => ({ ...prev, [p.id]: e.target.value }))}
                    placeholder={t("proposals:cleanup.reasonPlaceholder")}
                  />
                )}
              </div>
            )
          })}
        </Panel>
      )}
    </Page>
  )
}
