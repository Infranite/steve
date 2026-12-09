import type { CiFailedCheck } from "../gen/CiFailedCheck.ts"
import type { CiFailureProposalData } from "../gen/CiFailureProposalData.ts"
import type { ProjectNodeAccessReason } from "../gen/ProjectNodeAccessReason.ts"
import type { Said } from "../gen/Said.ts"
import i18n from "i18next"
import { t } from "./index.ts"

function fmtAlertBytes(bytes: number): string {
  const kib = 1024, mib = kib * 1024, gib = mib * 1024, tib = gib * 1024
  if (bytes >= tib) return (bytes / tib).toFixed(1).replace(/\.0$/, "") + " TB"
  if (bytes >= gib) return (bytes / gib).toFixed(1).replace(/\.0$/, "") + " GB"
  if (bytes >= mib) return (bytes / mib).toFixed(1).replace(/\.0$/, "") + " MB"
  if (bytes >= kib) return (bytes / kib).toFixed(1).replace(/\.0$/, "") + " KB"
  return `${Math.round(bytes)} B`
}

const CI_HEADLINE_MAX_CHECKS = 3

/**
 * Optional UI translation for declared `AttentionSpec` labels/descriptions; falls back verbatim
 * for third-party plugins. Reads the dictionary directly with `Object.hasOwn` (disabling `.` key
 * path traversal) and scopes type labels/descriptions by `${sourceId}:${id}` so third-party
 * plugins cannot collide with built-in sources.
 */
export function attentionSpecText(
  bucket: "attentionSourceLabels" | "attentionTypeLabels" | "attentionTypeDescs",
  id: string,
  fallback: string,
  sourceId?: string,
): string {
  const lookupKey = bucket === "attentionSourceLabels" ? id : sourceId ? `${sourceId}:${id}` : id
  const langs = [i18n.resolvedLanguage, i18n.language, "en"].filter((x): x is string => Boolean(x))
  for (const lng of langs) {
    const bundle = i18n.getResourceBundle(lng, "manage") as
      | { notify?: Record<string, Record<string, unknown>> }
      | undefined
    const dict = bundle?.notify?.[bucket]
    if (dict && Object.prototype.hasOwnProperty.call(dict, lookupKey)) {
      const value = dict[lookupKey]
      if (typeof value === "string") return value
    }
  }
  return fallback
}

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

const ACCESS_REASON_KEYS = {
  auth_failed: "views:decision.projectNodeAccessReason.auth_failed",
  repo_not_found: "views:decision.projectNodeAccessReason.repo_not_found",
  dir_missing: "views:decision.projectNodeAccessReason.dir_missing",
  outside_roots: "views:decision.projectNodeAccessReason.outside_roots",
  node_exec_disabled: "views:decision.projectNodeAccessReason.node_exec_disabled",
  node_offline: "views:decision.projectNodeAccessReason.node_offline",
  node_unauthorized: "views:decision.projectNodeAccessReason.node_unauthorized",
  git_unavailable: "views:decision.projectNodeAccessReason.git_unavailable",
  network_error: "views:decision.projectNodeAccessReason.network_error",
  timeout: "views:decision.projectNodeAccessReason.timeout",
  remote_missing: "views:decision.projectNodeAccessReason.remote_missing",
  unsupported_node: "views:decision.projectNodeAccessReason.unsupported_node",
  invalid_target: "views:decision.projectNodeAccessReason.invalid_target",
  unknown: "views:decision.projectNodeAccessReason.unknown",
} as const satisfies Record<ProjectNodeAccessReason, string>

export function formatProjectNodeName(nodeId: string, nodeName: string): string {
  if (nodeId === "local") return t("views:decision.projectNodeDetail.localHost")
  return nodeName.trim() || nodeId
}

export function projectNodeAccessReasonText(reason: ProjectNodeAccessReason): string {
  const key = ACCESS_REASON_KEYS[reason] ?? "views:decision.projectNodeAccessReason.unknown"
  return t(key)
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
    case "install_plugin":
      return prompt.version
        ? t("views:decision.installPluginVersion", { store: prompt.store, plugin: prompt.plugin, version: prompt.version })
        : t("views:decision.installPlugin", { store: prompt.store, plugin: prompt.plugin })
    case "ci_failure_proposal": return formatCiFailureHeadline(prompt)
    case "open_github_pull_request": {
      const key = prompt.draft
        ? "views:decision.openGitHubPullRequestDraft"
        : "views:decision.openGitHubPullRequest"
      const head = t(key, { repo: prompt.repo, base: prompt.base, title: prompt.title })
      return prompt.pat_login
        ? head + t("views:decision.openGitHubIssuePat", { login: prompt.pat_login })
        : head
    }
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
    case "disk_low": return t("views:decision.diskLow", {
      volume: prompt.volume || prompt.mount_point,
      free: fmtAlertBytes(prompt.free_bytes),
      reclaimable: fmtAlertBytes(prompt.reclaimable_total_bytes),
    })
    case "unpushed_commits": return t("views:decision.unpushedCommits", {
      branch: prompt.branch,
      count: prompt.unpushed_commits,
      files: prompt.files_changed,
      insertions: prompt.insertions,
      deletions: prompt.deletions,
    })
    case "project_node_access_alert": {
      const node = formatProjectNodeName(prompt.node_id, prompt.node_name)
      const reason = projectNodeAccessReasonText(prompt.reason)
      switch (prompt.reason) {
        case "node_unauthorized":
          return t("views:decision.projectNodeAccessAlertUnauthorized", { project: prompt.project_name, node })
        case "unsupported_node":
          return t("views:decision.projectNodeAccessAlertOutdated", { project: prompt.project_name, node })
        case "timeout":
        case "network_error":
        case "node_offline":
          return t("views:decision.projectNodeAccessAlertTransient", { project: prompt.project_name, node, reason })
        default:
          return t("views:decision.projectNodeAccessAlert", { project: prompt.project_name, node, reason })
      }
    }
    case "project_node_binding_proposal": return t("views:decision.projectNodeBindingProposal", {
      project: prompt.project_name,
      node: formatProjectNodeName(prompt.node_id, prompt.node_name),
    })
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
    case "attention_type_review":
      return t("views:decision.attentionTypeReview", {
        source: attentionSpecText("attentionSourceLabels", prompt.source_id, prompt.source_label),
        type: attentionSpecText("attentionTypeLabels", prompt.candidate_type, prompt.candidate_type_label, prompt.source_id),
        acted: Number(prompt.acted_count),
        total: Number(prompt.total_count),
        days: Number(prompt.window_days),
      })
  }
}
