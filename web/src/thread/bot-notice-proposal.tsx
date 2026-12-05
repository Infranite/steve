import type { DecisionPrompt } from "@/gen"
import { useT } from "@/i18n"
import { safeCiHttpUrl } from "@/thread/ci-failure-proposal-model"
import { Pill } from "@/ui"
import { ExternalLinkIcon } from "lucide-react"

export type BotNoticeProposalPrompt = Extract<DecisionPrompt, { code: "bot_notice_proposal" }>

/** Compact structural card body for one or more folded bot DM notice proposals. */
export function BotNoticeProposalDetail({ prompt }: { prompt: BotNoticeProposalPrompt }) {
  const t = useT()
  const spaceLabel = prompt.space_name || prompt.space_id

  return (
    <div className="flex min-w-0 flex-col gap-2" data-bot-notice-proposal>
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 type-footnote text-muted-foreground" data-bot-notice-header>
        <a
          href={`#/channels/space/${encodeURIComponent(prompt.space_id)}`}
          className="font-medium text-foreground/90 hover:text-blue hover:underline"
          data-bot-notice-space
        >
          {spaceLabel}
        </a>
        {prompt.sender_name && prompt.sender_name !== spaceLabel && (
          <>
            <span>·</span>
            <span>{prompt.sender_name}</span>
          </>
        )}
        {prompt.total_count > 1 && (
          <Pill tone="neutral" data-bot-notice-count={String(prompt.total_count)}>
            {t("views:decision.botNoticeDetail.foldedBadge", { count: prompt.total_count })}
          </Pill>
        )}
      </div>

      {prompt.link_pattern && (
        <div className="break-all font-mono type-footnote text-muted-foreground" data-bot-notice-pattern>
          {prompt.link_pattern}
        </div>
      )}

      {prompt.recent.length > 0 && (
        <ul className="flex flex-col gap-1.5 type-footnote" data-bot-notice-samples>
          {prompt.recent.map((sample) => {
            const safeUrl = safeCiHttpUrl(sample.url)
            const text = sample.summary.trim() || sample.url || ""
            return (
              <li
                key={sample.message_id}
                className="flex items-start justify-between gap-2 rounded-md border border-border/60 bg-muted/30 px-2.5 py-1.5"
                data-bot-notice-sample={sample.message_id}
              >
                <span className="min-w-0 break-words text-foreground/90">{text}</span>
                {safeUrl && (
                  <a
                    href={safeUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                    className="inline-flex shrink-0 items-center gap-1 text-blue hover:underline"
                    data-bot-notice-link
                  >
                    {t("views:decision.botNoticeDetail.openLink")}
                    <ExternalLinkIcon className="size-3" aria-hidden />
                  </a>
                )}
              </li>
            )
          })}
        </ul>
      )}

      {prompt.total_count > prompt.recent.length && (
        <div className="type-footnote text-muted-foreground" data-bot-notice-more>
          {t("views:decision.botNoticeDetail.showingLatest", {
            shown: prompt.recent.length,
            total: prompt.total_count,
          })}
        </div>
      )}
    </div>
  )
}
