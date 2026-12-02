/* Pure formatter for structured `dispatch` timeline events with friendly Node display names. */
import type { DispatchEvent, DispatchNodeSummary } from "./gen/index.ts"

export type DispatchTimelineT = (key: string, options?: Record<string, unknown>) => string
export type DispatchTimelineNode = Pick<DispatchNodeSummary, "id" | "name">

export function resolveTimelineNodeLabel(
  nodeId: string,
  t: DispatchTimelineT,
  nodes?: readonly DispatchTimelineNode[],
): string {
  if (nodeId === "local") return t("manage:dispatch.local")
  const matched = nodes?.find((n) => n.id === nodeId)?.name.trim()
  return matched || nodeId
}

export function formatDispatchTimelineEvent(
  raw: string,
  t: DispatchTimelineT,
  botLabel: (id: string) => string,
  nodes?: readonly DispatchTimelineNode[],
): string {
  const reasonLabel = (reason: string) =>
    t(`manage:dispatch.reason.${reason}`, { defaultValue: t("manage:dispatch.reason.bind_failed") })
  try {
    const ev = JSON.parse(raw) as DispatchEvent
    switch (ev.code) {
      case "queued":
        return t("manage:dispatch.timeline.queued")
      case "selected": {
        const bot = botLabel(ev.bot)
        if (ev.node) {
          const node = resolveTimelineNodeLabel(ev.node, t, nodes)
          return ev.why
            ? t("manage:dispatch.timeline.selectedOnNodeWhy", { bot, node, why: ev.why })
            : t("manage:dispatch.timeline.selectedOnNode", { bot, node })
        }
        return ev.why
          ? t("manage:dispatch.timeline.selectedWhy", { bot, why: ev.why })
          : t("manage:dispatch.timeline.selected", { bot })
      }
      case "no_candidates":
        return ev.why
          ? t("manage:dispatch.timeline.noCandidatesWhy", { why: ev.why })
          : t("manage:dispatch.timeline.noCandidates")
      case "coordinator_deferred":
        return t("manage:dispatch.timeline.coordinatorDeferred", { bot: botLabel(ev.bot) })
      case "invalid_choice": {
        const bot = botLabel(ev.bot)
        const reason = reasonLabel(ev.reason)
        if (ev.node) {
          const node = resolveTimelineNodeLabel(ev.node, t, nodes)
          return t("manage:dispatch.timeline.invalidChoiceNode", { bot, node, reason })
        }
        return t("manage:dispatch.timeline.invalidChoice", { bot, reason })
      }
      case "failed": {
        const error = t(`manage:dispatch.errors.${ev.error}`, { defaultValue: ev.error })
        return ev.detail
          ? t("manage:dispatch.timeline.failedDetail", { error, detail: ev.detail })
          : t("manage:dispatch.timeline.failed", { error })
      }
      case "retry_assigned":
        return t("manage:dispatch.timeline.retryAssigned", { bot: botLabel(ev.bot) })
      case "retry_queued":
        return t("manage:dispatch.timeline.retryQueued")
    }
  } catch {
    // Fall back to raw text for non-JSON legacy timeline rows.
  }
  return raw
}
