/* Unified full-viewport image viewer shared across channel conversations, message attachments,
 * Markdown replies, item outputs, deliveries, and Office previews.
 * Built on Steve's Base UI + affectUI Dialog primitives (affectUI has no dedicated lightbox item). */
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react"
import { Dialog as DialogPrimitive } from "@base-ui/react/dialog"
import { cn } from "cn"
import {
  ChevronLeftIcon,
  ChevronRightIcon,
  DownloadIcon,
  Maximize2Icon,
  RefreshCwIcon,
  XIcon,
  ZoomInIcon,
  ZoomOutIcon,
} from "lucide-react"
import { DialogStyles } from "@/components/ui/dialog"
import { Spinner } from "@/components/ui/spinner"
import { toast } from "@/components/ui/toaster"
import {
  actualSizeTransform,
  canPanImage,
  clampIndex,
  fitTransform,
  formatZoomPercent,
  IMAGE_DRAG_THRESHOLD_PX,
  isAtActualSize,
  isAtFit,
  isAtMaxScale,
  isAtMinScale,
  panByDelta,
  recomputeOnResize,
  stepIndex,
  swipeDirection,
  toggleDoubleClickZoom,
  zoomByStep,
  zoomFromWheel,
  type Size,
  type ViewerTransform,
} from "@/components/image-viewer-model"
import { useT } from "@/i18n"

export type ImageViewerItem = {
  /** Stable key within the gallery. */
  key: string
  /** Image display name and alt text. */
  name: string
  /** Ready-to-render URL (blob URL, Hub file URL, etc.). */
  src?: string
  /** Lazy authenticated loader returning an object URL when `src` is not yet fetched. */
  load?: (signal: AbortSignal) => Promise<string>
  /** Optional secondary metadata (e.g. formatted file size). */
  meta?: string
  /** Direct download URL for `<a download>`. */
  downloadUrl?: string
  /** Custom download handler (for resources fetched with auth headers); receives an AbortSignal cancelled on slide change or close. */
  onDownload?: (signal: AbortSignal) => void | Promise<void>
  /** Sets `crossOrigin="use-credentials"` for authenticated Hub media URLs. */
  authenticated?: boolean
}

export type ImageViewerProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  items: readonly ImageViewerItem[]
  index: number
  onIndexChange: (index: number) => void
  /** Adds `data-file-zoom` on the dialog popup for attachment zoom callers. */
  fileZoom?: boolean
}

const TOOLBAR_BTN =
  "inline-flex h-8 items-center justify-center gap-1 rounded-lg px-2 text-[13px] font-medium text-white/90 transition-colors hover:bg-white/15 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/60 disabled:pointer-events-none disabled:opacity-35"

export function ImageViewer({
  open,
  onOpenChange,
  items,
  index,
  onIndexChange,
  fileZoom = false,
}: ImageViewerProps) {
  const safeIndex = clampIndex(index, items.length)
  const active = open && items.length > 0
  return (
    <DialogPrimitive.Root open={active} onOpenChange={onOpenChange}>
      {active && (
        <DialogPrimitive.Portal>
          <DialogStyles />
          <DialogPrimitive.Viewport
            data-slot="dialog-viewport"
            data-image-viewer-viewport
            className="ui-dlgc"
          >
            <DialogPrimitive.Popup
              data-slot="dialog-content"
              data-image-viewer
              data-file-zoom={fileZoom ? "" : undefined}
              className="ui-dlgc__panel flex flex-col outline-none"
            >
              <ImageViewerBody
                items={items}
                index={safeIndex}
                onIndexChange={onIndexChange}
                onClose={() => onOpenChange(false)}
              />
            </DialogPrimitive.Popup>
          </DialogPrimitive.Viewport>
        </DialogPrimitive.Portal>
      )}
    </DialogPrimitive.Root>
  )
}

function ImageViewerBody({
  items,
  index,
  onIndexChange,
  onClose,
}: {
  items: readonly ImageViewerItem[]
  index: number
  onIndexChange: (index: number) => void
  onClose: () => void
}) {
  const t = useT()
  const item = items[index] ?? items[0]
  const many = items.length > 1
  const stageRef = useRef<HTMLDivElement>(null)
  const imgRef = useRef<HTMLImageElement>(null)
  const stripRef = useRef<HTMLDivElement>(null)
  const [stage, setStage] = useState<Size | null>(null)
  const [natural, setNatural] = useState<Size | null>(null)
  const [transform, setTransform] = useState<ViewerTransform>(() => fitTransform(null, null))
  const [loadedSrc, setLoadedSrc] = useState<string | undefined>(item.src)
  const [loading, setLoading] = useState(!item.src && !!item.load)
  const [error, setError] = useState("")
  const [attempt, setAttempt] = useState(0)
  const [dragging, setDragging] = useState(false)
  const [downloading, setDownloading] = useState(false)
  const [downloadError, setDownloadError] = useState("")

  /* Drag/swipe gesture tracking (kept in refs so pointermove stays allocation-light). */
  const gestureRef = useRef<{
    pointerId: number
    startX: number
    startY: number
    lastX: number
    lastY: number
    panning: boolean
    captured: boolean
    startedOnStage: boolean
  } | null>(null)
  const didDragRef = useRef(false)
  const lastPointerDownOnStageRef = useRef(false)
  const downloadAbortRef = useRef<AbortController | null>(null)
  const loadRef = useRef(item.load)
  loadRef.current = item.load
  const hasLoader = !!item.load
  const stateRef = useRef({ transform, natural, stage })
  stateRef.current = { transform, natural, stage }

  /* Measure the stage container and keep fit/pan responsive to window resizes. */
  useLayoutEffect(() => {
    const el = stageRef.current
    if (!el) return
    const measure = () => {
      const rect = el.getBoundingClientRect()
      if (rect.width > 0 && rect.height > 0) {
        setStage((prev) =>
          prev && Math.abs(prev.w - rect.width) < 0.5 && Math.abs(prev.h - rect.height) < 0.5
            ? prev
            : { w: rect.width, h: rect.height },
        )
      }
    }
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])

  /* Reset viewport transform, gestures, and in-flight downloads whenever the active slide changes or user retries. */
  useEffect(() => {
    setNatural(null)
    setError("")
    setDownloadError("")
    setDragging(false)
    gestureRef.current = null
    didDragRef.current = false
    lastPointerDownOnStageRef.current = false
    setTransform(fitTransform(null, stateRef.current.stage))
  }, [item.key, attempt])

  /* Abort any in-flight custom download when switching slides or closing the viewer. */
  useEffect(() => {
    setDownloading(false)
    return () => {
      downloadAbortRef.current?.abort()
      downloadAbortRef.current = null
    }
  }, [item.key])

  /* Resolve either the direct `src` or the lazy `load` blob URL for the current slide. */
  useEffect(() => {
    if (item.src) {
      setLoadedSrc(item.src)
      setLoading(false)
      setError("")
      return
    }
    if (!hasLoader || !loadRef.current) {
      setLoadedSrc(undefined)
      setLoading(false)
      setError(t("common:imageViewer.loadFailed"))
      return
    }
    const controller = new AbortController()
    let ownedUrl: string | undefined
    setLoadedSrc(undefined)
    setLoading(true)
    setError("")
    loadRef
      .current(controller.signal)
      .then(
        (url) => {
          if (controller.signal.aborted) {
            URL.revokeObjectURL(url)
            return
          }
          ownedUrl = url
          setLoadedSrc(url)
          setLoading(false)
        },
        (e: unknown) => {
          if (controller.signal.aborted) return
          setLoading(false)
          setError(e instanceof Error && e.message ? e.message : t("common:imageViewer.loadFailed"))
        },
      )
    return () => {
      controller.abort()
      if (ownedUrl) URL.revokeObjectURL(ownedUrl)
    }
  }, [item.key, item.src, hasLoader, attempt, t])

  /* Recompute fit scale / clamp pan synchronously before paint whenever natural dimensions or stage size change. */
  useLayoutEffect(() => {
    setTransform((prev) => recomputeOnResize(prev, natural, stage))
  }, [natural, stage])

  /* Catch already-cached images that decoded before React attached onLoad. */
  useLayoutEffect(() => {
    const img = imgRef.current
    if (img && img.complete && img.naturalWidth > 0 && img.naturalHeight > 0) {
      setNatural({ w: img.naturalWidth, h: img.naturalHeight })
    }
  }, [loadedSrc])

  /* Keep the active thumbnail centered in the strip when navigating multi-image messages. */
  useEffect(() => {
    stripRef.current
      ?.querySelector<HTMLElement>(`[data-image-viewer-thumb="${index}"]`)
      ?.scrollIntoView({ block: "nearest", inline: "center" })
  }, [index])

  const go = useCallback(
    (delta: -1 | 1) => {
      const next = stepIndex(index, delta, items.length)
      if (next !== index) onIndexChange(next)
    },
    [index, items.length, onIndexChange],
  )

  const zoomIn = useCallback(() => {
    setTransform((prev) => zoomByStep(prev, "in", stateRef.current.natural, stateRef.current.stage))
  }, [])
  const zoomOut = useCallback(() => {
    setTransform((prev) => zoomByStep(prev, "out", stateRef.current.natural, stateRef.current.stage))
  }, [])
  const toActual = useCallback(() => {
    setTransform(actualSizeTransform())
  }, [])
  const toFit = useCallback(() => {
    setTransform(fitTransform(stateRef.current.natural, stateRef.current.stage))
  }, [])

  /* Non-passive wheel listener so scrolling zooms smoothly around the cursor without scrolling the page behind. */
  useEffect(() => {
    const el = stageRef.current
    if (!el) return
    const onWheel = (e: WheelEvent) => {
      e.preventDefault()
      const rect = el.getBoundingClientRect()
      const anchor = {
        x: e.clientX - (rect.left + rect.width / 2),
        y: e.clientY - (rect.top + rect.height / 2),
      }
      setTransform((prev) =>
        zoomFromWheel(prev, e.deltaY, stateRef.current.natural, stateRef.current.stage, anchor),
      )
    }
    el.addEventListener("wheel", onWheel, { passive: false })
    return () => el.removeEventListener("wheel", onWheel)
  }, [])

  /* Keyboard controls: Left/Right switch images, +/- zoom, 0 fit, 1 actual size (Escape handled by Base UI Dialog). */
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey) return
      if (e.target instanceof HTMLElement && e.target.closest("input, textarea, [contenteditable]")) return
      if (e.key === "ArrowLeft" && many) {
        e.preventDefault()
        e.stopPropagation()
        go(-1)
      } else if (e.key === "ArrowRight" && many) {
        e.preventDefault()
        e.stopPropagation()
        go(1)
      } else if (e.key === "+" || e.key === "=" || e.code === "NumpadAdd") {
        e.preventDefault()
        zoomIn()
      } else if (e.key === "-" || e.key === "_" || e.code === "NumpadSubtract") {
        e.preventDefault()
        zoomOut()
      } else if (e.key === "0") {
        e.preventDefault()
        toFit()
      } else if (e.key === "1") {
        e.preventDefault()
        toActual()
      }
    }
    document.addEventListener("keydown", onKeyDown, true)
    return () => document.removeEventListener("keydown", onKeyDown, true)
  }, [many, go, zoomIn, zoomOut, toFit, toActual])

  const pannable = canPanImage(natural, transform.scale, stage)
  const atFit = isAtFit(transform, natural, stage)
  const atActual = isAtActualSize(transform)
  const atMin = isAtMinScale(transform, natural, stage)
  const atMax = isAtMaxScale(transform)

  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return
    if ((e.target as Element | null)?.closest("button, a")) return
    didDragRef.current = false
    const startedOnStage = e.target === stageRef.current
    lastPointerDownOnStageRef.current = startedOnStage
    const shouldTrack = pannable || (many && e.pointerType !== "mouse")
    if (!shouldTrack) return
    /* Defer pointer capture until travel crosses IMAGE_DRAG_THRESHOLD_PX so plain clicks and
     * double-clicks on a zoomed image stay targeted on <img> instead of retargeting to stageRef. */
    gestureRef.current = {
      pointerId: e.pointerId,
      startX: e.clientX,
      startY: e.clientY,
      lastX: e.clientX,
      lastY: e.clientY,
      panning: pannable,
      captured: false,
      startedOnStage,
    }
  }

  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const g = gestureRef.current
    if (!g || g.pointerId !== e.pointerId) return
    const totalDx = e.clientX - g.startX
    const totalDy = e.clientY - g.startY
    if (!didDragRef.current) {
      if (Math.hypot(totalDx, totalDy) < IMAGE_DRAG_THRESHOLD_PX) return
      didDragRef.current = true
      if (g.panning) {
        g.captured = true
        setDragging(true)
        try {
          e.currentTarget.setPointerCapture(e.pointerId)
        } catch {
          /* Ignore detached or synthetic pointers that do not support capture. */
        }
      }
    }
    if (g.panning) {
      const dx = e.clientX - g.lastX
      const dy = e.clientY - g.lastY
      g.lastX = e.clientX
      g.lastY = e.clientY
      setTransform((prev) => panByDelta(prev, { x: dx, y: dy }, stateRef.current.natural, stateRef.current.stage))
    }
  }

  const endPointer = (e: React.PointerEvent<HTMLDivElement>) => {
    const g = gestureRef.current
    if (!g || g.pointerId !== e.pointerId) return
    gestureRef.current = null
    if (g.captured) {
      setDragging(false)
      if (e.currentTarget.hasPointerCapture(e.pointerId)) {
        e.currentTarget.releasePointerCapture(e.pointerId)
      }
    }
    if (!g.panning && many && e.type === "pointerup") {
      const dir = swipeDirection(e.clientX - g.startX, e.clientY - g.startY)
      if (dir !== 0) {
        didDragRef.current = true
        go(dir)
      }
    }
  }

  const onStageClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const dragged = didDragRef.current
    const startedOnStage = lastPointerDownOnStageRef.current
    didDragRef.current = false
    lastPointerDownOnStageRef.current = false
    if (dragged) return
    if (e.target === stageRef.current && startedOnStage) onClose()
  }

  const onImageDoubleClick = (e: React.MouseEvent<HTMLImageElement>) => {
    e.stopPropagation()
    const el = stageRef.current
    const anchor = el
      ? {
          x: e.clientX - (el.getBoundingClientRect().left + el.getBoundingClientRect().width / 2),
          y: e.clientY - (el.getBoundingClientRect().top + el.getBoundingClientRect().height / 2),
        }
      : { x: 0, y: 0 }
    setTransform((prev) =>
      toggleDoubleClickZoom(prev, stateRef.current.natural, stateRef.current.stage, anchor),
    )
  }

  const runDownload = async () => {
    if (!item.onDownload || downloading) return
    downloadAbortRef.current?.abort()
    const controller = new AbortController()
    downloadAbortRef.current = controller
    setDownloading(true)
    setDownloadError("")
    try {
      await item.onDownload(controller.signal)
    } catch (e: unknown) {
      if (controller.signal.aborted) return
      const msg = e instanceof Error && e.message ? e.message : t("common:imageViewer.downloadFailed")
      setDownloadError(msg)
      toast.error(msg)
    } finally {
      if (downloadAbortRef.current === controller) {
        downloadAbortRef.current = null
        setDownloading(false)
      }
    }
  }

  const displayName = item.name || t("common:imageViewer.unnamed")
  const measured = !!natural && !!stage

  return (
    <>
      <header
        className="z-10 flex shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-white/10 bg-black/55 px-3 py-2 text-white backdrop-blur-md sm:px-4"
        data-image-viewer-bar
      >
        <div className="flex min-w-0 flex-1 items-baseline gap-2">
          <DialogPrimitive.Title
            className="min-w-0 truncate text-[14px] font-medium text-white"
            title={displayName}
          >
            {displayName}
          </DialogPrimitive.Title>
          {item.meta && (
            <span className="hidden shrink-0 text-[12px] text-white/60 sm:inline">{item.meta}</span>
          )}
          {many && (
            <span
              className="shrink-0 rounded-full bg-white/12 px-2 py-0.5 text-[12px] tabular-nums text-white/90"
              data-image-viewer-count
            >
              {index + 1} / {items.length}
            </span>
          )}
        </div>

        <div className="flex shrink-0 items-center gap-0.5">
          <button
            type="button"
            className={TOOLBAR_BTN}
            onClick={zoomOut}
            disabled={!loadedSrc || atMin}
            aria-label={t("common:imageViewer.zoomOut")}
            title={t("common:imageViewer.zoomOut")}
            data-image-viewer-zoom-out
          >
            <ZoomOutIcon className="size-4" />
          </button>
          <span
            className="min-w-[46px] text-center text-[12px] tabular-nums text-white/85"
            data-image-viewer-scale
          >
            {formatZoomPercent(transform.scale)}
          </span>
          <button
            type="button"
            className={TOOLBAR_BTN}
            onClick={zoomIn}
            disabled={!loadedSrc || atMax}
            aria-label={t("common:imageViewer.zoomIn")}
            title={t("common:imageViewer.zoomIn")}
            data-image-viewer-zoom-in
          >
            <ZoomInIcon className="size-4" />
          </button>
          <span className="mx-1 h-4 w-px bg-white/15" aria-hidden />
          <button
            type="button"
            className={cn(TOOLBAR_BTN, "tabular-nums", atActual && "bg-white/20 text-white")}
            aria-pressed={atActual}
            disabled={!loadedSrc}
            onClick={toActual}
            aria-label={t("common:imageViewer.actualSizeLabel")}
            title={t("common:imageViewer.actualSizeLabel")}
            data-image-viewer-actual
          >
            {t("common:imageViewer.actualSize")}
          </button>
          <button
            type="button"
            className={cn(TOOLBAR_BTN, atFit && "bg-white/20 text-white")}
            aria-pressed={atFit}
            disabled={!loadedSrc}
            onClick={toFit}
            aria-label={t("common:imageViewer.fit")}
            title={t("common:imageViewer.fit")}
            data-image-viewer-fit
          >
            <Maximize2Icon className="size-3.5" />
            <span className="hidden sm:inline">{t("common:imageViewer.fit")}</span>
          </button>

          {item.onDownload ? (
            <>
              <span className="mx-1 h-4 w-px bg-white/15" aria-hidden />
              <button
                type="button"
                className={TOOLBAR_BTN}
                disabled={downloading}
                onClick={() => void runDownload()}
                aria-label={t("common:imageViewer.download")}
                title={t("common:imageViewer.download")}
                data-image-viewer-download
              >
                {downloading ? <Spinner className="size-3.5" /> : <DownloadIcon className="size-4" />}
                <span className="hidden sm:inline">{t("common:imageViewer.download")}</span>
              </button>
            </>
          ) : item.downloadUrl ? (
            <>
              <span className="mx-1 h-4 w-px bg-white/15" aria-hidden />
              <a
                href={item.downloadUrl}
                download={displayName}
                className={TOOLBAR_BTN}
                aria-label={t("common:imageViewer.download")}
                title={t("common:imageViewer.download")}
                data-image-viewer-download
              >
                <DownloadIcon className="size-4" />
                <span className="hidden sm:inline">{t("common:imageViewer.download")}</span>
              </a>
            </>
          ) : null}

          <span className="mx-1 h-4 w-px bg-white/15" aria-hidden />
          <DialogPrimitive.Close
            className={TOOLBAR_BTN}
            aria-label={t("common:action.close")}
            title={t("common:action.close")}
            data-image-viewer-close
          >
            <XIcon className="size-4" />
          </DialogPrimitive.Close>
        </div>
      </header>

      <div
        ref={stageRef}
        data-image-viewer-stage
        className={cn(
          "relative flex min-h-0 flex-1 select-none items-center justify-center overflow-hidden touch-none",
          pannable ? (dragging ? "cursor-grabbing" : "cursor-grab") : "cursor-default",
        )}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={endPointer}
        onPointerCancel={endPointer}
        onClick={onStageClick}
      >
        {loading && (
          <div role="status" className="flex items-center gap-2 text-[13px] text-white/80">
            <Spinner className="size-4" />
            <span>{t("common:state.loading")}</span>
          </div>
        )}

        {!loading && error && (
          <div
            role="alert"
            className="flex flex-col items-center gap-3 rounded-xl bg-black/60 px-5 py-4 text-center text-[13px] text-white/90"
            data-image-viewer-error
          >
            <span>{error}</span>
            {item.load && (
              <button
                type="button"
                className={cn(TOOLBAR_BTN, "border border-white/20 bg-white/10")}
                onClick={() => setAttempt((n) => n + 1)}
              >
                <RefreshCwIcon className="size-3.5" />
                {t("common:action.retry")}
              </button>
            )}
          </div>
        )}

        {!loading && !error && loadedSrc && (
          <img
            ref={imgRef}
            key={`${item.key}:${loadedSrc}`}
            src={loadedSrc}
            alt={displayName}
            draggable={false}
            crossOrigin={item.authenticated ? "use-credentials" : undefined}
            data-image-viewer-img
            onDoubleClick={onImageDoubleClick}
            onLoad={(e) => {
              const img = e.currentTarget
              if (img.naturalWidth > 0 && img.naturalHeight > 0) {
                setNatural({ w: img.naturalWidth, h: img.naturalHeight })
              }
            }}
            onError={() => setError(t("common:imageViewer.loadFailed"))}
            className={cn(
              "block rounded-sm shadow-2xl will-change-transform",
              !measured && "max-h-[calc(100%-64px)] max-w-[calc(100%-64px)] object-contain",
            )}
            style={
              measured
                ? {
                    width: natural.w,
                    height: natural.h,
                    maxWidth: "none",
                    maxHeight: "none",
                    transform: `translate3d(${transform.pan.x}px, ${transform.pan.y}px, 0) scale(${transform.scale})`,
                    transformOrigin: "center center",
                  }
                : undefined
            }
          />
        )}

        {many && (
          <>
            <button
              type="button"
              disabled={index === 0}
              onClick={(e) => {
                e.stopPropagation()
                go(-1)
              }}
              aria-label={t("common:imageViewer.prev")}
              title={t("common:imageViewer.prev")}
              data-image-viewer-prev
              className="absolute left-3 top-1/2 z-10 inline-flex size-10 -translate-y-1/2 items-center justify-center rounded-full bg-black/55 text-white backdrop-blur-md transition-opacity hover:bg-black/75 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/60 disabled:pointer-events-none disabled:opacity-0 sm:left-4"
            >
              <ChevronLeftIcon className="size-5" />
            </button>
            <button
              type="button"
              disabled={index === items.length - 1}
              onClick={(e) => {
                e.stopPropagation()
                go(1)
              }}
              aria-label={t("common:imageViewer.next")}
              title={t("common:imageViewer.next")}
              data-image-viewer-next
              className="absolute right-3 top-1/2 z-10 inline-flex size-10 -translate-y-1/2 items-center justify-center rounded-full bg-black/55 text-white backdrop-blur-md transition-opacity hover:bg-black/75 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/60 disabled:pointer-events-none disabled:opacity-0 sm:right-4"
            >
              <ChevronRightIcon className="size-5" />
            </button>
          </>
        )}
        {downloadError && (
          <div
            role="alert"
            data-image-viewer-download-error
            onClick={(e) => e.stopPropagation()}
            className="absolute bottom-4 left-1/2 z-20 flex max-w-[calc(100%-2rem)] -translate-x-1/2 items-center gap-2 rounded-lg border border-red-400/35 bg-black/80 px-3.5 py-2 text-[13px] text-white backdrop-blur-md"
          >
            <span className="min-w-0 break-words">{downloadError}</span>
            <button
              type="button"
              onClick={() => setDownloadError("")}
              aria-label={t("common:action.close")}
              className="inline-flex size-6 shrink-0 items-center justify-center rounded text-white/75 hover:bg-white/15 hover:text-white focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-white/60"
            >
              <XIcon className="size-3.5" />
            </button>
          </div>
        )}
      </div>

      {many && (
        <div
          ref={stripRef}
          data-image-viewer-strip
          className="z-10 shrink-0 overflow-x-auto border-t border-white/10 bg-black/55 px-4 py-2 pb-[max(0.5rem,env(safe-area-inset-bottom))] backdrop-blur-md"
        >
          <div className="mx-auto flex w-max items-center gap-2">
            {items.map((it, n) => (
              <button
                key={it.key}
                type="button"
                onClick={() => onIndexChange(n)}
                aria-current={n === index}
                aria-label={t("common:imageViewer.thumb", { n: n + 1, name: it.name || t("common:imageViewer.unnamed") })}
                data-image-viewer-thumb={n}
                className={cn(
                  "flex h-11 w-14 shrink-0 items-center justify-center overflow-hidden rounded-md border-2 bg-white/10 transition-opacity",
                  n === index ? "border-white opacity-100" : "border-transparent opacity-55 hover:opacity-90",
                )}
              >
                {it.src ? (
                  <img
                    src={it.src}
                    alt=""
                    loading="lazy"
                    crossOrigin={it.authenticated ? "use-credentials" : undefined}
                    className="size-full object-cover"
                  />
                ) : (
                  <span className="text-[11px] tabular-nums text-white/80">{n + 1}</span>
                )}
              </button>
            ))}
          </div>
        </div>
      )}
    </>
  )
}
