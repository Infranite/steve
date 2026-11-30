import type { Said } from "../gen/Said.ts"
import { t } from "./index.ts"

function fmtAlertBytes(bytes: number): string {
  const kib = 1024, mib = kib * 1024, gib = mib * 1024, tib = gib * 1024
  if (bytes >= tib) return (bytes / tib).toFixed(1).replace(/\.0$/, "") + " TB"
  if (bytes >= gib) return (bytes / gib).toFixed(1).replace(/\.0$/, "") + " GB"
  if (bytes >= mib) return (bytes / mib).toFixed(1).replace(/\.0$/, "") + " MB"
  if (bytes >= kib) return (bytes / kib).toFixed(1).replace(/\.0$/, "") + " KB"
  return `${Math.round(bytes)} B`
}

export function decisionText(said: Said): string {
  if (said.kind === "raw") return said.text
  const prompt = said.template
  switch (prompt.code) {
    case "turn_repeated_failure": return t("views:decision.turnRepeatedFailure")
    case "turn_no_progress": {
      const minutes = prompt.minutes ?? 15
      if (prompt.blocker) {
        return t("views:decision.turnNoProgressBlocker", {
          count: minutes,
          kind: t(`views:decision.stallBlockerKind.${prompt.blocker.kind}`),
          label: prompt.blocker.label,
        })
      }
      return prompt.minutes != null
        ? t("views:decision.turnNoProgressMinutes", { count: minutes })
        : t("views:decision.turnNoProgress")
    }
    case "merge_pull_request": return t("views:decision.mergePullRequest", { number: prompt.number, repo: prompt.repo })
    case "no_executor": return t("views:decision.noExecutor", { count: prompt.items.length })
    case "wait_timeout": return t("views:decision.waitTimeout", {
      kind: t(`views:decision.waitKind.${prompt.wait_kind}`),
      subject: prompt.subject,
    })
    case "workflow_script_fault": return t("views:decision.workflowScriptFault", { faultCode: prompt.fault_code })
    case "workflow_non_deterministic_replay": return t("views:decision.workflowNonDeterministicReplay")
    case "workflow_budget_exhausted": return t("views:decision.workflowBudgetExhausted", { scope: prompt.scope, used: prompt.used, limit: prompt.limit })
    case "workflow_review_blocked": return t("views:decision.workflowReviewBlocked", { reason: prompt.reason })
    case "workflow_single_session_override": return t("views:decision.workflowSingleSessionOverride")
    case "disk_low": return t("views:decision.diskLow", {
      volume: prompt.volume || prompt.mount_point,
      free: fmtAlertBytes(prompt.free_bytes),
      reclaimable: fmtAlertBytes(prompt.reclaimable_total_bytes),
    })
  }
}
