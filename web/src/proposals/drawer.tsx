import { useEffect, useMemo, useState } from "react"
import { ArrowUpRightIcon, CheckIcon, ExternalLinkIcon, GitMergeIcon, PauseIcon, PlayIcon, RotateCcwIcon, XCircleIcon } from "lucide-react"
import { proposalsApi, type ProposalDetailResponse, type ProposalView } from "@/api/proposals"
import { Dialog } from "@/components/affect/dialog-clean"
import { Select, type SelectOption } from "@/components/affect/select-clean"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet"
import { Textarea } from "@/components/ui/textarea"
import { useHubQuery } from "@/data/use-hub-query"
import type { ProposalWakeKind } from "@/gen"
import { useT } from "@/i18n"
import { ago, date } from "@/i18n/format"
import { toast } from "@/store"
import { Empty, go, Loading, Tags } from "@/ui"
import { capabilityLabel, externalLinkProps, formatProposalAge, isOwnerTodoTarget, safeHref, sourceLabel, statusLabel, wakeLabel } from "./shared"

const WAKE_KINDS: ProposalWakeKind[] = [
  "none",
  "date",
  "calendar_day",
  "person_reply",
  "doc_change",
  "item_done",
  "mention_again",
]

const PROPOSAL_EVENTS = ["proposal", "item"] as const

function dateInputValue(ts: number | null): string {
  if (!ts) return ""
  const d = new Date(ts)
  if (Number.isNaN(d.getTime())) return ""
  const yyyy = d.getFullYear()
  const mm = String(d.getMonth() + 1).padStart(2, "0")
  const dd = String(d.getDate()).padStart(2, "0")
  return `${yyyy}-${mm}-${dd}`
}

export function ProposalDetailDrawer({
  proposalId,
  mergeCandidates,
  onClose,
  onChanged,
}: {
  proposalId: string | null
  mergeCandidates: ProposalView[]
  onClose: () => void
  onChanged: () => Promise<void> | void
}) {
  const t = useT()
  const q = useHubQuery<ProposalDetailResponse | null>(
    ["proposal-detail", proposalId ?? "none"],
    (signal) => (proposalId ? proposalsApi.detail(proposalId, signal) : Promise.resolve(null)),
    { enabled: !!proposalId, events: PROPOSAL_EVENTS },
  )
  const p = q.data?.proposal ?? null

  const [busy, setBusy] = useState(false)
  const [dismissOpen, setDismissOpen] = useState(false)
  const [dismissReason, setDismissReason] = useState("")
  const [mergeOpen, setMergeOpen] = useState(false)
  const [mergeTargetId, setMergeTargetId] = useState("")
  const [mergeReason, setMergeReason] = useState("")
  const [wakeKind, setWakeKind] = useState<ProposalWakeKind>("none")
  const [wakeDate, setWakeDate] = useState("")
  const [wakeLabelInput, setWakeLabelInput] = useState("")

  useEffect(() => {
    if (!p) return
    setWakeKind(p.wake_kind)
    setWakeDate(dateInputValue(p.wake_at))
    setWakeLabelInput(p.wake_condition_label)
  }, [p?.id, p?.updated_at, p?.wake_at, p?.wake_condition_label, p?.wake_kind])

  const mergeOptions: SelectOption[] = useMemo(
    () =>
      mergeCandidates
        .filter((cand) => cand.id !== proposalId && (cand.status === "resting" || cand.status === "observing"))
        .map((cand) => ({
          value: cand.id,
          label: `${cand.code} · ${cand.title}`,
        })),
    [mergeCandidates, proposalId],
  )

  useEffect(() => {
    if (mergeOpen && !mergeTargetId && mergeOptions.length > 0) {
      setMergeTargetId(mergeOptions[0].value)
    }
  }, [mergeOpen, mergeOptions, mergeTargetId])

  const wakeOptions: SelectOption[] = useMemo(
    () => WAKE_KINDS.map((kind) => ({ value: kind, label: wakeLabel(kind, t) })),
    [t],
  )

  const handleAction = async (fn: () => Promise<unknown>, successToast?: string) => {
    setBusy(true)
    try {
      await fn()
      if (successToast) toast(successToast)
      await Promise.all([q.reload(), Promise.resolve(onChanged())])
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setBusy(false)
    }
  }

  const handleStart = async () => {
    if (!p) return
    const ownerTodo = p.capability_kind === "owner_only"
    setBusy(true)
    try {
      const res = await proposalsApi.start(p.id, { owner_todo: ownerTodo })
      toast(ownerTodo ? t("proposals:drawer.startedTodoToast") : t("proposals:drawer.startedToast"))
      await Promise.all([q.reload(), Promise.resolve(onChanged())])
      onClose()
      if (ownerTodo) go("#/todos")
      else go(`#/items/${res.item_id}`)
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setBusy(false)
    }
  }

  const handleDismiss = async () => {
    if (!p || !dismissReason.trim()) return
    await handleAction(async () => {
      await proposalsApi.dismiss(p.id, { reason: dismissReason.trim() })
      setDismissOpen(false)
      setDismissReason("")
    }, t("proposals:drawer.dismissedToast"))
  }

  const handleMerge = async () => {
    if (!p || !mergeTargetId) return
    await handleAction(async () => {
      await proposalsApi.merge(p.id, {
        target_proposal_id: mergeTargetId,
        reason: mergeReason.trim(),
      })
      setMergeOpen(false)
      setMergeReason("")
      onClose()
    }, t("proposals:drawer.mergedToast"))
  }

  const handleSaveWake = async () => {
    if (!p) return
    const wakeAtMs = wakeDate ? new Date(`${wakeDate}T09:00:00`).getTime() : null
    await handleAction(
      () =>
        proposalsApi.patch(p.id, {
          wake_kind: wakeKind,
          wake_at: Number.isFinite(wakeAtMs) ? wakeAtMs : null,
          wake_condition_label: wakeLabelInput.trim() || null,
        }),
      t("common:state.saved"),
    )
  }

  const sourceUrl = safeHref(p?.source_link)

  return (
    <>
      <Sheet open={!!proposalId} onOpenChange={(open) => { if (!open) onClose() }}>
        <SheetContent
          side="right"
          className="flex w-full flex-col gap-5 overflow-y-auto p-6 sm:max-w-xl"
          data-proposal-drawer={proposalId ?? ""}
        >
          {q.loading && !p && <Loading />}
          {q.error && !p && (
            <Empty compact title={t("proposals:page.loadFailed", { error: q.error.message })} />
          )}
          {p && (
            <>
              <SheetHeader className="gap-1.5 border-b border-border/60 pb-4 pr-8">
                <div className="flex flex-wrap items-center gap-2 type-footnote text-muted-foreground">
                  <span className="font-mono tabular-nums">{p.code}</span>
                  <span aria-hidden>·</span>
                  <span>{statusLabel(p.status, t)}</span>
                  <span aria-hidden>·</span>
                  <span>{sourceLabel(p.source_kind, t)}</span>
                  <span aria-hidden>·</span>
                  <span>{formatProposalAge(p.created_at, t)}</span>
                </div>
                <SheetTitle className="type-title3 text-foreground">{p.title}</SheetTitle>
                <SheetDescription>
                  {[capabilityLabel(p.capability_kind, t), p.capability_hint].filter(Boolean).join(" · ")}
                </SheetDescription>
                {p.tags.length > 0 && (
                  <div className="pt-1">
                    <Tags ids={p.tags} />
                  </div>
                )}
              </SheetHeader>

              <div className="flex flex-col gap-5 text-sm">
                {(p.source_quote || sourceUrl) && (
                  <section className="flex flex-col gap-2">
                    <h3 className="type-footnote font-medium text-muted-foreground">
                      {t("proposals:drawer.sectionSource")}
                    </h3>
                    {p.source_quote && (
                      <blockquote className="rounded-lg border border-border/60 bg-muted/30 px-3 py-2.5 text-sm leading-6 text-foreground">
                        {p.source_quote}
                      </blockquote>
                    )}
                    {sourceUrl && (
                      <div>
                        <a
                          href={sourceUrl}
                          {...externalLinkProps(sourceUrl)}
                          className="inline-flex items-center gap-1 type-footnote text-blue hover:underline"
                        >
                          <span>{t("proposals:drawer.openSource")}</span>
                          <ExternalLinkIcon className="size-3.5" />
                        </a>
                      </div>
                    )}
                  </section>
                )}

                {(p.conclusion || p.known_context || p.link_reason) && (
                  <section className="flex flex-col gap-2">
                    <h3 className="type-footnote font-medium text-muted-foreground">
                      {t("proposals:drawer.sectionContext")}
                    </h3>
                    {p.conclusion && <p className="leading-6 text-foreground">{p.conclusion}</p>}
                    {p.known_context && <p className="leading-6 text-muted-foreground">{p.known_context}</p>}
                    {p.link_reason && <p className="type-footnote text-tertiary">{p.link_reason}</p>}
                  </section>
                )}

                {(p.options.length > 0 || p.recommendation) && (
                  <section className="flex flex-col gap-2.5">
                    <h3 className="type-footnote font-medium text-muted-foreground">
                      {t("proposals:drawer.sectionOptions")}
                    </h3>
                    {p.recommendation && (
                      <p className="rounded-lg border border-border/60 bg-muted/20 px-3 py-2 text-sm text-foreground">
                        {p.recommendation}
                      </p>
                    )}
                    <div className="flex flex-col gap-2">
                      {p.options.map((opt) => (
                        <button
                          key={opt.id}
                          type="button"
                          disabled={busy}
                          data-proposal-option={opt.id}
                          onClick={() =>
                            void handleAction(() => proposalsApi.chooseOption(p.id, { option_id: opt.id }))
                          }
                          className={`flex flex-col gap-1 rounded-lg border px-3 py-2.5 text-left transition-colors ${
                            opt.chosen
                              ? "border-foreground/40 bg-muted/45"
                              : "border-border/60 hover:bg-muted/25"
                          }`}
                        >
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-medium text-foreground">{opt.title}</span>
                            {opt.recommended && (
                              <span className="rounded bg-muted px-1.5 py-0.5 type-footnote text-muted-foreground">
                                {t("proposals:drawer.recommendedTag")}
                              </span>
                            )}
                            {opt.chosen && (
                              <span className="inline-flex items-center gap-1 rounded bg-foreground px-1.5 py-0.5 type-footnote text-background">
                                <CheckIcon className="size-3" />
                                {t("proposals:drawer.chosenTag")}
                              </span>
                            )}
                          </div>
                          {opt.summary && <p className="type-footnote text-muted-foreground">{opt.summary}</p>}
                          {opt.pros.length > 0 && (
                            <p className="type-footnote text-muted-foreground">
                              {t("proposals:drawer.optionPros", { list: opt.pros.join(" · ") })}
                            </p>
                          )}
                          {opt.cons.length > 0 && (
                            <p className="type-footnote text-tertiary">
                              {t("proposals:drawer.optionCons", { list: opt.cons.join(" · ") })}
                            </p>
                          )}
                        </button>
                      ))}
                    </div>
                  </section>
                )}

                {p.why_parked && (
                  <section className="flex flex-col gap-1.5">
                    <h3 className="type-footnote font-medium text-muted-foreground">
                      {t("proposals:drawer.sectionWhy")}
                    </h3>
                    <p className="leading-6 text-foreground">{p.why_parked}</p>
                  </section>
                )}

                <section className="flex flex-col gap-2">
                  <h3 className="type-footnote font-medium text-muted-foreground">
                    {t("proposals:drawer.sectionWake")}
                  </h3>
                  <div className="grid gap-2 sm:grid-cols-2">
                    <Select
                      value={wakeKind}
                      options={wakeOptions}
                      onChange={(value) => setWakeKind(value as ProposalWakeKind)}
                      size="sm"
                    />
                    {(wakeKind === "date" || wakeKind === "calendar_day") ? (
                      <Input
                        type="date"
                        value={wakeDate}
                        onChange={(e) => setWakeDate(e.target.value)}
                      />
                    ) : (
                      <Input
                        value={wakeLabelInput}
                        onChange={(e) => setWakeLabelInput(e.target.value)}
                        placeholder={wakeLabel(wakeKind, t)}
                      />
                    )}
                  </div>
                  <div className="flex items-center justify-between gap-2 type-footnote text-muted-foreground">
                    <span>
                      {p.wake_at ? date(p.wake_at) : wakeLabel(p.wake_kind, t)}
                      {p.snooze_until ? ` · ${date(p.snooze_until)}` : ""}
                    </span>
                    <Button size="sm" variant="ghost" disabled={busy} onClick={() => void handleSaveWake()}>
                      {t("common:action.save")}
                    </Button>
                  </div>
                </section>

                <section className="flex flex-col gap-2">
                  <h3 className="type-footnote font-medium text-muted-foreground">
                    {t("proposals:drawer.sectionLinks")}
                  </h3>
                  <div className="flex flex-wrap gap-x-4 gap-y-1.5 type-footnote text-muted-foreground">
                    <span>{t("proposals:drawer.proposer", { name: p.proposer_name || t("proposals:row.proposerUnknown") })}</span>
                    {p.beneficiary_name && (
                      <span>{t("proposals:drawer.beneficiary", { name: p.beneficiary_name })}</span>
                    )}
                    {p.owner_name && (
                      <span>{t("proposals:drawer.owner", { name: p.owner_name })}</span>
                    )}
                    {p.project_name && (
                      <span>{t("proposals:drawer.project", { name: p.project_name })}</span>
                    )}
                  </div>
                  {p.started_item_id && (
                    <div>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => {
                          onClose()
                          if (isOwnerTodoTarget(p)) go("#/todos")
                          else go(`#/items/${p.started_item_id}`)
                        }}
                      >
                        <ArrowUpRightIcon className="size-3.5" />
                        <span>
                          {isOwnerTodoTarget(p)
                            ? t("proposals:drawer.openTodo")
                            : `${t("proposals:drawer.openItem")} · ${p.started_item_id}`}
                        </span>
                      </Button>
                    </div>
                  )}
                  {(q.data?.external_links?.length ?? 0) > 0 && (
                    <div className="flex flex-col gap-1">
                      {q.data!.external_links.map((ext) => {
                        const href = safeHref(ext.external_url)
                        return (
                          <div key={ext.id} className="flex items-center gap-2 type-footnote text-muted-foreground">
                            <span className="font-mono">{ext.provider}</span>
                            <span>#{ext.external_id}</span>
                            <span>· {ext.remote_state}</span>
                            {href && (
                              <a
                                href={href}
                                target="_blank"
                                rel="noopener noreferrer"
                                className="inline-flex items-center gap-1 text-blue hover:underline"
                              >
                                <ExternalLinkIcon className="size-3" />
                              </a>
                            )}
                          </div>
                        )
                      })}
                    </div>
                  )}
                  {(q.data?.related_proposals?.length ?? 0) > 0 && (
                    <div className="flex flex-wrap gap-1.5 pt-1">
                      {q.data!.related_proposals.map((rel) => (
                        <button
                          key={rel.id}
                          type="button"
                          onClick={() => go(`#/proposals/${rel.id}`)}
                          className="rounded-md border border-border/60 px-2 py-1 type-footnote text-muted-foreground hover:text-foreground"
                        >
                          {rel.code} · {rel.title}
                        </button>
                      ))}
                    </div>
                  )}
                </section>

                {(q.data?.mentions?.length ?? 0) > 0 && (
                  <section className="flex flex-col gap-2">
                    <h3 className="type-footnote font-medium text-muted-foreground">
                      {t("proposals:drawer.sectionMentions", { count: p.occurrences })}
                    </h3>
                    <ul className="flex flex-col gap-2">
                      {q.data!.mentions.map((mention) => {
                        const mentionHref = safeHref(mention.source_link)
                        return (
                          <li key={mention.id} className="rounded-lg border border-border/50 px-3 py-2 type-footnote">
                            <div className="flex items-center justify-between gap-2 text-muted-foreground">
                              <span>{sourceLabel(mention.source_kind, t)} · {mention.actor_name || t("proposals:row.proposerUnknown")}</span>
                              <span>{ago(mention.mentioned_at)}</span>
                            </div>
                            {mention.source_quote && <p className="mt-1 text-foreground">{mention.source_quote}</p>}
                            {mention.note && <p className="mt-0.5 text-muted-foreground">{mention.note}</p>}
                            {mentionHref && (
                              <a
                                href={mentionHref}
                                {...externalLinkProps(mentionHref)}
                                className="mt-1 inline-flex items-center gap-1 text-blue hover:underline"
                              >
                                <span>{t("proposals:drawer.openSource")}</span>
                              </a>
                            )}
                          </li>
                        )
                      })}
                    </ul>
                  </section>
                )}

                {p.dismiss_reason && (
                  <p className="rounded-lg border border-border/60 bg-muted/20 px-3 py-2 type-footnote text-muted-foreground">
                    {p.dismiss_reason}
                  </p>
                )}
              </div>

              <div className="mt-auto flex flex-wrap items-center gap-2 border-t border-border/60 pt-4">
                {(p.status === "resting" || p.status === "observing") && (
                  <>
                    <Button
                      size="sm"
                      disabled={busy}
                      data-proposal-start
                      onClick={() => void handleStart()}
                    >
                      <PlayIcon className="size-3.5" />
                      <span>
                        {p.capability_kind === "owner_only"
                          ? t("proposals:drawer.startTodoAction")
                          : t("proposals:drawer.startAction")}
                      </span>
                    </Button>
                    <Button
                      size="sm"
                      variant="outline"
                      disabled={busy}
                      data-proposal-snooze
                      onClick={() => void handleAction(() => proposalsApi.snooze(p.id, {}), t("proposals:drawer.snoozedToast"))}
                    >
                      <PauseIcon className="size-3.5" />
                      <span>{t("proposals:drawer.snoozeAction")}</span>
                    </Button>
                    {mergeOptions.length > 0 && (
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={busy}
                        data-proposal-merge
                        onClick={() => setMergeOpen(true)}
                      >
                        <GitMergeIcon className="size-3.5" />
                        <span>{t("proposals:drawer.mergeAction")}</span>
                      </Button>
                    )}
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      data-proposal-dismiss
                      onClick={() => setDismissOpen(true)}
                      className="ml-auto text-muted-foreground"
                    >
                      <XCircleIcon className="size-3.5" />
                      <span>{t("proposals:drawer.dismissAction")}</span>
                    </Button>
                  </>
                )}
                {(p.status === "dismissed" || p.status === "archived") && (
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busy}
                    data-proposal-restore
                    onClick={() => void handleAction(() => proposalsApi.restore(p.id), t("proposals:drawer.restoredToast"))}
                  >
                    <RotateCcwIcon className="size-3.5" />
                    <span>{t("proposals:drawer.restoreAction")}</span>
                  </Button>
                )}
                <Button size="sm" variant="ghost" onClick={onClose} className="sr-only">
                  {t("proposals:drawer.close")}
                </Button>
              </div>
            </>
          )}
        </SheetContent>
      </Sheet>

      <Dialog
        open={dismissOpen}
        onOpenChange={setDismissOpen}
        title={t("proposals:drawer.dismissTitle")}
        description={t("proposals:drawer.dismissDesc")}
        data-proposal-dismiss-dialog
        footer={(
          <>
            <Button size="sm" variant="ghost" onClick={() => setDismissOpen(false)}>
              {t("common:action.cancel")}
            </Button>
            <Button
              size="sm"
              disabled={busy || !dismissReason.trim()}
              data-proposal-dismiss-confirm
              onClick={() => void handleDismiss()}
            >
              {t("proposals:drawer.dismissConfirm")}
            </Button>
          </>
        )}
      >
        <Textarea
          value={dismissReason}
          onChange={(e) => setDismissReason(e.target.value)}
          placeholder={t("proposals:drawer.dismissPlaceholder")}
          className="min-h-20"
          data-proposal-dismiss-reason
        />
      </Dialog>

      <Dialog
        open={mergeOpen}
        onOpenChange={setMergeOpen}
        title={t("proposals:drawer.mergeTitle")}
        description={t("proposals:drawer.mergeDesc")}
        data-proposal-merge-dialog
        footer={(
          <>
            <Button size="sm" variant="ghost" onClick={() => setMergeOpen(false)}>
              {t("common:action.cancel")}
            </Button>
            <Button
              size="sm"
              disabled={busy || !mergeTargetId}
              data-proposal-merge-confirm
              onClick={() => void handleMerge()}
            >
              {t("proposals:drawer.mergeConfirm")}
            </Button>
          </>
        )}
      >
        <div className="flex flex-col gap-3">
          <Select
            label={t("proposals:drawer.mergeTargetLabel")}
            options={mergeOptions}
            value={mergeTargetId}
            onChange={(value) => setMergeTargetId(value)}
          />
          <Input
            value={mergeReason}
            onChange={(e) => setMergeReason(e.target.value)}
            placeholder={t("proposals:drawer.mergeReasonPlaceholder")}
          />
        </div>
      </Dialog>
    </>
  )
}
