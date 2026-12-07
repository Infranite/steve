import { useEffect, useRef, useState } from "react"
import { cn } from "cn"
import {
  ANALYSIS_REPORT_UNREADABLE_KEY,
  analysisReportDotStatus,
  analysisReportLabelKey,
  analysisReportShortKey,
  analysisReportTone,
} from "@/analysis-report"
import { gh } from "@/api/github"
import { Button } from "@/components/ui/button"
import type { ItemAnalysisReport } from "@/gen"
import { useT } from "@/i18n"
import { toast } from "@/store"
import { StatusDot } from "@/ui"

const errorMessage = (e: unknown) => (e instanceof Error ? e.message : String(e))

const PILL_TONE: Record<ReturnType<typeof analysisReportTone>, string> = {
  done: "bg-success/10 text-success",
  fail: "bg-destructive/10 text-destructive",
  wait: "bg-attention/12 text-attention",
  run: "bg-blue/10 text-blue",
  neutral: "bg-muted text-muted-foreground",
}

export function AnalysisReportBadge({
  report,
  pill = false,
  compact = false,
  className,
}: {
  report: ItemAnalysisReport
  pill?: boolean
  compact?: boolean
  className?: string
}) {
  const t = useT()
  const tone = analysisReportTone(report.state)
  const label = compact
    ? t(analysisReportShortKey(report.state))
    : t(analysisReportLabelKey(report))
  return (
    <span
      className={cn(
        "inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap type-footnote",
        pill ? cn("h-6 rounded-full px-2.5 font-medium", PILL_TONE[tone]) : "text-muted-foreground",
        className,
      )}
      data-analysis-report-status={report.state}
      title={t(analysisReportLabelKey(report))}
    >
      <StatusDot s={analysisReportDotStatus(report.state)} />
      {label}
    </span>
  )
}

export function AnalysisReportUnreadableBadge({
  pill = false,
  className,
}: {
  pill?: boolean
  className?: string
}) {
  const t = useT()
  return (
    <span
      className={cn(
        "inline-flex shrink-0 items-center gap-1.5 whitespace-nowrap type-footnote",
        pill ? cn("h-6 rounded-full px-2.5 font-medium", PILL_TONE.neutral) : "text-muted-foreground",
        className,
      )}
      data-analysis-report-status="unreadable"
      title={t(ANALYSIS_REPORT_UNREADABLE_KEY)}
    >
      <StatusDot s="idle" />
      {t(ANALYSIS_REPORT_UNREADABLE_KEY)}
    </span>
  )
}

export function AnalysisReportActions({
  itemId,
  report,
  compact = false,
  onPrepared,
  className,
}: {
  itemId: string
  report: ItemAnalysisReport
  compact?: boolean
  onPrepared?: (decisionId: string) => void
  className?: string
}) {
  const t = useT()
  const requesting = useRef(false)
  const [busy, setBusy] = useState(false)
  const [prepared, setPrepared] = useState(false)
  useEffect(() => {
    setPrepared(false)
  }, [itemId])

  const showPrepare = report.state === "available" && !prepared
  const showError = Boolean(report.error)
  const safeUrl = report.url?.startsWith("https://github.com/") ? report.url : null
  if (!showPrepare && !prepared && !showError && !safeUrl) return null

  const prepare = async () => {
    if (requesting.current) return
    requesting.current = true
    setBusy(true)
    try {
      const res = await gh.commentDraft(itemId)
      setPrepared(true)
      toast(t("github:automation.commentDraftPrepared"))
      onPrepared?.(res.id)
    } catch (e) {
      toast(errorMessage(e))
    } finally {
      requesting.current = false
      setBusy(false)
    }
  }

  return (
    <div
      className={cn("flex flex-wrap items-center gap-x-3 gap-y-1.5", compact ? "mt-1.5" : "mt-2", className)}
      data-analysis-report-actions={report.state}
    >
      {showPrepare && (
        <Button
          size="xs"
          variant="outline"
          disabled={busy}
          data-analysis-prepare-comment
          onClick={() => void prepare()}
        >
          {t("github:automation.prepareComment")}
        </Button>
      )}
      {prepared && report.state === "available" && (
        <span className="type-footnote text-attention" data-analysis-report-prepared>
          {t("github:automation.publish.approval")}
        </span>
      )}
      {showError && (
        <span className="break-words type-footnote text-destructive" data-analysis-report-error>
          {report.error}
        </span>
      )}
      {safeUrl && (
        <a
          className="steve-link type-footnote"
          href={safeUrl}
          target="_blank"
          rel="noreferrer"
          data-analysis-report-url
        >
          {t("github:automation.openComment")}
        </a>
      )}
    </div>
  )
}
