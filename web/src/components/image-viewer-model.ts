/* Pure math and state transitions for the unified ImageViewer: fit-to-viewport scaling, cursor-anchored
 * wheel/button zoom, bounded pan clamping, double-click zoom toggling, and gallery index stepping.
 * Zero DOM/React dependencies so every invariant is unit-tested directly under node:test. */

/** Minimum zoom relative to the image's natural pixels (10%), lowered further if a very large image needs less to fit. */
export const IMAGE_ZOOM_MIN = 0.1
/** Maximum zoom relative to the image's natural pixels (800%). */
export const IMAGE_ZOOM_MAX = 8
/** Multiplicative zoom step per toolbar click or keyboard +/- press (25%). */
export const IMAGE_ZOOM_STEP = 1.25
/** Double-click zoom target when the image already fits at 1:1. */
export const IMAGE_DOUBLE_CLICK_ZOOM = 2
/** Exponential scale sensitivity for wheel/trackpad deltaY. */
export const IMAGE_WHEEL_SENSITIVITY = 0.0018
/** Per-event wheel delta cap so fast trackpad flicks stay controllable. */
export const IMAGE_WHEEL_DELTA_CAP = 180
/** Visual breathing margin (px) kept around the image when fitting to the stage or clamping pan edges. */
export const IMAGE_FIT_PADDING_PX = 32
/** Cap initial fit upscale at 1:1 so small screenshots/icons stay crisp instead of blurring across the viewport. */
export const IMAGE_FIT_MAX_UPSCALE = 1
/** Pointer travel (px) before a press is treated as a pan drag rather than a backdrop click. */
export const IMAGE_DRAG_THRESHOLD_PX = 4
/** Minimum horizontal swipe (px) to switch images when not zoomed in. */
export const IMAGE_SWIPE_THRESHOLD_PX = 50
/** Horizontal-to-vertical ratio required for a swipe gesture to switch images. */
export const IMAGE_SWIPE_AXIS_RATIO = 1.5
/** Relative tolerance (1%) when comparing zoom scales across both normal and ultra-tall/wide images. */
export const IMAGE_SCALE_REL_EPSILON = 0.01
/** Absolute tolerance floor for scale comparisons near very small fit ratios. */
export const IMAGE_SCALE_ABS_EPSILON = 1e-4

/** Scale tolerance proportional to `target` so tiny fit ratios never collapse distinct zoom steps. */
export function scaleEpsilon(target: number): number {
  return Math.max(IMAGE_SCALE_ABS_EPSILON, Math.abs(target) * IMAGE_SCALE_REL_EPSILON)
}

export type Size = { w: number; h: number }
export type Point = { x: number; y: number }
export type ViewerMode = "fit" | "custom"
export type ViewerTransform = {
  mode: ViewerMode
  scale: number
  pan: Point
}

function clamp(v: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, v))
}

function validSize(s: Size | null | undefined): s is Size {
  return !!s && Number.isFinite(s.w) && Number.isFinite(s.h) && s.w > 0 && s.h > 0
}

/** Largest scale (at most 1:1) that fits `natural` cleanly inside `stage` with breathing padding. */
export function computeFitScale(natural: Size, stage: Size): number {
  if (!validSize(natural) || !validSize(stage)) return 1
  const availW = Math.max(1, stage.w - IMAGE_FIT_PADDING_PX * 2)
  const availH = Math.max(1, stage.h - IMAGE_FIT_PADDING_PX * 2)
  return Math.min(IMAGE_FIT_MAX_UPSCALE, availW / natural.w, availH / natural.h)
}

/** Lower zoom bound: 10%, or smaller when a huge image needs less than 10% to fit the viewport. */
export function minScaleFor(natural: Size | null, stage: Size | null): number {
  if (!validSize(natural) || !validSize(stage)) return IMAGE_ZOOM_MIN
  return Math.min(IMAGE_ZOOM_MIN, computeFitScale(natural, stage))
}

/** Keeps the image centered along any axis that fits inside `stage`, and bounded to its edges when larger. */
export function clampPan(pan: Point, natural: Size | null, scale: number, stage: Size | null): Point {
  if (!validSize(natural) || !validSize(stage) || !Number.isFinite(scale) || scale <= 0) return { x: 0, y: 0 }
  const dispW = natural.w * scale
  const dispH = natural.h * scale
  const maxX = dispW > stage.w ? (dispW - stage.w) / 2 + IMAGE_FIT_PADDING_PX : 0
  const maxY = dispH > stage.h ? (dispH - stage.h) / 2 + IMAGE_FIT_PADDING_PX : 0
  return {
    x: maxX === 0 ? 0 : clamp(pan.x, -maxX, maxX) || 0,
    y: maxY === 0 ? 0 : clamp(pan.y, -maxY, maxY) || 0,
  }
}

/** True when the rendered image overflows the stage on either axis and dragging can pan it. */
export function canPanImage(natural: Size | null, scale: number, stage: Size | null): boolean {
  if (!validSize(natural) || !validSize(stage) || !Number.isFinite(scale) || scale <= 0) return false
  return natural.w * scale > stage.w + 1 || natural.h * scale > stage.h + 1
}

export function fitTransform(natural: Size | null, stage: Size | null): ViewerTransform {
  const scale = validSize(natural) && validSize(stage) ? computeFitScale(natural, stage) : 1
  return { mode: "fit", scale, pan: { x: 0, y: 0 } }
}

export function actualSizeTransform(): ViewerTransform {
  return { mode: "custom", scale: 1, pan: { x: 0, y: 0 } }
}

export function recomputeOnResize(transform: ViewerTransform, natural: Size | null, stage: Size | null): ViewerTransform {
  if (transform.mode === "fit") return fitTransform(natural, stage)
  return { ...transform, pan: clampPan(transform.pan, natural, transform.scale, stage) }
}

/** Scales toward `targetScale` while keeping the image point under `anchor` (offset from stage center) stationary. */
export function zoomToScale(
  transform: ViewerTransform,
  targetScale: number,
  natural: Size | null,
  stage: Size | null,
  anchor: Point = { x: 0, y: 0 },
): ViewerTransform {
  const minS = minScaleFor(natural, stage)
  const nextScale = clamp(targetScale, minS, IMAGE_ZOOM_MAX)
  const ratio = transform.scale > 0 ? nextScale / transform.scale : 1
  const rawPan: Point = {
    x: anchor.x - (anchor.x - transform.pan.x) * ratio,
    y: anchor.y - (anchor.y - transform.pan.y) * ratio,
  }
  return {
    mode: "custom",
    scale: nextScale,
    pan: clampPan(rawPan, natural, nextScale, stage),
  }
}

export function zoomByStep(
  transform: ViewerTransform,
  direction: "in" | "out",
  natural: Size | null,
  stage: Size | null,
): ViewerTransform {
  const factor = direction === "in" ? IMAGE_ZOOM_STEP : 1 / IMAGE_ZOOM_STEP
  return zoomToScale(transform, transform.scale * factor, natural, stage)
}

export function zoomFromWheel(
  transform: ViewerTransform,
  deltaY: number,
  natural: Size | null,
  stage: Size | null,
  anchor: Point = { x: 0, y: 0 },
): ViewerTransform {
  if (!Number.isFinite(deltaY) || deltaY === 0) return transform
  const capped = clamp(deltaY, -IMAGE_WHEEL_DELTA_CAP, IMAGE_WHEEL_DELTA_CAP)
  const factor = Math.exp(-capped * IMAGE_WHEEL_SENSITIVITY)
  return zoomToScale(transform, transform.scale * factor, natural, stage, anchor)
}

export function panByDelta(
  transform: ViewerTransform,
  delta: Point,
  natural: Size | null,
  stage: Size | null,
): ViewerTransform {
  return {
    ...transform,
    pan: clampPan({ x: transform.pan.x + delta.x, y: transform.pan.y + delta.y }, natural, transform.scale, stage),
  }
}

/** Double-clicking zooms from fit to 1:1 (or 200% if already 1:1) anchored at the click point, or returns to fit. */
export function toggleDoubleClickZoom(
  transform: ViewerTransform,
  natural: Size | null,
  stage: Size | null,
  anchor: Point = { x: 0, y: 0 },
): ViewerTransform {
  const fit = validSize(natural) && validSize(stage) ? computeFitScale(natural, stage) : 1
  if (transform.mode === "fit" || Math.abs(transform.scale - fit) <= scaleEpsilon(fit)) {
    const target = fit < 1 - scaleEpsilon(1) ? 1 : IMAGE_DOUBLE_CLICK_ZOOM
    return zoomToScale(transform, target, natural, stage, anchor)
  }
  return fitTransform(natural, stage)
}

export function isAtFit(transform: ViewerTransform, natural: Size | null, stage: Size | null): boolean {
  if (transform.mode === "fit") return true
  if (!validSize(natural) || !validSize(stage)) return false
  const fit = computeFitScale(natural, stage)
  return (
    Math.abs(transform.scale - fit) <= scaleEpsilon(fit) &&
    Math.abs(transform.pan.x) <= 1 &&
    Math.abs(transform.pan.y) <= 1
  )
}

export function isAtActualSize(transform: ViewerTransform): boolean {
  return Math.abs(transform.scale - 1) <= scaleEpsilon(1)
}

export function isAtMinScale(transform: ViewerTransform, natural: Size | null, stage: Size | null): boolean {
  const minS = minScaleFor(natural, stage)
  return transform.scale <= minS + scaleEpsilon(minS)
}

export function isAtMaxScale(transform: ViewerTransform): boolean {
  return transform.scale >= IMAGE_ZOOM_MAX - scaleEpsilon(IMAGE_ZOOM_MAX)
}

export function formatZoomPercent(scale: number): string {
  return `${Math.round(Math.max(0.01, scale) * 100)}%`
}

export function clampIndex(index: number, total: number): number {
  if (total <= 0) return 0
  return Math.max(0, Math.min(total - 1, Math.trunc(index)))
}

export function stepIndex(current: number, delta: -1 | 1, total: number): number {
  return clampIndex(current + delta, total)
}

/** Returns +1 (next) on left swipe, -1 (prev) on right swipe, or 0 if not a clear horizontal swipe. */
export function swipeDirection(dx: number, dy: number): -1 | 1 | 0 {
  if (Math.abs(dx) >= IMAGE_SWIPE_THRESHOLD_PX && Math.abs(dx) > Math.abs(dy) * IMAGE_SWIPE_AXIS_RATIO) {
    return dx < 0 ? 1 : -1
  }
  return 0
}
