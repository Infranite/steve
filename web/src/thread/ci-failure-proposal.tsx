import type { DecisionPrompt } from "@/gen"
import type { CiFailureProposalData } from "@/gen/CiFailureProposalData"
import { useT } from "@/i18n"
import { formatCiRawPayload, safeCiHttpUrl, SHORT_SHA_LEN } from "@/thread/ci-failure-proposal-model"
import { Pill } from "@/ui"
import { ExternalLinkIcon } from "lucide-react"

export type CiFailureProposalPrompt = Extract<DecisionPrompt, { code: "ci_failure_proposal" }>

/** Structured body for a CI failure proposal card: readable metadata up front,
 *  raw JSON payload tucked inside a collapsed details disclosure. */
export function CiFailureProposalDetail({
  prompt,
  rawPayload,
}: {
  prompt: CiFailureProposalData
  rawPayload?: string
}) {
  const t = useT()
  const link = safeCiHttpUrl(prompt.url)
  const shortSha = prompt.head_sha?.trim().slice(0, SHORT_SHA_LEN)
  const raw = formatCiRawPayload(rawPayload)
  const targetLabel = prompt.target.kind === "pull_request"
    ? t("views:decision.ciFailureDetail.targetPr", { number: prompt.target.number })
    : t("views:decision.ciFailureDetail.targetBranch", { branch: prompt.target.name })
  const prTitle = prompt.target.kind === "pull_request" ? prompt.target.title : undefined
  const configuredGoal = prompt.configured_goal?.trim() || undefined
  const categoryTone = prompt.category === "infrastructure" ? "attention" : "destructive"

  return (
    <div className="flex min-w-0 flex-col gap-2" data-ci-failure-proposal>
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 type-footnote text-muted-foreground" data-ci-failure-target>
        <span className="font-mono text-foreground/90">{prompt.repo}</span>
        <span>·</span>
        <span className="font-medium text-foreground/85">{targetLabel}</span>
        {prTitle && <span className="min-w-0 truncate">{prTitle}</span>}
        {shortSha && <span className="font-mono tabular-nums">{shortSha}</span>}
        {link && (
          <a
            href={link}
            target="_blank"
            rel="noopener noreferrer"
            className="inline-flex items-center gap-1 text-blue hover:underline"
            data-ci-failure-link
          >
            {t("views:decision.ciFailureDetail.viewOnSource")}
            <ExternalLinkIcon className="size-3" aria-hidden />
          </a>
        )}
      </div>

      {configuredGoal && (
        <div className="rounded-lg border border-border/75 bg-muted/40 px-3 py-2 type-footnote" data-ci-failure-configured-goal>
          <div className="mb-0.5 type-label text-muted-foreground">{t("views:decision.ciFailureDetail.configuredGoal")}</div>
          <div className="whitespace-pre-wrap break-words text-foreground/90">{configuredGoal}</div>
        </div>
      )}

      <div className="flex flex-wrap items-center gap-1.5" data-ci-failure-meta>
        <Pill tone={categoryTone} data-ci-failure-category={prompt.category}>
          {t("views:decision.ciFailureDetail.category")}: {t(`views:decision.ciFailureCategory.${prompt.category}`)}
        </Pill>
        {!configuredGoal && (
          <Pill tone="neutral" data-ci-failure-action={prompt.suggested_action}>
            {t("views:decision.ciFailureDetail.suggestedAction")}: {t(`views:decision.ciSuggestedAction.${prompt.suggested_action}`)}
          </Pill>
        )}
      </div>

      {prompt.failed.length > 0 && (
        <div className="flex flex-col gap-1" data-ci-failure-checks>
          <div className="type-label text-muted-foreground">{t("views:decision.ciFailureDetail.failedChecks")}</div>
          <ul className="flex flex-col gap-1 type-footnote">
            {prompt.failed.map((check, idx) => {
              const checkLink = safeCiHttpUrl(check.url)
              return (
                <li key={`${check.name}:${idx}`} className="flex flex-wrap items-center gap-1.5">
                  {checkLink ? (
                    <a
                      href={checkLink}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="break-all text-foreground/90 hover:text-blue hover:underline"
                    >
                      {check.name}
                    </a>
                  ) : (
                    <span className="break-all text-foreground/90">{check.name}</span>
                  )}
                  {check.conclusion && (
                    <span className="font-mono text-muted-foreground">({check.conclusion})</span>
                  )}
                </li>
              )
            })}
          </ul>
        </div>
      )}

      {raw && (
        <details className="overflow-hidden rounded-lg bg-muted/50" data-ci-failure-raw>
          <summary className="cursor-pointer px-3 py-1.5 type-footnote text-muted-foreground hover:text-foreground">
            {t("views:decision.ciFailureDetail.rawDetails")}
          </summary>
          <pre className="max-h-56 overflow-auto whitespace-pre-wrap break-all px-3 pb-2.5 type-code text-muted-foreground" data-ci-failure-raw-json>
            {raw}
          </pre>
        </details>
      )}
    </div>
  )
}
