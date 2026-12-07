/* Pure presentation helpers for structured GitHub analysis report items.
 * Kept free of React and DOM imports so Node unit tests exercise the exact production mapping. */
import type { AnalysisPublishState, AnalysisReportKind, ItemAnalysisReport } from "./gen/index.ts"
import type { StateKind } from "./item-state.ts"

export type AnalysisReportTone = "done" | "fail" | "wait" | "run" | "neutral"
export type AnalysisReportLabelKey = `views:analysisReport.full.${AnalysisReportKind}.${AnalysisPublishState}`
export type AnalysisReportShortKey = `views:analysisReport.short.${AnalysisPublishState}`

const TONE_MAP: Record<AnalysisPublishState, AnalysisReportTone> = {
  available: "neutral",
  approval: "wait",
  pending: "run",
  running: "run",
  done: "done",
  failed: "fail",
  unknown: "wait",
  declined: "neutral",
  closed: "neutral",
  stale: "neutral",
}

export function analysisReportTone(state: AnalysisPublishState): AnalysisReportTone {
  return TONE_MAP[state]
}

export function analysisReportDotStatus(state: AnalysisPublishState): string {
  switch (analysisReportTone(state)) {
    case "done":
      return "done"
    case "fail":
      return "fail"
    case "wait":
      return "wait"
    case "run":
      return "run"
    case "neutral":
      return "idle"
  }
}

export function analysisReportLabelKey(
  report: Pick<ItemAnalysisReport, "kind" | "state">,
): AnalysisReportLabelKey {
  return `views:analysisReport.full.${report.kind}.${report.state}`
}

export function analysisReportShortKey(state: AnalysisPublishState): AnalysisReportShortKey {
  return `views:analysisReport.short.${state}`
}

export const ANALYSIS_REPORT_UNREADABLE_KEY = "views:analysisReport.unreadable" as const

export type ClosedAnalysisReportDisplay<
  T extends Pick<ItemAnalysisReport, "kind" | "state"> = ItemAnalysisReport,
> =
  | { kind: "report"; report: T }
  | { kind: "unreadable" }

/**
 * Only show structured report status once the item lifecycle itself is completed (`done`) and
 * the Hub classifies the item as an analysis report. When report metadata is missing on such a
 * completed item, return `{ kind: "unreadable" }` instead of falling back to an ordinary completed row.
 */
export function closedAnalysisReportDisplay<T extends Pick<ItemAnalysisReport, "kind" | "state">>(
  stateKind: StateKind,
  isAnalysisReport: boolean,
  report?: T,
): ClosedAnalysisReportDisplay<T> | undefined {
  if (!isClosedAnalysisReport(stateKind, isAnalysisReport)) return undefined
  return report ? { kind: "report", report } : { kind: "unreadable" }
}

export function isClosedAnalysisReport(
  stateKind: StateKind,
  isAnalysisReport: boolean,
): boolean {
  return stateKind === "done" && isAnalysisReport
}

/** Partition closed rows into real completed work vs structured GitHub analysis reports. */
export function partitionDoneAndReports<T>(
  rows: readonly T[],
  isReport: (row: T) => boolean,
): { done: T[]; reports: T[] } {
  const done: T[] = []
  const reports: T[] = []
  for (const row of rows) {
    if (isReport(row)) reports.push(row)
    else done.push(row)
  }
  return { done, reports }
}
