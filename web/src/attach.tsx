/* Attachments: upload state for a composer, and how attached files look wherever a message shows
 * (chat bubbles, item comments, session transcripts). Images preview and zoom; other files are a chip that downloads. */
import { useEffect, useState, useSyncExternalStore } from "react"
import { DownloadIcon, FileArchiveIcon, FileIcon, FileTextIcon, XIcon } from "lucide-react"
import { cn } from "cn"
import { api, fileUrl, type RFile } from "@/api"
import { Attachment, AttachmentAction, AttachmentActions, AttachmentContent, AttachmentDescription, AttachmentMedia, AttachmentTitle, AttachmentTrigger } from "@/components/ui/attachment"
import { ImageViewer, type ImageViewerItem } from "@/components/image-viewer"
import { Spinner } from "@/components/ui/spinner"
import { t, useT } from "@/i18n"

export const MAX_FILE = 20 * 1024 * 1024, MAX_FILES = 10
export const ACCEPT = "image/png,image/jpeg,image/gif,image/webp,application/pdf,application/zip,.zip,.docx,.xlsx,.pptx,.epub,.pdf,.txt,.log,.md,.csv,.json,.yaml,.yml,.xml,text/*"
const IMG = ["image/png", "image/jpeg", "image/gif", "image/webp"]
export const isImage = (mime: string) => IMG.includes(mime.split(";")[0])
export const size = (n: number) => (n >= 1024 * 1024 ? (n / 1024 / 1024).toFixed(1) + " MB" : Math.max(1, Math.round(n / 1024)) + " KB")

/* ── composer side ── */
export type Pending = { key: string; name: string; mime: string; size: number; preview?: string; file?: RFile; error?: string }
let seq = 0
type UploadState = { list: Pending[]; listeners: Set<() => void> }
const drafts = new Map<string, UploadState>()
const stamp = () => { const d = new Date(), p = (x: number) => String(x).padStart(2, "0"); return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}` }
/** files picked, pasted or dropped: uploaded right away, sent by id with the message */
export function useUploads(initial: RFile[] = [], draftKey?: string, onReady?: (files: RFile[]) => void) {
  const [state] = useState<UploadState>(() => {
    const saved = draftKey ? drafts.get(draftKey) : undefined
    if (saved) return saved
    const created = { list: initial.map((f) => ({ key: "u" + ++seq, name: f.name, mime: f.mime, size: f.size, file: f })), listeners: new Set<() => void>() }
    if (draftKey) drafts.set(draftKey, created)
    return created
  })
  const list = useSyncExternalStore((f) => { state.listeners.add(f); return () => { state.listeners.delete(f) } }, () => state.list)
  const live = { get current() { return state.list } }
  const setList = (update: Pending[] | ((list: Pending[]) => Pending[])) => {
    state.list = typeof update === "function" ? update(state.list) : update
    onReady?.(state.list.flatMap((p) => p.file ? [p.file] : []))
    state.listeners.forEach((f) => f())
  }
  /* A keyed composer's upload can finish while its page is closed; preserve that upload and its preview. */
  useEffect(() => () => { if (!draftKey) for (const p of state.list) if (p.preview) URL.revokeObjectURL(p.preview) }, [])
  const patch = (key: string, p: Partial<Pending>) => setList((xs) => xs.map((x) => (x.key === key ? { ...x, ...p } : x)))
  const add = (fs: File[] | FileList) => {
    const room = MAX_FILES - live.current.length
    const picked = [...fs].slice(0, Math.max(0, room)).map((f) => {
      /* a pasted screenshot is always "image.png": give it a name that says when */
      const name = /^image\.(png|jpe?g|gif|webp)$/i.test(f.name) ? t("shell:attach.screenshotName", { stamp: stamp(), ext: f.name.split(".").pop() }) : f.name || "file"
      const p: Pending = { key: "u" + ++seq, name, mime: f.type, size: f.size, preview: isImage(f.type) ? URL.createObjectURL(f) : undefined }
      if (f.size > MAX_FILE) p.error = t("shell:attach.tooLarge", { mb: MAX_FILE / 1024 / 1024 })
      return { p, f }
    })
    if (!picked.length) return
    setList((xs) => [...xs, ...picked.map((x) => x.p)])
    for (const { p, f } of picked) if (!p.error) api.upload(f, p.name).then((r) => patch(p.key, { file: r, name: r.name, mime: r.mime }), (e) => patch(p.key, { error: (e as Error).message }))
  }
  /** files already uploaded (a withdrawn queued message going back into the composer) */
  const put = (fs: RFile[]) => setList((xs) => [...xs, ...fs.filter((f) => !xs.some((x) => x.file?.id === f.id)).map((f) => ({ key: "u" + ++seq, name: f.name, mime: f.mime, size: f.size, file: f }))])
  const remove = (key: string) => setList((xs) => { const x = xs.find((y) => y.key === key); if (x?.preview) URL.revokeObjectURL(x.preview); return xs.filter((y) => y.key !== key) })
  const clear = () => { for (const p of live.current) if (p.preview) URL.revokeObjectURL(p.preview); setList([]) }
  const uploading = list.some((p) => !p.file && !p.error)
  const ready = list.filter((p) => p.file).map((p) => p.file!)
  return { list, add, put, remove, clear, uploading, ready }
}

/** thumbnails in the composer, each removable before sending (image thumbnails click to inspect) */
export function PendingList({ list, onRemove }: { list: Pending[]; onRemove: (key: string) => void }) {
  const t = useT()
  const [viewerIndex, setViewerIndex] = useState<number | null>(null)
  const previewItems: { key: string; item: ImageViewerItem }[] = []
  for (const p of list) {
    const src = p.preview ?? (p.file && isImage(p.file.mime) ? fileUrl(p.file.id) : undefined)
    if (!src) continue
    previewItems.push({
      key: p.key,
      item: {
        key: p.key,
        name: p.name,
        src,
        meta: size(p.size),
        downloadUrl: p.file ? fileUrl(p.file.id, true) : undefined,
      },
    })
  }
  const indexByKey = new Map(previewItems.map((entry, idx) => [entry.key, idx]))
  return (
    <div className="flex flex-wrap gap-2" data-attachments>
      {list.map((p) => {
        const imgIdx = indexByKey.get(p.key)
        return (
          <Attachment key={p.key} size="xs" state={p.error ? "error" : p.file ? "done" : "uploading"} className="max-w-[220px] pr-1" data-pending-file={p.file?.id ?? ""} data-state-label={p.error ? "error" : p.file ? "done" : "uploading"}>
            {imgIdx !== undefined && <AttachmentTrigger className="cursor-zoom-in" aria-label={t("shell:attach.zoom", { name: p.name })} onClick={() => setViewerIndex(imgIdx)} />}
            <AttachmentMedia variant={p.preview ? "image" : "icon"}>{p.preview ? <img src={p.preview} alt={p.name} /> : !p.file && !p.error ? <Spinner /> : <KindIcon mime={p.mime} />}</AttachmentMedia>
            <AttachmentContent><AttachmentTitle>{p.name}</AttachmentTitle><AttachmentDescription>{p.error ?? (p.file ? size(p.size) : t("shell:attach.uploading"))}</AttachmentDescription></AttachmentContent>
            <AttachmentActions><AttachmentAction aria-label={t("shell:attach.remove", { name: p.name })} onClick={() => onRemove(p.key)} data-remove-file><XIcon /></AttachmentAction></AttachmentActions>
          </Attachment>
        )
      })}
      {previewItems.length > 0 && (
        <ImageViewer
          open={viewerIndex !== null}
          onOpenChange={(o) => { if (!o) setViewerIndex(null) }}
          items={previewItems.map((entry) => entry.item)}
          index={viewerIndex ?? 0}
          onIndexChange={setViewerIndex}
          fileZoom
        />
      )}
    </div>
  )
}

/* ── message side ── */
function KindIcon({ mime, className }: { mime: string; className?: string }) {
  const I = mime.startsWith("text/") ? FileTextIcon : mime === "application/zip" ? FileArchiveIcon : FileIcon
  return <I className={className} strokeWidth={1.5} />
}
/** attached files of one message: image previews (click to zoom) and download chips */
export function Files({ files, align = "start", className }: { files?: RFile[] | null; align?: "start" | "end"; className?: string }) {
  const [viewerIndex, setViewerIndex] = useState<number | null>(null), t = useT()
  const xs = (files ?? []).filter((f) => f && typeof f === "object" && f.id)
  if (!xs.length) return null
  const imgs = xs.filter((f) => isImage(f.mime)), rest = xs.filter((f) => !isImage(f.mime))
  return (
    <div className={cn("flex flex-col gap-1.5", align === "end" ? "items-end" : "items-start", className)} data-files>
      {imgs.length > 0 && <div className={cn("flex flex-wrap gap-1.5", align === "end" && "justify-end")}>
        {imgs.map((f, idx) => (
          <button key={f.id} type="button" onClick={() => setViewerIndex(idx)} aria-label={t("shell:attach.zoom", { name: f.name })} data-file-image={f.id}
            className="cursor-zoom-in overflow-hidden rounded-xl border bg-muted outline-none focus-visible:ring-2 focus-visible:ring-ring/40">
            <img src={fileUrl(f.id)} alt={f.name} loading="lazy" className="block max-h-48 max-w-[min(320px,70vw)] object-contain" />
          </button>
        ))}
      </div>}
      {rest.length > 0 && <div className={cn("flex flex-wrap gap-1.5", align === "end" && "justify-end")}>
        {rest.map((f) => (
          <a key={f.id} href={fileUrl(f.id, true)} download={f.name} data-file-chip={f.id} className="inline-flex h-8 max-w-[260px] items-center gap-1.5 rounded-full border bg-card px-2.5 type-footnote hover:bg-muted">
            <KindIcon mime={f.mime} className="size-3.5 shrink-0 text-muted-foreground" /><span className="min-w-0 truncate">{f.name}</span><span className="shrink-0 text-muted-foreground">{size(f.size)}</span><DownloadIcon className="size-3.5 shrink-0 text-muted-foreground" />
          </a>
        ))}
      </div>}
      {imgs.length > 0 && (
        <ImageViewer
          open={viewerIndex !== null}
          onOpenChange={(o) => { if (!o) setViewerIndex(null) }}
          items={imgs.map((f) => ({
            key: f.id,
            name: f.name,
            src: fileUrl(f.id),
            meta: size(f.size),
            downloadUrl: fileUrl(f.id, true),
          }))}
          index={viewerIndex ?? 0}
          onIndexChange={setViewerIndex}
          fileZoom
        />
      )}
    </div>
  )
}
