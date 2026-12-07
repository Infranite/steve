import type { CiFailedCheck } from "../gen/CiFailedCheck.ts"
import type { CiFailureProposalData } from "../gen/CiFailureProposalData.ts"
import type { Said } from "../gen/Said.ts"
import { t } from "./index.ts"

const CI_HEADLINE_MAX_CHECKS = 3

function formatCiChecks(failed: ReadonlyArray<CiFailedCheck>): string {
  const names = failed.map((c) => c.name.trim()).filter(Boolean)
  if (names.length === 0) return t("views:decision.ciFailureChecksUnknown")
  const sep = t("views:decision.ciFailureChecksSep")
  if (names.length <= CI_HEADLINE_MAX_CHECKS) return names.join(sep)
  return t("views:decision.ciFailureChecksMore", {
    names: names.slice(0, CI_HEADLINE_MAX_CHECKS).join(sep),
    total: names.length,
  })
}

function formatCiFailureHeadline(prompt: CiFailureProposalData): string {
  const checks = formatCiChecks(prompt.failed)
  const category = t(`views:decision.ciFailureCategory.${prompt.category}`)
  if (prompt.configured_goal?.trim()) {
    if (prompt.target.kind === "pull_request") {
      return t("views:decision.ciFailureProposalPrWithGoal", {
        repo: prompt.repo,
        number: prompt.target.number,
        checks,
        category,
      })
    }
    return t("views:decision.ciFailureProposalBranchWithGoal", {
      repo: prompt.repo,
      branch: prompt.target.name,
      checks,
      category,
    })
  }
  const action = t(`views:decision.ciSuggestedAction.${prompt.suggested_action}`)
  if (prompt.target.kind === "pull_request") {
    return t("views:decision.ciFailureProposalPr", {
      repo: prompt.repo,
      number: prompt.target.number,
      checks,
      category,
      action,
    })
  }
  return t("views:decision.ciFailureProposalBranch", {
    repo: prompt.repo,
    branch: prompt.target.name,
    checks,
    category,
    action,
  })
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
    case "ci_failure_proposal": return formatCiFailureHeadline(prompt)
    case "open_github_issue": {
      const base = t(
        prompt.public_repo ? "views:decision.openGitHubIssuePublic" : "views:decision.openGitHubIssuePrivate",
        { repo: prompt.repo, title: prompt.title },
      )
      const parts = [base]
      if (prompt.labels && prompt.labels.length > 0) {
        parts.push(t("views:decision.openGitHubIssueLabels", { labels: prompt.labels.join(", ") }))
      }
      if (prompt.pat_login) {
        parts.push(t("views:decision.openGitHubIssuePat", { login: prompt.pat_login }))
      }
      if (prompt.disclosure_warning === "leak") {
        parts.push(t("views:decision.openGitHubIssueDisclosureLeak"))
      } else if (prompt.disclosure_warning === "unchecked") {
        parts.push(t("views:decision.openGitHubIssueDisclosureUnchecked"))
      }
      return parts.join("")
    }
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
    case "health_alert": {
      const d = prompt.detail
      switch (d.kind) {
        case "channel_inbound_silent":
          return t("views:decision.healthAlert.title.channelInboundSilent", { name: d.name, hours: d.silent_hours })
        case "channel_disconnected":
          return t("views:decision.healthAlert.title.channelDisconnected", { name: d.name })
        case "channel_outbound_failures":
          return t("views:decision.healthAlert.title.channelOutboundFailures", { name: d.name, count: d.consecutive_failures })
        case "disk_low": {
          const node = d.local ? t("views:decision.healthAlert.localHost") : d.node_name
          const freeGb = (d.free_bytes / (1024 * 1024 * 1024))
          const freeStr = freeGb >= 100 ? freeGb.toFixed(0) : freeGb.toFixed(1)
          return d.below_floor
            ? t("views:decision.healthAlert.title.diskFloor", { node, volume: d.mount_display, freeGb: freeStr })
            : t("views:decision.healthAlert.title.diskLow", { node, volume: d.mount_display, freeGb: freeStr })
        }
        case "node_outdated": {
          const node = d.local ? t("views:decision.healthAlert.localHost") : d.node_name
          return t("views:decision.healthAlert.title.nodeOutdated", {
            node,
            nodeVersion: d.node_version,
            hubVersion: d.hub_version,
          })
        }
        case "node_offline": {
          const node = d.local ? t("views:decision.healthAlert.localHost") : d.node_name
          return t("views:decision.healthAlert.title.nodeOffline", { node, minutes: d.offline_mins })
        }
        case "orphan_resources":
          return d.process_count === 0 && d.launch_agent_count > 0
            ? t("views:decision.healthAlert.title.orphanResourcesAgentsOnly", {
                agents: d.launch_agent_count,
              })
            : t("views:decision.healthAlert.title.orphanResources", {
                processes: d.process_count,
                agents: d.launch_agent_count,
              })
        case "plugin_credential":
          return t("views:decision.healthAlert.title.pluginCredential", { name: d.name })
      }
    }
    case "item_proposal": {
      if (prompt.ci_failure) return formatCiFailureHeadline(prompt.ci_failure)
      return prompt.total_count <= 1
        ? t("views:decision.itemProposalSingle", {
            source: prompt.source_label,
            title: prompt.title,
          })
        : t("views:decision.itemProposalFolded", {
            source: prompt.source_label,
            title: prompt.title,
            count: prompt.total_count,
          })
    }
    case "party_merge":
      return t("views:decision.partyMerge", {
        handle: prompt.handle,
        intoName: prompt.into_name,
      })
  }
}
