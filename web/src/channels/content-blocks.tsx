import { Fragment, type ReactNode } from "react"
import { ChevronDownIcon, ExternalLinkIcon, FileIcon, ForwardIcon, ImageIcon, Share2Icon } from "lucide-react"
import { cardLink } from "@/channels/card-link"
import type { AttachmentRef } from "@/gen/channel-v2/AttachmentRef"
import type { CardAction } from "@/gen/channel-v2/CardAction"
import type { CardActionStyle } from "@/gen/channel-v2/CardActionStyle"
import type { CardTone } from "@/gen/channel-v2/CardTone"
import type { ContentBlock } from "@/gen/channel-v2/ContentBlock"
import type { ContentFidelity } from "@/gen/channel-v2/ContentFidelity"
import type { EmojiRef } from "@/gen/channel-v2/EmojiRef"
import type { ForwardedBundle } from "@/gen/channel-v2/ForwardedBundle"
import type { InlineNode } from "@/gen/channel-v2/InlineNode"
import type { MentionTarget } from "@/gen/channel-v2/MentionTarget"
import type { MessageContent } from "@/gen/channel-v2/MessageContent"
import type { SemanticCard } from "@/gen/channel-v2/SemanticCard"
import type { SharedObject } from "@/gen/channel-v2/SharedObject"
import type { UnsupportedBlock } from "@/gen/channel-v2/UnsupportedBlock"
import { useT } from "@/i18n"
import { unsupportedCategoryLabel } from "@/thread/channel-record"
import { Disclosure } from "@/ui"

const MAX_BLOCK_DEPTH = 12
const MAX_RENDERED_BLOCKS = 300
const MAX_RENDERED_ACTIONS = 50
const MAX_FORWARDED_ITEMS = 50

const CARD_HEADER_TONE: Record<CardTone, string> = {
  neutral: "border-t-tertiary/50 bg-muted/40",
  info: "border-t-blue bg-blue/8",
  success: "border-t-success bg-success/8",
  warn: "border-t-attention bg-attention/10",
  danger: "border-t-destructive bg-destructive/8",
}

const CARD_TITLE_TONE: Record<CardTone, string> = {
  neutral: "text-foreground",
  info: "text-blue",
  success: "text-success",
  warn: "text-attention",
  danger: "text-destructive",
}

const CARD_ACTION_BUTTON_STYLE: Record<CardActionStyle, string> = {
  default: "border-border/70 bg-muted/60 text-muted-foreground",
  primary: "border-blue/30 bg-blue/10 text-blue",
  danger: "border-destructive/30 bg-destructive/10 text-destructive",
}

/** Formats an inline mention target for deterministic rendering. */
export function mentionLabel(target: MentionTarget): string {
  switch (target.kind) {
    case "user":
      return `@${target.principal.display_name?.trim() || target.principal.id}`
    case "all":
      return "@all"
    case "here":
      return "@here"
    case "role":
      return `@${target.label}`
    case "space":
      return `#${target.label?.trim() || target.space_id}`
  }
}

function stripColons(raw: string): string {
  let s = raw.trim()
  while (s.startsWith(":")) s = s.slice(1)
  while (s.endsWith(":")) s = s.slice(0, -1)
  return s
}

/** Lowercase ASCII shortcode slug (`[a-z0-9_+-]+` containing at least one `a-z` letter,
 *  e.g. `thumbsup`, `party_parrot`, `custom-1`). Human-readable labels — non-ASCII text
 *  (`抠鼻`, `打call`), signed or numeric labels (`+1`, `-1`, `2022`), uppercase acronyms
 *  (`LGTM`, `GET`, `OKR`), and spaced phrases — render verbatim without `:…:`. */
const ASCII_EMOJI_SLUG_RE = /^(?=.*[a-z])[a-z0-9_+-]+$/

/** Formats a Unicode or custom emoji reference without exposing internal storage keys. */
export function emojiLabel(emoji: EmojiRef): string {
  if (emoji.kind === "unicode") return emoji.glyph
  const sc = stripColons(emoji.shortcode)
  if (!sc) return `:${emoji.key}:`
  return ASCII_EMOJI_SLUG_RE.test(sc) ? `:${sc}:` : sc
}

/** Collects `ContentBlock::Attachment` refs in deterministic pre-order DFS matching the Hub's
 *  `media::collect_v2_attachments` order, so `ChannelMessageBody` can bind each inline block
 *  1:1 to its Hub-proxied resource without duplicate rendering. */
export function collectContentAttachments(content: MessageContent): AttachmentRef[] {
  const out: AttachmentRef[] = []
  const walk = (blocks: readonly ContentBlock[], depth: number) => {
    if (depth > MAX_BLOCK_DEPTH) return
    for (const block of blocks.slice(0, MAX_RENDERED_BLOCKS)) {
      switch (block.type) {
        case "attachment":
          out.push(block.attachment)
          break
        case "list":
          for (const item of block.items) walk(item, depth + 1)
          break
        case "block_quote":
          walk(block.blocks, depth + 1)
          break
        case "card":
          if (block.card.body?.length) walk(block.card.body, depth + 1)
          break
        case "forwarded_bundle":
          for (const item of (block.bundle.items ?? []).slice(0, MAX_FORWARDED_ITEMS)) {
            if (item.content.blocks.length) walk(item.content.blocks, depth + 1)
          }
          break
      }
    }
  }
  walk(content.blocks, 0)
  return out
}

function SafeLink({ url, className, children }: { url?: string | null; className?: string; children: ReactNode }) {
  const href = cardLink(url)
  if (!href) return <span>{children}</span>
  return (
    <a href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer" className={className}>
      {children}
    </a>
  )
}

function Inlines({ nodes }: { nodes: readonly InlineNode[] }) {
  return <>
    {nodes.map((node, idx) => {
      switch (node.type) {
        case "text":
          return <Fragment key={idx}>{node.text}</Fragment>
        case "line_break":
          return <br key={idx} />
        case "emoji":
          return <span key={idx} data-v2-emoji>{emojiLabel(node.emoji)}</span>
        case "mention": {
          const isSelf = node.target.kind === "user" && node.target.is_self
          return (
            <span key={idx} data-v2-mention={node.target.kind}
              className={isSelf ? "rounded bg-primary/15 px-1 font-medium text-primary" : "rounded bg-muted px-1 font-medium text-foreground/90"}>
              {mentionLabel(node.target)}
            </span>
          )
        }
        case "link": {
          const inner = node.label.length > 0 ? <Inlines nodes={node.label} /> : node.url
          return (
            <SafeLink key={idx} url={node.url} className="inline break-words text-blue underline decoration-blue/40 underline-offset-2 hover:decoration-blue">
              {inner}
            </SafeLink>
          )
        }
        case "styled": {
          let el: ReactNode = <Inlines nodes={node.children} />
          if (node.flags.code) el = <code className="rounded bg-muted px-1 py-0.5 font-mono text-[0.9em]">{el}</code>
          if (node.flags.bold) el = <strong>{el}</strong>
          if (node.flags.italic) el = <em>{el}</em>
          if (node.flags.strike) el = <s>{el}</s>
          if (node.flags.underline) el = <span className="underline">{el}</span>
          if (node.flags.spoiler) el = <span className="rounded bg-muted px-1 text-muted-foreground" data-v2-spoiler>{el}</span>
          return <Fragment key={idx}>{el}</Fragment>
        }
      }
    })}
  </>
}

function AttachmentCard({ attachment, app }: { attachment: AttachmentRef; app: string }) {
  const t = useT()
  const label = attachment.name?.trim()
    || t(
      attachment.kind === "image"
        ? "channels:body.image"
        : attachment.kind === "audio"
          ? "channels:body.audio"
          : attachment.kind === "video"
            ? "channels:body.video"
            : attachment.kind === "sticker"
              ? "channels:body.sticker"
              : "channels:body.file",
    )
  return (
    <div className="flex items-start gap-2 rounded-lg bg-muted/60 px-2.5 py-2 text-muted-foreground" data-v2-attachment={attachment.kind}>
      {attachment.kind === "image" ? <ImageIcon className="mt-0.5 size-4 shrink-0" /> : <FileIcon className="mt-0.5 size-4 shrink-0" />}
      <div className="min-w-0 flex-1">
        <div className="break-words text-foreground/90">{label}</div>
        {attachment.caption && <div className="type-footnote text-muted-foreground">{attachment.caption}</div>}
        {attachment.transcript && <div className="mt-1 type-footnote text-foreground/80">{attachment.transcript}</div>}
        {!attachment.downloadable && <div className="type-footnote text-tertiary">{t("channels:card.doInApp", { app })}</div>}
      </div>
    </div>
  )
}

function CardActionsView({ actions, app }: { actions: readonly CardAction[]; app: string }) {
  const t = useT()
  if (!actions.length) return null
  return (
    <div className="flex flex-wrap gap-2" data-v2-card-actions>
      {actions.slice(0, MAX_RENDERED_ACTIONS).map((act, idx) => {
        if (act.kind === "link") {
          const href = cardLink(act.url)
          if (href) {
            return (
              <a key={idx} href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer"
                className="inline-flex max-w-full items-center gap-1 break-words rounded-lg border border-blue/25 bg-blue/8 px-2.5 py-1.5 type-footnote font-medium text-blue hover:bg-blue/14">
                <span>{act.label || t("channels:card.openLink")}</span>
                <ExternalLinkIcon className="size-3 shrink-0" />
              </a>
            )
          }
          return <span key={idx} className="rounded-lg border border-border/70 bg-muted/60 px-2.5 py-1.5 type-footnote text-muted-foreground">{act.label}</span>
        }
        if (act.kind === "button") {
          const why = act.disabled ? t("channels:card.actionDisabled") : t("channels:card.actionInApp", { app })
          const styleClass = CARD_ACTION_BUTTON_STYLE[act.style] ?? CARD_ACTION_BUTTON_STYLE.default
          return (
            <div key={idx} role="button" title={why} aria-disabled="true" data-v2-action-style={act.style}
              className={`max-w-full cursor-not-allowed break-words rounded-lg border px-2.5 py-1.5 type-footnote font-medium ${styleClass} ${act.disabled ? "opacity-55" : "opacity-85"}`}>
              {act.label || t("channels:card.action")}
              <span className="sr-only">{` · ${why}`}</span>
            </div>
          )
        }
        const preview = act.options.map((o) => o.label).filter(Boolean).join(" / ")
        const tip = preview ? `${t("channels:card.doInApp", { app })}: ${preview}` : t("channels:card.doInApp", { app })
        return (
          <div key={idx} title={tip} aria-disabled="true"
            className="inline-flex max-w-full cursor-not-allowed items-center gap-1.5 break-words rounded-lg border border-border/70 bg-muted/60 px-2.5 py-1.5 type-footnote text-muted-foreground opacity-85">
            <span>{act.placeholder || t("channels:card.action")}</span>
            <ChevronDownIcon className="size-3 shrink-0 opacity-70" />
          </div>
        )
      })}
      {actions.length > MAX_RENDERED_ACTIONS && (
        <p className="w-full type-footnote text-muted-foreground">{t("channels:card.moreActions", { app })}</p>
      )}
    </div>
  )
}

type AttachmentRenderer = (attachment: AttachmentRef) => ReactNode

function SemanticCardView({
  card,
  app,
  depth,
  renderAttachment,
  fidelity,
  nativeUrl,
}: {
  card: SemanticCard
  app: string
  depth: number
  renderAttachment?: AttachmentRenderer
  fidelity?: ContentFidelity
  nativeUrl?: string | null
}) {
  const t = useT()
  const tone = card.header?.tone ?? "neutral"
  const headerTone = CARD_HEADER_TONE[tone] ?? CARD_HEADER_TONE.neutral
  const titleTone = CARD_TITLE_TONE[tone] ?? CARD_TITLE_TONE.neutral
  const hasBody = !!card.body?.length
  const hasFields = !!card.fields?.length
  const hasActions = !!card.actions?.length
  const hasFooter = !!card.footer?.length
  const showSummaryOnlyNotice =
    !!card.header && !hasBody && !hasFields && !hasActions && !hasFooter && fidelity?.kind === "summary_only"
  const hasBelowHeader = hasBody || hasFields || hasActions || hasFooter || showSummaryOnlyNotice
  return (
    <section aria-label={t("channels:card.label", { app })} data-v2-card data-v2-card-tone={tone}
      className="relative flex min-w-0 flex-col overflow-hidden rounded-xl border border-border/70 bg-card shadow-[var(--lift)]">
      {card.header && (
        <header className={`flex min-w-0 flex-col gap-0.5 border-t-[3px] px-3.5 py-2.5 ${headerTone} ${hasBelowHeader ? "border-b border-border/60" : ""}`}>
          <div className={`break-words type-headline font-semibold ${titleTone}`}>{card.header.title}</div>
          {card.header.subtitle && <div className="break-words type-footnote text-muted-foreground">{card.header.subtitle}</div>}
        </header>
      )}
      {(hasBody || hasFields || hasActions || showSummaryOnlyNotice) && (
        <div className="flex min-w-0 flex-col gap-3 px-3.5 py-3">
          {hasFields && (
            <dl className={`grid min-w-0 grid-cols-1 gap-x-4 gap-y-2 sm:grid-cols-2 ${hasBody ? "border-b border-border/60 pb-3" : ""}`} data-v2-card-fields>
              {card.fields!.map((f, idx) => (
                <div key={idx} className={f.short ? "min-w-0" : "min-w-0 sm:col-span-2"}>
                  {f.label.trim() && <dt className="type-footnote text-muted-foreground">{f.label}</dt>}
                  <dd className="whitespace-pre-wrap break-words type-body">{f.value}</dd>
                </div>
              ))}
            </dl>
          )}
          {hasBody && <BlockList blocks={card.body!} app={app} depth={depth + 1} renderAttachment={renderAttachment} />}
          {hasActions && <CardActionsView actions={card.actions!} app={app} />}
          {showSummaryOnlyNotice && (
            <div className="flex flex-wrap items-center gap-2 type-footnote text-muted-foreground" data-v2-card-summary-only>
              <span>{t("channels:card.noContent", { app })}</span>
              {nativeUrl && (
                <SafeLink url={nativeUrl} className="inline-flex items-center gap-1 text-blue hover:underline">
                  <span>{t("channels:card.openLink")}</span>
                  <ExternalLinkIcon className="size-3 shrink-0" />
                </SafeLink>
              )}
            </div>
          )}
        </div>
      )}
      {hasFooter && (
        <footer className="border-t border-border/60 bg-muted/25 px-3.5 py-2 type-footnote text-muted-foreground" data-v2-card-footer>
          <Inlines nodes={card.footer!} />
        </footer>
      )}
    </section>
  )
}

function ForwardedBundleView({ bundle, app, depth, renderAttachment }: { bundle: ForwardedBundle; app: string; depth: number; renderAttachment?: AttachmentRenderer }) {
  const t = useT()
  const heading = bundle.title?.trim() || t("channels:body.forwarded", { count: bundle.item_count })
  const items = bundle.items ?? []
  return (
    <div className="rounded-lg border border-border/60 bg-muted/40 px-3 py-2" data-v2-forward>
      <div className="flex items-center gap-1.5 type-footnote font-medium text-foreground/90">
        <ForwardIcon className="size-3.5 shrink-0 text-muted-foreground" />
        <span className="min-w-0 flex-1 truncate">{heading}</span>
        {bundle.native_url && (
          <SafeLink url={bundle.native_url} className="inline-flex shrink-0 items-center gap-1 text-blue hover:underline">
            <span>{t("channels:card.openLink")}</span>
            <ExternalLinkIcon className="size-3" />
          </SafeLink>
        )}
      </div>
      {items.length > 0 && (
        <Disclosure label={t("channels:body.forwarded", { count: bundle.item_count })} triggerClassName="mt-1 type-footnote text-muted-foreground hover:text-foreground" className="min-w-0">
          <div className="mt-2 flex flex-col gap-2 border-l-2 border-border pl-2.5">
            {items.slice(0, MAX_FORWARDED_ITEMS).map((item, idx) => (
              <div key={idx} className="flex min-w-0 flex-col gap-0.5">
                <div className="type-footnote font-medium text-muted-foreground">{item.sender.display_name?.trim() || item.sender.id}</div>
                {item.content.blocks.length > 0
                  ? <BlockList blocks={item.content.blocks} app={app} depth={depth + 1} renderAttachment={renderAttachment} />
                  : <div className="whitespace-pre-wrap break-words type-footnote">{item.content.plain_fallback}</div>}
              </div>
            ))}
          </div>
        </Disclosure>
      )}
    </div>
  )
}

function SharedObjectView({ object }: { object: SharedObject }) {
  const t = useT()
  return (
    <div className="flex items-start gap-2 rounded-lg border border-border/60 bg-muted/40 px-3 py-2" data-v2-shared={object.kind}>
      <Share2Icon className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
      <div className="min-w-0 flex-1">
        <div className="break-words font-medium text-foreground">{object.title}</div>
        {object.summary && <div className="whitespace-pre-wrap break-words type-footnote text-muted-foreground">{object.summary}</div>}
        {object.url && (
          <div className="mt-1">
            <SafeLink url={object.url} className="inline-flex items-center gap-1 type-footnote text-blue hover:underline">
              <span>{t("channels:card.openLink")}</span>
              <ExternalLinkIcon className="size-3" />
            </SafeLink>
          </div>
        )}
      </div>
    </div>
  )
}

function UnsupportedView({ unsupported, app }: { unsupported: UnsupportedBlock; app: string }) {
  const t = useT()
  const untitledSystem = !unsupported.title?.trim() && unsupported.category === "system"
  return (
    <div className="flex flex-col gap-0.5 rounded-lg bg-muted/50 px-3 py-2 text-muted-foreground" data-v2-unsupported={unsupported.platform_type}>
      <div className="break-words type-footnote font-medium text-foreground/80">
        {unsupported.title?.trim() || (untitledSystem ? unsupportedCategoryLabel("system") : t("channels:body.unsupported", { type: unsupported.platform_type }))}
      </div>
      {!untitledSystem && unsupported.summary && <div className="whitespace-pre-wrap break-words type-footnote">{unsupported.summary}</div>}
      <div className="flex items-center gap-2 type-footnote text-tertiary">
        <span>{t("channels:card.doInApp", { app })}</span>
        {unsupported.native_url && (
          <SafeLink url={unsupported.native_url} className="inline-flex items-center gap-1 text-blue hover:underline">
            <span>{t("channels:card.openLink")}</span>
            <ExternalLinkIcon className="size-3" />
          </SafeLink>
        )}
      </div>
    </div>
  )
}

function BlockList({
  blocks,
  app,
  depth,
  renderAttachment,
  fidelity,
  nativeUrl,
}: {
  blocks: readonly ContentBlock[]
  app: string
  depth: number
  renderAttachment?: AttachmentRenderer
  fidelity?: ContentFidelity
  nativeUrl?: string | null
}) {
  const t = useT()
  if (depth > MAX_BLOCK_DEPTH) {
    return <p className="type-footnote text-muted-foreground">{t("channels:card.tooDeep", { app })}</p>
  }
  return (
    <div className="flex min-w-0 flex-col gap-2">
      {blocks.slice(0, MAX_RENDERED_BLOCKS).map((block, idx) => {
        switch (block.type) {
          case "paragraph":
            return <p key={idx} className="whitespace-pre-wrap break-words type-body"><Inlines nodes={block.inlines} /></p>
          case "heading": {
            const level = Math.min(6, Math.max(1, block.level))
            const headingCls =
              level === 1 ? "break-words type-title font-semibold text-foreground"
              : level === 2 ? "break-words type-headline font-semibold text-foreground"
              : level === 3 ? "break-words type-body font-semibold text-foreground"
              : "break-words type-callout font-semibold text-foreground/90"
            return <div key={idx} role="heading" aria-level={level} className={headingCls}><Inlines nodes={block.inlines} /></div>
          }
          case "list": {
            const Tag = block.ordered ? "ol" : "ul"
            return (
              <Tag key={idx} start={block.ordered ? block.start : undefined}
                className={block.ordered ? "flex list-decimal flex-col gap-1 pl-5 type-body" : "flex list-disc flex-col gap-1 pl-5 type-body"}>
                {block.items.map((itemBlocks, itemIdx) => (
                  <li key={itemIdx} className="min-w-0">
                    <BlockList blocks={itemBlocks} app={app} depth={depth + 1} renderAttachment={renderAttachment} />
                  </li>
                ))}
              </Tag>
            )
          }
          case "block_quote":
            return (
              <blockquote key={idx} className="border-l-2 border-border rounded-r bg-muted/30 px-3 py-1.5 text-muted-foreground">
                <BlockList blocks={block.blocks} app={app} depth={depth + 1} renderAttachment={renderAttachment} />
              </blockquote>
            )
          case "code_block":
            return (
              <pre key={idx} className="max-w-full overflow-x-auto rounded-lg bg-muted/70 px-3 py-2 font-mono type-footnote text-foreground" data-v2-code={block.language ?? ""}>
                <code>{block.code}</code>
              </pre>
            )
          case "divider":
            return <hr key={idx} className="border-border/60" />
          case "attachment": {
            const custom = renderAttachment?.(block.attachment)
            if (custom != null) return <Fragment key={idx}>{custom}</Fragment>
            return <AttachmentCard key={idx} attachment={block.attachment} app={app} />
          }
          case "card":
            return (
              <SemanticCardView
                key={idx}
                card={block.card}
                app={app}
                depth={depth}
                renderAttachment={renderAttachment}
                fidelity={depth === 0 ? fidelity : undefined}
                nativeUrl={depth === 0 ? nativeUrl : undefined}
              />
            )
          case "forwarded_bundle":
            return <ForwardedBundleView key={idx} bundle={block.bundle} app={app} depth={depth} renderAttachment={renderAttachment} />
          case "shared_object":
            return <SharedObjectView key={idx} object={block.object} />
          case "footer":
            return <div key={idx} className="type-footnote text-muted-foreground" data-v2-note><Inlines nodes={block.inlines} /></div>
          case "unsupported":
            return <UnsupportedView key={idx} unsupported={block.unsupported} app={app} />
        }
      })}
    </div>
  )
}

/** Native renderer for `channel.v2` structured three-layer [`MessageContent`]. */
export function ContentBlocks({
  content,
  app,
  renderAttachment,
}: {
  content: MessageContent
  app: string
  renderAttachment?: AttachmentRenderer
}) {
  if (!content.blocks.length) {
    return content.plain_fallback
      ? <div className="whitespace-pre-wrap break-words type-body">{content.plain_fallback}</div>
      : null
  }
  return (
    <div className="flex min-w-0 max-w-full flex-col gap-2" data-v2-content>
      <BlockList
        blocks={content.blocks}
        app={app}
        depth={0}
        renderAttachment={renderAttachment}
        fidelity={content.provenance?.fidelity}
        nativeUrl={content.provenance?.native_url}
      />
    </div>
  )
}
