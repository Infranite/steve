import type { DecisionPrompt } from "@/gen"
import { useT } from "@/i18n"
import { CiFailureProposalDetail } from "@/thread/ci-failure-proposal"
import { safeCiHttpUrl } from "@/thread/ci-failure-proposal-model"
import { Pill } from "@/ui"
import { ExternalLinkIcon } from "lucide-react"

export type ItemProposalPrompt = Extract<DecisionPrompt, { code: "item_proposal" }>

/** Compact structural card body for an inferred item_proposal decision card. */
export function ItemProposalDetail({
  prompt,
  rawPayload,
}: {
  prompt: ItemProposalPrompt
  rawPayload?: string
}) {
  const t = useT()
  const summary = prompt.summary.trim()
  const soleSampleSummary = prompt.recent.length === 1 ? prompt.recent[0]?.summary.trim() : undefined
  const showSummary = !!summary && summary !== soleSampleSummary

  return (
    <div className="flex min-w-0 flex-col gap-2" data-item-proposal data-item-proposal-path={prompt.path}>
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 type-footnote text-muted-foreground" data-item-proposal-header>
        {prompt.space_id ? (
          <a
            href={`#/channels/space/${encodeURIComponent(prompt.space_id)}`}
            className="font-medium text-foreground/90 hover:text-blue hover:underline"
            data-item-proposal-source
          >
            {prompt.source_label}
          </a>
        ) : (
          <span className="font-medium text-foreground/90" data-item-proposal-source>
            {prompt.source_label}
          </span>
        )}
        {prompt.sender_name && prompt.sender_name !== prompt.source_label && (
          <>
            <span>·</span>
            <span>{prompt.sender_name}</span>
          </>
        )}
        {prompt.total_count > 1 && (
          <Pill tone="neutral" data-item-proposal-count={String(prompt.total_count)}>
            {t("views:decision.itemProposalDetail.foldedBadge", { count: prompt.total_count })}
          </Pill>
        )}
      </div>

      {prompt.ci_failure ? (
        <CiFailureProposalDetail prompt={prompt.ci_failure} rawPayload={rawPayload} />
      ) : (
        showSummary && (
          <div className="whitespace-pre-wrap break-words type-callout text-foreground/90" data-item-proposal-summary>
            {summary}
          </div>
        )
      )}

      {prompt.link_host && (
        <div className="break-all font-mono type-footnote text-muted-foreground" data-item-proposal-host>
          {prompt.link_host}
        </div>
      )}

      {prompt.recent.length > 0 && (
        <ul className="flex flex-col gap-1.5 type-footnote" data-item-proposal-samples>
          {prompt.recent.map((sample) => {
            const safeUrl = safeCiHttpUrl(sample.url)
            const text = sample.summary.trim() || sample.url || ""
            return (
              <li
                key={sample.id}
                className="flex items-start justify-between gap-2 rounded-md border border-border/60 bg-muted/30 px-2.5 py-1.5"
                data-item-proposal-sample={sample.id}
              >
                <span className="min-w-0 break-words text-foreground/90">
                  {sample.sender_name && (
                    <span className="mr-1.5 font-medium text-muted-foreground">{sample.sender_name}:</span>
                  )}
                  {text}
                </span>
                {safeUrl && (
                  <a
                    href={safeUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                    className="inline-flex shrink-0 items-center gap-1 text-blue hover:underline"
                    data-item-proposal-link
                  >
                    {t("views:decision.itemProposalDetail.openLink")}
                    <ExternalLinkIcon className="size-3" aria-hidden />
                  </a>
                )}
              </li>
            )
          })}
        </ul>
      )}

      {prompt.total_count > prompt.recent.length && (
        <div className="type-footnote text-muted-foreground" data-item-proposal-more>
          {t("views:decision.itemProposalDetail.showingLatest", {
            shown: prompt.recent.length,
            total: prompt.total_count,
          })}
        </div>
      )}

      {!prompt.tier_decide && (
        <div className="type-footnote text-muted-foreground" data-item-proposal-expiry>
          {t("views:decision.itemProposalDetail.silentExpiry24h")}
        </div>
      )}
    </div>
  )
}
