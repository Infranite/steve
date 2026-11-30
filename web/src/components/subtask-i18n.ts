import type { useT } from "@/i18n"
import { formatSubtaskUsageItems, type SubtaskUsageFields } from "./subtask-display"

type Translate = ReturnType<typeof useT>

/** Localized origin label for a session-layer subtask using literal i18n keys. */
export function subtaskOriginText(origin: "subagent" | "background_task" | "native_workflow", t: Translate): string {
  switch (origin) {
    case "background_task":
      return t("core:subtask.origin.background_task")
    case "native_workflow":
      return t("core:subtask.origin.native_workflow")
    default:
      return t("core:subtask.origin.subagent")
  }
}

/** Localized status label for a session-layer subtask using literal i18n keys. */
export function subtaskStatusText(
  status: "queued" | "running" | "needs_you" | "done" | "failed" | "cancelled",
  t: Translate,
): string {
  switch (status) {
    case "queued":
      return t("core:subtask.status.queued")
    case "running":
      return t("core:subtask.status.running")
    case "needs_you":
      return t("core:subtask.status.needs_you")
    case "done":
      return t("core:subtask.status.done")
    case "failed":
      return t("core:subtask.status.failed")
    case "cancelled":
      return t("core:subtask.status.cancelled")
  }
}

/** Formats explicitly reported UsageScope::Subtask items using literal i18n keys (returns empty when unreported). */
export function subtaskUsageLines(usage: SubtaskUsageFields | null | undefined, t: Translate): string[] {
  return formatSubtaskUsageItems(usage).map((item) => {
    switch (item.kind) {
      case "inTokens":
        return t("core:subtask.inTokens", { n: item.n })
      case "outTokens":
        return t("core:subtask.outTokens", { n: item.n })
      case "cacheTokens":
        return t("core:subtask.cacheTokens", { n: item.n })
      case "tokens":
        return t("core:subtask.tokens", { n: item.n })
      case "reasoningTokens":
        return t("core:subtask.reasoningTokens", { n: item.n })
      case "cost":
        return item.text
    }
  })
}
