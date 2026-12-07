import type { DecisionPrompt } from "@/gen"
import { useT } from "@/i18n"
import { projectNodeAccessReasonText } from "@/i18n/decision"
import { botName } from "@/store"
import { Pill } from "@/ui"
import { AlertTriangleIcon } from "lucide-react"

export type ProjectNodeBindingProposalPrompt = Extract<DecisionPrompt, { code: "project_node_binding_proposal" }>
export type ProjectNodeAccessAlertPrompt = Extract<DecisionPrompt, { code: "project_node_access_alert" }>

function formatProposer(proposedBy: string): string {
  const trimmed = proposedBy.trim()
  if (trimmed.startsWith("bot:")) return botName(trimmed.slice(4))
  return trimmed
}

/** Structured body showing target mode, directory path, rationale, and prior check error for a binding proposal. */
export function ProjectNodeBindingProposalDetail({ prompt }: { prompt: ProjectNodeBindingProposalPrompt }) {
  const t = useT()
  const modeLabel = prompt.mode === "directory"
    ? t("views:decision.projectNodeDetail.modeDirectory")
    : t("views:decision.projectNodeDetail.modeRemoteGit")
  const pathText = prompt.path?.trim() || (prompt.mode === "remote_git" ? t("views:decision.projectNodeDetail.remoteUrlHint") : null)
  const reasonText = prompt.reason?.trim()
  const proposer = prompt.proposed_by?.trim()

  return (
    <div className="flex min-w-0 flex-col gap-2 rounded-md border border-border/60 bg-muted/30 px-2.5 py-2 type-footnote" data-project-node-binding-proposal>
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-muted-foreground">
        <span className="shrink-0">{t("views:decision.projectNodeDetail.modeLabel")}</span>
        <Pill tone="neutral" data-binding-mode={prompt.mode}>{modeLabel}</Pill>
        {proposer && (
          <span className="min-w-0 truncate" data-binding-proposed-by>
            {t("views:decision.projectNodeDetail.proposedByLabel")}: {formatProposer(proposer)}
          </span>
        )}
      </div>
      {pathText && (
        <div className="flex flex-col gap-0.5">
          <span className="text-muted-foreground">{t("views:decision.projectNodeDetail.pathLabel")}</span>
          <div className="min-w-0 break-all font-mono text-foreground/90" data-binding-path>{pathText}</div>
        </div>
      )}
      {reasonText && (
        <div className="flex flex-col gap-0.5">
          <span className="text-muted-foreground">{t("views:decision.projectNodeDetail.reasonLabel")}</span>
          <div className="min-w-0 break-words text-foreground/90" data-binding-reason>{reasonText}</div>
        </div>
      )}
      {prompt.last_error && (
        <div role="alert" className="flex items-start gap-1.5 text-destructive" data-binding-last-error>
          <AlertTriangleIcon className="mt-0.5 size-3.5 shrink-0" aria-hidden />
          <span className="min-w-0 break-words">
            {t("views:decision.projectNodeDetail.lastErrorLabel")}: {projectNodeAccessReasonText(prompt.last_error)}
          </span>
        </div>
      )}
    </div>
  )
}

/** Structured body showing access mode, bound directory path (when present), and human-readable failure reason for an access alert. */
export function ProjectNodeAccessAlertDetail({ prompt }: { prompt: ProjectNodeAccessAlertPrompt }) {
  const t = useT()
  const modeLabel = prompt.mode === "directory"
    ? t("views:decision.projectNodeDetail.modeDirectory")
    : t("views:decision.projectNodeDetail.modeRemoteGit")
  const pathText = prompt.path?.trim()

  return (
    <div className="flex min-w-0 flex-col gap-2 rounded-md border border-border/60 bg-muted/30 px-2.5 py-2 type-footnote" data-project-node-access-alert>
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-muted-foreground">
        <span className="shrink-0">{t("views:decision.projectNodeDetail.modeLabel")}</span>
        <Pill tone="neutral" data-alert-mode={prompt.mode}>{modeLabel}</Pill>
      </div>
      {pathText && (
        <div className="flex flex-col gap-0.5">
          <span className="text-muted-foreground">{t("views:decision.projectNodeDetail.pathLabel")}</span>
          <div className="min-w-0 break-all font-mono text-foreground/90" data-alert-path>{pathText}</div>
        </div>
      )}
      <div className="flex flex-col gap-0.5">
        <span className="text-muted-foreground">{t("views:decision.projectNodeDetail.issueLabel")}</span>
        <div className="min-w-0 break-words text-foreground/90" data-alert-reason>{projectNodeAccessReasonText(prompt.reason)}</div>
      </div>
    </div>
  )
}
