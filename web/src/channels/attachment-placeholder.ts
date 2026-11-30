/* Known platform text stand-ins for an attachment message: suppressed ONLY when the corresponding attachment type is
 * actually rendered next to it (#717 #3). Non-placeholder bracketed words like "[OK]" or "[TODO]", or "[video]" beside
 * an unrendered video attachment, stay visible. */
import type { MediaAttachment } from "../api/channel-content.ts"
import { t } from "../i18n/index.ts"

export function isRenderedMedia(a: { type?: string } | null | undefined): a is MediaAttachment {
  return !!a && (a.type === "image" || a.type === "file")
}

const ph = (k: "image" | "file" | "audio" | "audioAlt" | "video" | "sticker") =>
  t(`channels:body.placeholders.${k}`, { lng: "zh-CN" })

export function isAttachmentPlaceholder(text: string, rendered: readonly MediaAttachment[]): boolean {
  if (!rendered.length) return false
  const trimmed = text.trim()
  if (!trimmed.startsWith("[") || !trimmed.endsWith("]")) return false
  const inner = trimmed.slice(1, -1).trim().toLowerCase()
  if (!inner) return false

  if (inner === "image" || inner === ph("image")) return rendered.some((a) => a.type === "image")
  if (inner === "file" || inner === ph("file")) {
    return rendered.some((a) => a.type === "file" && a.kind !== "audio" && a.kind !== "video" && a.kind !== "sticker")
  }
  if (inner === "audio" || inner === ph("audio") || inner === ph("audioAlt")) {
    return rendered.some((a) => a.type === "file" && a.kind === "audio")
  }
  if (inner === "video" || inner === "media" || inner === ph("video")) {
    return rendered.some((a) => a.type === "file" && a.kind === "video")
  }
  if (inner === "sticker" || inner === ph("sticker")) {
    return rendered.some((a) => a.type === "file" && a.kind === "sticker")
  }
  return false
}
