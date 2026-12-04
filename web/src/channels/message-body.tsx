import { lazy, Suspense, useCallback, useEffect, useMemo, useState } from "react"
import { ChartNoAxesColumnIcon, ExternalLinkIcon, ImageIcon, SquarePenIcon } from "lucide-react"
import { cardLink } from "@/channels/card-link"
import { collectContentAttachments, ContentBlocks, emojiLabel } from "@/channels/content-blocks"
import { isAttachmentPlaceholder, isRenderedMedia } from "@/channels/attachment-placeholder"
import { downloadChannelResource, MessageResource, readChannelImageUrl } from "@/channels/message-resource"
import { providerAppName } from "@/channels/open-in-app"
import { formatRichText, isRichText } from "@/channels/rich-text"
import { ImageViewer, type ImageViewerItem } from "@/components/image-viewer"
import type { ChanMessage, ChanReaction } from "@/api/channels"
import type { AttachmentRef } from "@/gen/channel-v2/AttachmentRef"
import { useT } from "@/i18n"
import { isSystemNoticeRecord, unsupportedCategoryLabel } from "@/thread/channel-record"

const CardMarkdown = lazy(() => import("@/channels/card-markdown"))
import type { CardAttachment, CardBlock } from "@/api/channel-content"
import { Disclosure } from "@/ui"

function Md({ text }: { text?: string }) {
  return text ? <Suspense fallback={<div className="whitespace-pre-wrap break-words">{text}</div>}><CardMarkdown text={text.slice(0, 8000)} /></Suspense> : null
}
function Link({ url, children }: { url?: string; children: React.ReactNode }) {
  const href = cardLink(url)
  return href ? <a href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer" className="inline-flex max-w-full items-center gap-1 break-words rounded-lg bg-blue/8 px-2.5 py-1.5 type-footnote font-medium text-blue hover:bg-blue/12">{children}<ExternalLinkIcon className="size-3 shrink-0" /></a> : <span>{children}</span>
}
function Blocks({ blocks, app, depth = 0 }: { blocks: CardBlock[]; app: string; depth?: number }) {
  const t = useT()
  if (depth > 12) return <p className="text-muted-foreground">{t("channels:card.tooDeep", { app })}</p>
  return <div className="flex min-w-0 flex-col gap-3">
    {blocks.slice(0, 300).map((b, i) => {
      if (!b || typeof b !== "object") return null
      const text = typeof b.text === "string" ? b.text : ""
      const children = Array.isArray(b.blocks) ? b.blocks : []
      switch (b.t) {
        case "markdown": return <Md key={i} text={text} />
        case "heading": return <div key={i} role="heading" aria-level={Math.min(6, Math.max(1, b.level ?? 3))} className="type-headline"><Md text={text} /></div>
        case "hr": return <hr key={i} />
        case "note": return <div key={i} className="type-footnote text-muted-foreground"><Md text={text} /></div>
        case "image": return <div key={i} className="flex items-start gap-2 text-muted-foreground" data-card-image>
          <ImageIcon className="mt-[3px] size-4 shrink-0" /><div className="min-w-0"><div className="break-words text-foreground/80">{b.alt || t("channels:card.imageLabel")}</div><div className="type-footnote">{t("channels:card.imageInApp", { app })}</div></div>
        </div>
        case "buttons": return <div key={i} className="flex flex-wrap gap-2" data-card-actions>{(b.items ?? []).slice(0, 50).map((a, n) => {
          const actionable = !a.disabled && !a.callback && cardLink(a.url)
          const why = a.disabled ? t("channels:card.actionDisabled") : t("channels:card.actionInApp", { app })
          return actionable ? <Link key={n} url={a.url}>{a.text || t("channels:card.openLink")}</Link> : <div key={n} title={why} className={`max-w-full break-words rounded-lg bg-muted/60 px-2.5 py-1.5 type-footnote font-medium text-muted-foreground ${a.disabled ? "opacity-60" : ""}`} aria-disabled="true">
            {a.text || t("channels:card.action")}<span className="sr-only">{` · ${why}`}</span>
          </div>
        })}{(b.items?.length ?? 0) > 50 && <p className="w-full type-footnote text-muted-foreground">{t("channels:card.moreActions", { app })}</p>}</div>
        /* a column of a short label over its value reads as a field: the label steps down */
        case "columns": return <div key={i} className="grid min-w-0 grid-cols-1 gap-x-4 gap-y-3 sm:grid-flow-col sm:auto-cols-fr [&_.md>:first-child:not(:only-child)]:type-footnote [&_.md>:first-child:not(:only-child)]:text-muted-foreground [&_.md>:first-child:not(:only-child)+*]:mt-0.5!" data-card-columns>
          {(b.columns ?? []).slice(0, 8).map((col, n) => <div key={n} className="min-w-0"><Blocks blocks={Array.isArray(col) ? col : []} app={app} depth={depth + 1} /></div>)}{(b.columns?.length ?? 0) > 8 && <p className="col-span-full type-footnote text-muted-foreground">{t("channels:card.moreColumns", { app })}</p>}</div>
        case "table": return <div key={i} className="max-w-full overflow-x-auto rounded-lg bg-muted/60" tabIndex={0} role="region" aria-label={t("channels:card.table")} data-card-table>
          <table className="w-full text-left type-footnote"><thead><tr>{(b.columns ?? []).slice(0, 20).map((col, n) => <th key={n} className="border-b px-3 py-2 type-label text-muted-foreground">{typeof col === "string" ? col : ""}</th>)}</tr></thead>
            <tbody>{(b.rows ?? []).slice(0, 100).map((row, n) => <tr key={n} className="[&:last-child>td]:border-b-0">{row.slice(0, 20).map((cell, j) => <td key={j} className="min-w-20 border-b px-3 py-2 align-top"><Md text={String(cell)} /></td>)}</tr>)}</tbody></table>
        </div>
        /* a control asks for input there: the one muted placeholder */
        case "control": return <div key={i} className="flex flex-col gap-0.5 rounded-lg bg-muted/60 px-3 py-2" data-card-control><div className="text-muted-foreground"><Md text={text} /></div><span className="type-footnote text-tertiary">{t("channels:card.doInApp", { app })}</span></div>
        case "panel": return <Disclosure key={i} defaultOpen={!!b.expanded} label={<span className="break-words">{b.title || t("channels:card.moreContent")}</span>} triggerClassName="type-body font-medium text-foreground hover:text-foreground" className="min-w-0" data-card-panel>
          <div className="pl-[18px] pt-2"><Blocks blocks={children} app={app} depth={depth + 1} /></div>
        </Disclosure>
        case "group": return <div key={i} className="flex min-w-0 flex-col gap-2"><Blocks blocks={children} app={app} depth={depth + 1} />{b.url && <div><Link url={b.url}>{t("channels:card.openLink")}</Link></div>}{b.kind === "form" && <p className="flex items-center gap-1.5 type-footnote text-muted-foreground"><SquarePenIcon className="size-3.5 shrink-0" />{t("channels:card.formInApp", { app })}</p>}</div>
        case "chart": return <div key={i} className="flex items-start gap-2"><ChartNoAxesColumnIcon className="mt-[3px] size-4 shrink-0 text-muted-foreground" /><div className="min-w-0"><div className="font-medium">{b.title || t("channels:card.chart")}</div><Md text={b.summary} /><p className="type-footnote text-muted-foreground">{t("channels:card.chartInApp", { app })}</p></div></div>
        case "media": return <p key={i} className="text-muted-foreground">{b.kind === "audio" ? t("channels:card.audioInApp", { app }) : t("channels:card.videoInApp", { app })}</p>
        default: return <div key={i} className="text-muted-foreground" data-card-unknown><Md text={text} /><p className="type-footnote">{t("channels:card.unsupported", { app })}</p></div>
      }
    })}
  </div>
}

/* the card's template colour, mapped onto the system's few: the accent or a status, never the provider's palette */
const HEADER_TONE: Record<string, { bar: string; title: string }> = {
  blue: { bar: "border-t-blue bg-blue/8", title: "text-blue" },
  green: { bar: "border-t-success bg-success/8", title: "text-success" },
  red: { bar: "border-t-destructive bg-destructive/8", title: "text-destructive" },
  orange: { bar: "border-t-attention bg-attention/10", title: "text-attention" },
  yellow: { bar: "border-t-attention bg-attention/10", title: "text-attention" },
  purple: { bar: "border-t-tertiary/50 bg-muted/40", title: "text-foreground" },
  grey: { bar: "border-t-tertiary/50 bg-muted/40", title: "text-foreground" },
}
function Card({ card, text, app }: { card: CardAttachment; text: string | null; app: string }) {
  const t = useT()
  const tone = HEADER_TONE[card.template ?? ""] ?? { bar: "border-t-tertiary/50 bg-muted/40", title: "text-foreground" }
  const hasHeader = !!(card.title || card.subtitle || card.tags?.length)
  return <section aria-label={t("channels:card.label", { app })} className="relative flex min-w-0 flex-col overflow-hidden rounded-xl border border-border/70 bg-card shadow-[var(--lift)]" data-message-card={card.schema ?? "flattened"}>
    {hasHeader && <header className={`flex min-w-0 flex-col gap-1 border-t-[3px] border-b border-border/60 px-3.5 py-2.5 ${tone.bar}`}>
      {card.title && <div className={`break-words type-headline font-semibold ${tone.title}`}>{card.title}</div>}
      {card.subtitle && <div className="break-words type-footnote text-muted-foreground">{card.subtitle}</div>}
      {!!card.tags?.length && <div className="flex flex-wrap gap-1">{card.tags.slice(0, 20).map((tag, i) => <span key={i} className="rounded-md bg-muted px-1.5 type-footnote text-muted-foreground">{tag}</span>)}</div>}
    </header>}
    <div className="min-w-0 px-3.5 py-3 type-body">
      {card.blocks?.length ? <Blocks blocks={card.blocks} app={app} /> : <Md text={text || t("channels:card.noContent", { app })} />}
      {card.truncated && <p className="mt-3 type-footnote text-muted-foreground" data-card-truncated>{t("channels:card.truncated", { app })}</p>}
    </div>
  </section>
}

const CUSTOM_EMOJI_PREFIX = "custom:"

function formatReactionLabel(r: Pick<ChanReaction, "emoji" | "emoji_ref">): string {
  if (r.emoji_ref) return emojiLabel(r.emoji_ref)
  const raw = r.emoji?.trim() ?? ""
  if (!raw) return ""
  if (raw.startsWith(CUSTOM_EMOJI_PREFIX)) {
    const inner = raw.slice(CUSTOM_EMOJI_PREFIX.length).trim()
    return inner ? `:${inner}:` : ""
  }
  return raw
}

function reactionGroupKey(r: Pick<ChanReaction, "emoji" | "emoji_ref">, label: string): string {
  if (r.emoji_ref) {
    return r.emoji_ref.kind === "unicode" ? `u:${r.emoji_ref.glyph}` : `c:${r.emoji_ref.key}`
  }
  return `s:${label}`
}

function reactionActorDedupKey(r: ChanReaction, index: number): string {
  const acc = r.actor?.account_id?.trim()
  if (acc) return `a:${acc}`
  const party = r.actor?.party_id?.trim()
  if (party) return `p:${party}`
  const name = r.actor?.name?.trim()
  if (name) return `n:${name}`
  return `i:${index}`
}

const MAX_VISIBLE_REACTION_NAMES = 3

function ReactionPills({ reactions }: { reactions?: ChanReaction[] }) {
  const t = useT()
  if (!reactions?.length) return null
  const grouped = new Map<string, { label: string; names: string[]; actors: Set<string> }>()
  for (let i = 0; i < reactions.length; i += 1) {
    const r = reactions[i]
    const label = formatReactionLabel(r)
    if (!label) continue
    const key = reactionGroupKey(r, label)
    const entry = grouped.get(key) ?? { label, names: [], actors: new Set<string>() }
    const actorKey = reactionActorDedupKey(r, i)
    if (!entry.actors.has(actorKey)) {
      entry.actors.add(actorKey)
      const name = r.actor?.name?.trim()
      if (name && !entry.names.includes(name)) entry.names.push(name)
    }
    grouped.set(key, entry)
  }
  if (!grouped.size) return null
  return (
    <div className="flex flex-wrap gap-1 pt-0.5" data-message-reactions>
      {[...grouped.entries()].map(([key, { label, names, actors }]) => {
        const visible = names.slice(0, MAX_VISIBLE_REACTION_NAMES)
        const hiddenCount = Math.max(0, actors.size - visible.length)
        const sep = t("channels:reactions.nameSeparator")
        const actorSummary = visible.length
          ? (hiddenCount > 0
            ? t("channels:reactions.andMore", { names: visible.join(sep), count: hiddenCount })
            : visible.join(sep))
          : ""
        return (
          <span key={key} title={names.join(", ")} data-reaction-label={label} className="inline-flex max-w-full items-center gap-1 rounded-full bg-muted/80 px-2 py-0.5 type-footnote text-muted-foreground">
            <span>{label}</span>
            {actorSummary && <span data-reaction-actors className="max-w-[20rem] truncate">{actorSummary}</span>}
            {actors.size > 1 && <span className="tabular-nums">{actors.size}</span>}
          </span>
        )
      })}
    </div>
  )
}

/* the Hub's `unavailable` codes → message keys, resolved at render time */
const UNAVAILABLE = {
  purged: "channels:unavailable.purged", folder: "channels:unavailable.folder", sticker: "channels:unavailable.sticker", no_key: "channels:unavailable.noKey",
  disconnected: "channels:unavailable.disconnected", unsupported: "channels:unavailable.unsupported",
} as const
const unavailableKey = (code?: string) => (code && Object.hasOwn(UNAVAILABLE, code) ? UNAVAILABLE[code as keyof typeof UNAVAILABLE] : undefined)

/** Shared by the space's recent messages and the read-only IM conversation. */
/** True when `m` renders a single standalone card whose own frame replaces the outer message bubble. */
export function isStandaloneCardMessage(
  m: Pick<ChanMessage, "text" | "status" | "purged" | "attachments" | "content_v2" | "kind" | "deleted_at">,
): boolean {
  if (m.purged || m.text === null || m.status === "recalled" || m.deleted_at != null || isSystemNoticeRecord(m)) {
    return false
  }
  const validAttachments = Array.isArray(m.attachments)
    ? m.attachments.filter((a) => !!a && typeof a === "object")
    : []
  const renderedMediaCount = validAttachments.filter(isRenderedMedia).length
  if (m.content_v2?.blocks?.length) {
    return (
      m.content_v2.blocks.length === 1
      && m.content_v2.blocks[0]?.type === "card"
      && renderedMediaCount <= collectContentAttachments(m.content_v2).length
    )
  }
  return validAttachments.some((a) => a.type === "card") && renderedMediaCount === 0
}

export function ChannelMessageBody({ message: m, provider }: {
  message: Pick<ChanMessage, "id" | "text" | "status" | "purged" | "attachments" | "open_url" | "open_provider" | "reactions" | "content_v2" | "kind" | "edited_at" | "deleted_at">
  provider?: string | null
}) {
  const t = useT()
  const [viewerIndex, setViewerIndex] = useState<number | null>(null)
  const [previewMap, setPreviewMap] = useState<Record<number, string>>({})
  useEffect(() => { setViewerIndex(null); setPreviewMap({}) }, [m.id])
  const setPreviewFor = useCallback((attIndex: number, url: string | undefined) => {
    setPreviewMap((prev) => {
      if (url === prev[attIndex]) return prev
      const next = { ...prev }
      if (url) next[attIndex] = url
      else delete next[attIndex]
      return next
    })
  }, [])
  const attachments = useMemo(
    () => (Array.isArray(m.attachments) ? m.attachments.filter((a) => a && typeof a === "object") : []),
    [m.attachments],
  )
  const imageEntries = useMemo(() => {
    const out: { attIndex: number; key: string; url: string; name: string }[] = []
    attachments.forEach((a, i) => {
      if (!isRenderedMedia(a) || a.type !== "image") return
      const expected = `/api/chan-messages/${encodeURIComponent(m.id)}/resources/${i}`
      if (a.url !== expected) return
      out.push({ attIndex: i, key: `${m.id}:${i}`, url: expected, name: a.name || t("channels:body.image") })
    })
    return out
  }, [attachments, m.id, t])
  const viewerItems = useMemo<ImageViewerItem[]>(
    () =>
      imageEntries.map((entry) => ({
        key: entry.key,
        name: entry.name,
        src: previewMap[entry.attIndex],
        load: (signal) => readChannelImageUrl(entry.url, signal),
        onDownload: (signal) => downloadChannelResource(entry.url, entry.name, signal),
      })),
    [imageEntries, previewMap],
  )
  const hasV2Blocks = !!m.content_v2?.blocks?.length
  const v2MediaBinding = useMemo(() => {
    const byRef = new Map<AttachmentRef, number>()
    const consumed = new Set<number>()
    if (!hasV2Blocks || !m.content_v2) return { byRef, consumed }
    const mediaIndices: number[] = []
    attachments.forEach((a, i) => {
      if (isRenderedMedia(a)) mediaIndices.push(i)
    })
    const refs = collectContentAttachments(m.content_v2)
    for (let k = 0; k < refs.length && k < mediaIndices.length; k++) {
      const attIndex = mediaIndices[k]
      byRef.set(refs[k], attIndex)
      consumed.add(attIndex)
    }
    return { byRef, consumed }
  }, [hasV2Blocks, m.content_v2, attachments])
  if (m.purged || m.text === null) return <p className="type-body text-muted-foreground" data-message-purged>{t("channels:body.purged")}</p>
  if (m.status === "recalled" || m.deleted_at != null) return <p className="type-body text-muted-foreground" data-message-recalled>{t("channels:body.recalled")}</p>
  const app = providerAppName(m.open_provider ?? provider, m.open_url) || t("channels:word.sourceApp")
  if (isSystemNoticeRecord(m)) {
    const single = hasV2Blocks && m.content_v2!.blocks.length === 1 ? m.content_v2!.blocks[0] : null
    if (single?.type === "unsupported") {
      const label = single.unsupported.title?.trim() || unsupportedCategoryLabel(single.unsupported.category)
      const href = single.unsupported.native_url ? cardLink(single.unsupported.native_url) : null
      return <div className="flex min-w-0 flex-wrap items-center justify-center gap-1.5 type-footnote text-muted-foreground" data-message-system-notice>
        <span className="whitespace-pre-wrap break-words">{label}</span>
        {href && <a href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer" className="inline-flex items-center gap-1 text-blue hover:underline">{t("channels:card.openLink")}<ExternalLinkIcon className="size-3 shrink-0" /></a>}
      </div>
    }
    return <div className="flex min-w-0 flex-col gap-1 type-footnote text-muted-foreground [&_p]:!text-[inherit] [&_p]:!leading-[inherit] [&_p]:!font-[inherit]" data-message-system-notice>
      {hasV2Blocks ? <ContentBlocks content={m.content_v2!} app={app} /> : <span className="whitespace-pre-wrap break-words">{m.text}</span>}
    </div>
  }
  const card = hasV2Blocks ? undefined : attachments.find((a): a is CardAttachment => a.type === "card")
  const media = attachments.filter(isRenderedMedia)
  /* suppress only known stand-in placeholders ("[image]", "[图片]", etc.) when their attachment is rendered */
  const text = m.text && !card && isAttachmentPlaceholder(m.text, media) ? null : m.text
  const rich = !card && !hasV2Blocks && !!text && isRichText(text)
  const galleryIndexByAtt = new Map(imageEntries.map((entry, idx) => [entry.attIndex, idx]))
  const renderMediaAt = (i: number, meta?: Pick<AttachmentRef, "caption" | "transcript">) => {
    const a = attachments[i]
    if (!a || !isRenderedMedia(a)) return null
    const expected = `/api/chan-messages/${encodeURIComponent(m.id)}/resources/${i}`
    const url = a.url === expected ? expected : undefined
    const name = a.name || t(
      a.type === "image"
        ? "channels:body.image"
        : a.kind === "audio"
          ? "channels:body.audio"
          : a.kind === "video"
            ? "channels:body.video"
            : a.kind === "sticker"
              ? "channels:body.sticker"
              : "channels:body.file",
    )
    const why = unavailableKey(a.unavailable)
    const galleryPos = galleryIndexByAtt.get(i)
    const node = (
      <MessageResource
        key={`${m.id}:${i}`}
        url={url}
        name={name}
        image={a.type === "image"}
        unavailable={why ? t(why, { app }) : undefined}
        onPreview={galleryPos !== undefined ? () => setViewerIndex(galleryPos) : undefined}
        onPreviewReady={galleryPos !== undefined ? (u) => setPreviewFor(i, u) : undefined}
      />
    )
    if (!meta?.caption && !meta?.transcript) return node
    return (
      <div key={`${m.id}:${i}`} className="flex min-w-0 flex-col gap-1">
        {node}
        {meta.caption && <div className="px-1 type-footnote text-muted-foreground">{meta.caption}</div>}
        {meta.transcript && <div className="px-1 type-footnote text-foreground/80">{meta.transcript}</div>}
      </div>
    )
  }
  return <div className="flex min-w-0 max-w-full flex-col gap-2" data-channel-body>
    {hasV2Blocks ? (
      <ContentBlocks
        content={m.content_v2!}
        app={app}
        renderAttachment={(att) => {
          const idx = v2MediaBinding.byRef.get(att)
          return idx !== undefined ? renderMediaAt(idx, att) : null
        }}
      />
    ) : card ? <Card card={card} text={m.text} app={app} />
      : rich ? <div className="min-w-0 type-body" data-message-rich><Md text={formatRichText(text ?? "")} /></div>
      : text ? <div className="whitespace-pre-wrap break-words type-body">{text}</div>
      : !media.length && <p className="type-body text-muted-foreground">{m.status === "draft" ? t("channels:body.draftEmpty") : t("channels:body.noText")}</p>}
    {attachments.map((a, i) => {
      if (!isRenderedMedia(a) || v2MediaBinding.consumed.has(i)) return null
      return renderMediaAt(i)
    })}
    {viewerItems.length > 0 && (
      <ImageViewer
        open={viewerIndex !== null}
        onOpenChange={(open) => { if (!open) setViewerIndex(null) }}
        items={viewerItems}
        index={viewerIndex ?? 0}
        onIndexChange={setViewerIndex}
      />
    )}
    {m.edited_at != null && <span className="type-footnote text-tertiary" data-message-edited>{t("channels:body.edited")}</span>}
    <ReactionPills reactions={m.reactions} />
  </div>
}
