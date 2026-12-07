/* Grounded evidence & revision-history popover rendered on every line of the private profile (#1208). */
import { useState } from "react"
import { HistoryIcon, InfoIcon, RotateCcwIcon } from "lucide-react"
import { Badge } from "@/components/affect/badge-clean"
import { Popover } from "@/components/affect/popover-clean"
import { Button } from "@/components/ui/button"
import { useT } from "@/i18n"
import { monthDayShort, monthDayTime } from "@/i18n/format"
import type { ProfileFactOrigin, ProfileRevisionItem, ProfileSynthesizedLine } from "@/api/profile"
import { classifyLineVisual, PROFILE_ONLINE_HOURS_MIN_DAYS_FALLBACK, truncateExcerpt } from "@/profile/format"
import { cn } from "cn"

export type EvidenceSource =
  | {
      kind: "deterministic"
      field: string
      origin: ProfileFactOrigin | null
      overridden: boolean
      sourceLabel: string | null
      directoryValue?: string | null
      updatedAt: number | null
    }
  | {
      kind: "computed"
      field: "online_hours" | "languages"
      overridden: boolean
      sampleDays: number
      windowDays: number
      minActiveDays?: number
      computedAt: number | null
    }
  | {
      kind: "synthesized"
      line: ProfileSynthesizedLine
      canEditMemory: boolean
      onRevert: (revisionId: string) => Promise<void>
    }
  | {
      kind: "derived"
      field: "focus" | "results"
      windowDays: number
      computedAt: number | null
    }
  | {
      kind: "owner_written"
      field: "help_with" | "interests"
    }

function revisionStatusLabel(t: ReturnType<typeof useT>, status: string): { label: string; tone: "success" | "warning" | "neutral" } {
  switch (status) {
    case "applied":
      return { label: t("manage:profile.revStatusApplied"), tone: "success" }
    case "proposed":
      return { label: t("manage:profile.revStatusProposed"), tone: "warning" }
    case "dismissed":
      return { label: t("manage:profile.revStatusDismissed"), tone: "neutral" }
    case "reverted":
      return { label: t("manage:profile.revStatusReverted"), tone: "neutral" }
    default:
      return { label: status, tone: "neutral" }
  }
}

function sourceKindLabel(t: ReturnType<typeof useT>, kind: string): string {
  switch (kind) {
    case "chat":
    case "steve_chat":
      return t("manage:profile.evidenceSourceKindChat")
    case "item":
      return t("manage:profile.evidenceSourceKindItem")
    case "mail":
    case "mail_connection":
      return t("manage:profile.evidenceSourceKindMail")
    case "space":
    case "channel_space":
      return t("manage:profile.evidenceSourceKindSpace")
    case "tool":
      return t("manage:profile.evidenceSourceKindTool")
    case "digest":
      return t("manage:profile.evidenceSourceKindDigest")
    case "profile_ui":
      return t("manage:profile.evidenceSourceKindProfileUi")
    case "owner_file":
      return t("manage:profile.evidenceSourceKindOwnerFile")
    default:
      return kind
  }
}

function revisionOpLabel(t: ReturnType<typeof useT>, op: string): string {
  switch (op) {
    case "add":
      return t("manage:profile.revOpAdd")
    case "update":
      return t("manage:profile.revOpUpdate")
    case "delete":
      return t("manage:profile.revOpDelete")
    case "overview_refresh":
    case "synth":
      return t("manage:profile.revOpOverviewRefresh")
    case "propose":
      return t("manage:profile.revOpPropose")
    default:
      return op
  }
}

function revisionActorLabel(t: ReturnType<typeof useT>, actor: string): string {
  switch (actor) {
    case "steve":
      return "Steve"
    case "synthesis":
      return t("manage:profile.revActorSynthesis")
    case "owner":
      return t("manage:profile.revActorOwner")
    case "digest":
      return t("manage:profile.evidenceSourceKindDigest")
    case "tool":
      return t("manage:profile.evidenceSourceKindTool")
    default:
      return t("manage:profile.revActorOwner")
  }
}

function revisionReasonLabel(t: ReturnType<typeof useT>, reason: string): string {
  switch (reason) {
    case "owner_edited_via_api":
      return t("manage:profile.revReasonOwnerEdited")
    case "owner_deleted_via_api":
      return t("manage:profile.revReasonOwnerDeleted")
    case "migrate_split_rules_prefs":
      return t("manage:profile.revReasonSplitMigrate")
    case "owner_profile_write":
      return t("manage:profile.evidenceSourceKindProfileUi")
    default:
      return reason
  }
}

export function ProfileEvidencePopover({
  triggerId,
  source,
  busy = false,
  className,
}: {
  triggerId: string
  source: EvidenceSource
  busy?: boolean
  className?: string
}) {
  const t = useT()
  const [open, setOpen] = useState(false)
  const [revertingId, setRevertingId] = useState<string | null>(null)

  const handleRevert = async (rev: ProfileRevisionItem) => {
    if (source.kind !== "synthesized" || revertingId || busy) return
    setRevertingId(rev.id)
    try {
      await source.onRevert(rev.id)
    } finally {
      setRevertingId(null)
    }
  }

  let triggerLabel: string
  if (source.kind === "synthesized") {
    const { evidence_count: count, last_evidence_at: lastAt } = source.line
    triggerLabel =
      count > 0 && lastAt != null
        ? t("manage:profile.evidenceBtn", { count, date: monthDayShort(lastAt) })
        : t("manage:profile.evidenceBtnEmpty")
  } else {
    triggerLabel = t("manage:profile.evidenceDetailsBtn")
  }

  return (
    <span className={cn("relative inline-flex shrink-0 items-center", className)}>
      <Button
        type="button"
        size="xs"
        variant="ghost"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
        className="text-muted-foreground hover:text-foreground"
        data-profile-evidence={triggerId}
      >
        <InfoIcon className="size-3" aria-hidden />
        <span>{triggerLabel}</span>
      </Button>

      <Popover
        open={open}
        onClose={() => setOpen(false)}
        title={t("manage:profile.evidenceTitle")}
        width={340}
        side="bottom"
        align="end"
        data-profile-evidence-popover={triggerId}
      >
        <div className="flex flex-col gap-3 text-left type-footnote">
          {source.kind === "deterministic" && (
            <div className="flex flex-col gap-1.5">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge size="sm" tone={source.overridden ? "success" : "neutral"}>
                  {source.overridden ? t("manage:profile.classOwnerOverride") : t("manage:profile.classDeterministic")}
                </Badge>
              </div>
              <p className="text-foreground">
                {source.origin === "owner_explicit"
                  ? t("manage:profile.evidenceOriginOverride")
                  : source.origin === "directory_sync"
                    ? t("manage:profile.evidenceOriginDirSync")
                    : t("manage:profile.evidenceOriginManual")}
              </p>
              {source.field === "timezone" && (
                <p className="text-muted-foreground">{t("manage:profile.evidenceTimezoneExplain")}</p>
              )}
              {source.sourceLabel && <p className="text-muted-foreground">{source.sourceLabel}</p>}
              {source.overridden && source.directoryValue && (
                <p className="text-muted-foreground">
                  {t("manage:profile.evidenceDirOriginal", { value: source.directoryValue })}
                </p>
              )}
              {source.updatedAt != null && (
                <p className="text-tertiary">
                  {t("manage:profile.evidenceUpdatedAt", { date: monthDayTime(source.updatedAt) })}
                </p>
              )}
            </div>
          )}

          {source.kind === "computed" && (
            <div className="flex flex-col gap-1.5">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge size="sm" tone={source.overridden ? "success" : "info"}>
                  {source.overridden ? t("manage:profile.classOwnerOverride") : t("manage:profile.classComputed")}
                </Badge>
              </div>
              <p className="text-foreground">
                {source.overridden ? t("manage:profile.evidenceOriginOverride") : t("manage:profile.evidenceOriginComputed")}
              </p>
              <p className="text-muted-foreground">
                {source.field === "online_hours"
                  ? t("manage:profile.evidenceOnlineHoursExplain")
                  : t("manage:profile.evidenceLanguagesExplain")}
              </p>
              <p className="text-muted-foreground">
                {t("manage:profile.evidenceSampleDays", { count: source.sampleDays, window: source.windowDays })}
              </p>
              {source.field === "online_hours" && (
                <p className="text-muted-foreground">
                  {t("manage:profile.evidenceMinDays", {
                    min: source.minActiveDays ?? PROFILE_ONLINE_HOURS_MIN_DAYS_FALLBACK,
                  })}
                </p>
              )}
              {source.computedAt != null && (
                <p className="text-tertiary">
                  {t("manage:profile.evidenceComputedAt", { date: monthDayTime(source.computedAt) })}
                </p>
              )}
            </div>
          )}

          {source.kind === "derived" && (
            <div className="flex flex-col gap-1.5">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge size="sm" tone="neutral">
                  {t("manage:profile.classDerived")}
                </Badge>
              </div>
              <p className="text-foreground">{t("manage:profile.evidenceOriginDerived")}</p>
              <p className="text-muted-foreground">
                {source.field === "focus"
                  ? t("manage:profile.evidenceFocusExplain", { days: source.windowDays })
                  : t("manage:profile.evidenceResultsExplain", { days: source.windowDays })}
              </p>
              {source.computedAt != null && (
                <p className="text-tertiary">
                  {t("manage:profile.evidenceComputedAt", { date: monthDayTime(source.computedAt) })}
                </p>
              )}
            </div>
          )}

          {source.kind === "owner_written" && (
            <div className="flex flex-col gap-1.5">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge size="sm" tone="success">
                  {t("manage:profile.classOwnerWritten")}
                </Badge>
              </div>
              <p className="text-foreground">{t("manage:profile.evidenceOriginOwnerWritten")}</p>
              <p className="text-muted-foreground">{t("manage:profile.evidenceOwnerWrittenExplain")}</p>
            </div>
          )}

          {source.kind === "synthesized" && (() => {
            const cls = classifyLineVisual(source.line)
            return (
              <>
                <div className="flex flex-wrap items-center gap-1.5">
                  <Badge size="sm" tone={cls.isOwnerControlled ? "success" : "purple"}>
                    {cls.visualClass === "owner_edited"
                      ? t("manage:profile.classOwnerEdited")
                      : cls.visualClass === "owner_written"
                        ? t("manage:profile.classOwnerWritten")
                        : t("manage:profile.classSynthesized")}
                  </Badge>
                  {cls.pinned && (
                    <Badge size="sm" tone="neutral">
                      {t("manage:profile.statusPinned")}
                    </Badge>
                  )}
                  {cls.provisional && (
                    <Badge size="sm" tone="warning">
                      {t("manage:profile.statusToConfirm")}
                    </Badge>
                  )}
                </div>

                <div className="flex flex-col gap-1.5">
                  <div className="type-label text-muted-foreground">{t("manage:profile.evidenceSourcesHeading")}</div>
                  {source.line.evidence.length === 0 ? (
                    <p className="text-tertiary">{t("manage:profile.evidenceNoItems")}</p>
                  ) : (
                    <ul className="flex flex-col gap-2">
                      {source.line.evidence.map((ev) => (
                        <li key={ev.id} className="rounded-md bg-muted/60 px-2.5 py-2">
                          <div className="flex flex-wrap items-center justify-between gap-1 text-muted-foreground">
                            <span className="font-medium text-foreground">{sourceKindLabel(t, ev.source_kind)}</span>
                            <span>{monthDayShort(ev.observed_at)}</span>
                          </div>
                          <div className="truncate font-mono text-[11px] text-tertiary">{ev.source_ref}</div>
                          {ev.excerpt && (
                            <p className="mt-1 break-words text-foreground/90">{truncateExcerpt(ev.excerpt)}</p>
                          )}
                        </li>
                      ))}
                    </ul>
                  )}
                </div>

                {source.line.recent_revisions.length > 0 && (
                  <div className="flex flex-col gap-1.5 border-t border-border pt-2.5">
                    <div className="flex items-center gap-1 type-label text-muted-foreground">
                      <HistoryIcon className="size-3" aria-hidden />
                      <span>{t("manage:profile.evidenceRevisionsHeading")}</span>
                    </div>
                    <ul className="flex flex-col gap-2">
                      {source.line.recent_revisions.map((rev) => {
                        const st = revisionStatusLabel(t, rev.status)
                        return (
                          <li key={rev.id} className="rounded-md bg-muted/40 px-2.5 py-2">
                            <div className="flex flex-wrap items-center justify-between gap-1.5">
                              <span className="flex items-center gap-1.5">
                                <Badge size="sm" tone={st.tone}>
                                  {st.label}
                                </Badge>
                                <span className="text-muted-foreground">
                                  {revisionOpLabel(t, rev.op)} · {revisionActorLabel(t, rev.actor)}
                                </span>
                              </span>
                              <span className="text-tertiary">{monthDayTime(rev.created_at)}</span>
                            </div>
                            {rev.reason && <p className="mt-1 text-muted-foreground">{revisionReasonLabel(t, rev.reason)}</p>}
                            {rev.after_block && (
                              <p className="mt-1 break-words text-foreground/90">{truncateExcerpt(rev.after_block, 100)}</p>
                            )}
                            {source.canEditMemory && rev.status === "applied" && rev.op === "add" && (
                              <div className="mt-1.5">
                                <Button
                                  type="button"
                                  size="xs"
                                  variant="ghost"
                                  disabled={busy || revertingId !== null}
                                  onClick={() => void handleRevert(rev)}
                                  data-profile-revert={rev.id}
                                >
                                  <RotateCcwIcon className="size-3" aria-hidden />
                                  <span>{t("manage:profile.evidenceRevert")}</span>
                                </Button>
                              </div>
                            )}
                          </li>
                        )
                      })}
                    </ul>
                  </div>
                )}
              </>
            )
          })()}
        </div>
      </Popover>
    </span>
  )
}
