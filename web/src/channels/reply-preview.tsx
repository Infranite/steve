/* Message previews inside Steve's affectUI Decision Card: the incoming words and the
 * unsent reply have separate labels and surfaces. Render their words as inert, exact text,
 * keeping full original text accessible (collapsible when long) and linking straight into
 * Steve's IM conversation view with source-app open as a secondary action. */
import { useEffect, useLayoutEffect, useRef, useState } from "react"
import { ChevronDownIcon, CornerDownRightIcon, MessageSquareIcon } from "lucide-react"
import { cn } from "cn"
import { outContext, type ROutContext } from "@/api/channels"
import { useT } from "@/i18n"
import { ORIGINAL_MESSAGE_COLLAPSED_MAX_HEIGHT_PX, targetConversationMessage } from "./conversation-link"
import { handoffContent } from "./handoff-content"
import { ChannelConversationLinks } from "./open-in-app"

export function OriginalMessage({ sender, text, excerpt = false }: { sender: string; text: string | null; excerpt?: boolean }) {
  const t = useT()
  const bodyRef = useRef<HTMLDivElement>(null)
  const [overflows, setOverflows] = useState(false)
  const [expanded, setExpanded] = useState(false)
  useEffect(() => { setExpanded(false) }, [text])
  useLayoutEffect(() => {
    const el = bodyRef.current
    if (!el) return
    const measure = () => setOverflows(el.scrollHeight > ORIGINAL_MESSAGE_COLLAPSED_MAX_HEIGHT_PX + 1)
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [text])
  const collapsed = overflows && !expanded
  return <section className="min-w-0 rounded-xl border border-border/70 bg-muted/40 p-3" aria-label={t("core:card.originalMessage")} data-card-source>
    <div className="mb-2 flex flex-wrap items-center gap-x-2 gap-y-1">
      <span className="inline-flex items-center gap-1.5 type-footnote text-muted-foreground"><MessageSquareIcon className="size-3.5 shrink-0" aria-hidden />{t(excerpt ? "core:card.originalExcerpt" : "core:card.originalMessage")}</span>
      <strong className="type-callout font-semibold text-foreground [overflow-wrap:anywhere]" data-reply-sender>{sender}</strong>
    </div>
    <div ref={bodyRef} className={cn("min-w-0", collapsed && "overflow-hidden [mask-image:linear-gradient(to_bottom,black_70%,transparent)]")}
      style={collapsed ? { maxHeight: ORIGINAL_MESSAGE_COLLAPSED_MAX_HEIGHT_PX } : undefined} data-original-body data-original-collapsed={collapsed ? "true" : undefined}>
      <blockquote className="m-0! whitespace-pre-wrap text-foreground [overflow-wrap:anywhere]" data-reply-text>{text ?? t("channels:out.cleaned")}</blockquote>
    </div>
    {overflows && <button type="button" className="mt-1.5 inline-flex cursor-pointer items-center gap-1 type-footnote font-medium text-primary hover:underline"
      aria-expanded={expanded} onClick={() => setExpanded((v) => !v)} data-original-toggle>
      <span>{t(expanded ? "core:card.collapseOriginal" : "core:card.expandOriginal")}</span>
      <ChevronDownIcon className={cn("size-3.5 transition-transform", expanded && "rotate-180")} aria-hidden />
    </button>}
  </section>
}

export function ReplyDraft({ text }: { text: string }) {
  const t = useT()
  return <section className="min-w-0 rounded-xl border border-blue/20 border-l-[3px] border-l-blue bg-blue/5 p-3" aria-label={t("core:card.candidateDraft")} data-card-draft>
    <div className="mb-2 flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
      <span className="inline-flex items-center gap-1.5 font-semibold text-blue"><CornerDownRightIcon className="size-4 shrink-0" aria-hidden />{t("core:card.candidateDraft")}</span>
      <span className="type-footnote text-muted-foreground">{t("core:card.draftNotSent")}</span>
    </div>
    <div className="whitespace-pre-wrap text-foreground [overflow-wrap:anywhere]" data-reply-text>{text}</div>
  </section>
}

export function HandoffPreview({ question, draft, subjectId, spaceId }: {
  question: string; draft?: string; subjectId?: string; spaceId?: string
}) {
  const t = useT(), content = handoffContent(question)
  const rest = question.split("\n").slice(1).join("\n")
  const [ctx, setCtx] = useState<ROutContext | null>(null)
  useEffect(() => {
    if (!subjectId) { setCtx(null); return }
    let live = true
    setCtx(null)
    outContext(subjectId).then((x) => { if (live) setCtx(x) }, () => { if (live) setCtx(null) })
    return () => { live = false }
  }, [subjectId])

  const original = ctx?.reply_to
    ? { sender: ctx.reply_to.sender, text: ctx.reply_to.text, excerpt: false }
    : content
      ? { sender: content.sender, text: content.text, excerpt: true }
      : null
  const spaceName = ctx?.space.name || content?.space
  const resolvedSpaceId = ctx?.space.id ?? spaceId
  const targetMessageId = targetConversationMessage(ctx, subjectId)
  const hasFullBefore = !!(ctx && ctx.before.length > 0)
  const hasHistory = hasFullBefore || !!content?.before

  return <div className="flex min-w-0 flex-col gap-3" data-handoff-preview>
    {spaceName && <div className="type-footnote text-muted-foreground [overflow-wrap:anywhere]" data-reply-space>{content?.starred && <span>{t("core:card.starredContact")} · </span>}{spaceName}</div>}
    {original && <OriginalMessage sender={original.sender} text={original.text} excerpt={original.excerpt} />}
    {draft ? <ReplyDraft text={draft} /> : <p className="m-0! type-footnote text-muted-foreground">{t("core:card.noReplyDraft")}</p>}
    {(content?.context || (!content && rest)) && <div className="whitespace-pre-wrap type-footnote text-muted-foreground [overflow-wrap:anywhere]" data-card-context>{content ? content.context : rest}</div>}
    {hasHistory && <details className="min-w-0 type-footnote text-muted-foreground" data-reply-history>
      <summary className="cursor-pointer hover:text-foreground">{t("core:card.replyHistory")}</summary>
      {hasFullBefore
        ? <div className="mt-2 flex flex-col gap-1 border-l-2 border-border pl-3">
          {ctx!.before.map((b, n) => <div key={b.id ?? n} className="whitespace-pre-wrap [overflow-wrap:anywhere]"><span className="font-medium">{t("channels:out.sender", { name: b.sender })}</span>{b.text ?? t("channels:out.cleaned")}</div>)}
        </div>
        : <div className="mt-2 whitespace-pre-wrap border-l-2 border-border pl-3 [overflow-wrap:anywhere]">{content?.before}</div>}
    </details>}
    <ChannelConversationLinks
      spaceId={resolvedSpaceId}
      messageId={targetMessageId}
      openMessageId={subjectId}
      openUrl={ctx?.open_url}
      openProvider={ctx?.open_provider}
    />
  </div>
}
