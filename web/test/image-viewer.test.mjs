import assert from "node:assert/strict"
import { test } from "node:test"
import {
  actualSizeTransform,
  canPanImage,
  clampIndex,
  clampPan,
  computeFitScale,
  fitTransform,
  formatZoomPercent,
  IMAGE_DOUBLE_CLICK_ZOOM,
  IMAGE_FIT_PADDING_PX,
  IMAGE_WHEEL_DELTA_CAP,
  IMAGE_ZOOM_MAX,
  IMAGE_ZOOM_MIN,
  IMAGE_ZOOM_STEP,
  isAtActualSize,
  isAtFit,
  minScaleFor,
  panByDelta,
  recomputeOnResize,
  stepIndex,
  swipeDirection,
  toggleDoubleClickZoom,
  zoomByStep,
  zoomFromWheel,
  zoomToScale,
} from "../src/components/image-viewer-model.ts"

const DESKTOP = { w: 1440, h: 800 }
const LARGE_IMG = { w: 1920, h: 1080 }
const TALL_IMG = { w: 1170, h: 2532 }
const SMALL_IMG = { w: 320, h: 240 }
const HUGE_IMG = { w: 20000, h: 2000 }

test("fit scale opens large images generously inside the viewport without upscaling small ones", () => {
  const fit = computeFitScale(LARGE_IMG, DESKTOP)
  const expected = Math.min((DESKTOP.w - IMAGE_FIT_PADDING_PX * 2) / LARGE_IMG.w, (DESKTOP.h - IMAGE_FIT_PADDING_PX * 2) / LARGE_IMG.h)
  assert.ok(Math.abs(fit - expected) < 1e-9)
  // Rendered width is ~1308px, breaking well past the legacy 448px dialog cap.
  assert.ok(LARGE_IMG.w * fit > 1200)

  const tallFit = computeFitScale(TALL_IMG, DESKTOP)
  assert.ok(Math.abs(TALL_IMG.h * tallFit - (DESKTOP.h - IMAGE_FIT_PADDING_PX * 2)) < 1e-6)

  // Small images open crisp at 1:1 instead of blurring across a huge viewport.
  assert.equal(computeFitScale(SMALL_IMG, DESKTOP), 1)

  // Invalid sizes degrade safely to 1.
  assert.equal(computeFitScale({ w: 0, h: 100 }, DESKTOP), 1)
  assert.equal(computeFitScale(LARGE_IMG, { w: 0, h: 0 }), 1)
})

test("minScaleFor drops below IMAGE_ZOOM_MIN so ultra-wide images still fit cleanly", () => {
  const hugeFit = computeFitScale(HUGE_IMG, DESKTOP)
  assert.ok(hugeFit < IMAGE_ZOOM_MIN)
  assert.equal(minScaleFor(HUGE_IMG, DESKTOP), hugeFit)
  assert.equal(minScaleFor(LARGE_IMG, DESKTOP), IMAGE_ZOOM_MIN)
})

test("toolbar zoom steps and wheel zoom respect bounds and preserve cursor anchor", () => {
  const start = fitTransform(LARGE_IMG, DESKTOP)
  const zIn = zoomByStep(start, "in", LARGE_IMG, DESKTOP)
  assert.equal(zIn.mode, "custom")
  assert.ok(Math.abs(zIn.scale - start.scale * IMAGE_ZOOM_STEP) < 1e-9)

  const zOut = zoomByStep(zIn, "out", LARGE_IMG, DESKTOP)
  assert.ok(Math.abs(zOut.scale - start.scale) < 1e-9)

  // Clamping at upper and lower bounds.
  const maxed = zoomToScale(start, IMAGE_ZOOM_MAX * 5, LARGE_IMG, DESKTOP)
  assert.equal(maxed.scale, IMAGE_ZOOM_MAX)
  const mined = zoomToScale(start, 0.001, LARGE_IMG, DESKTOP)
  assert.equal(mined.scale, IMAGE_ZOOM_MIN)

  // Wheel scroll up (deltaY < 0) zooms in; scroll down (deltaY > 0) zooms out; 0 / NaN are no-ops.
  const wheelIn = zoomFromWheel(actualSizeTransform(), -100, LARGE_IMG, DESKTOP)
  assert.ok(wheelIn.scale > 1)
  const wheelOut = zoomFromWheel(actualSizeTransform(), 100, LARGE_IMG, DESKTOP)
  assert.ok(wheelOut.scale < 1)
  assert.deepEqual(zoomFromWheel(start, 0, LARGE_IMG, DESKTOP), start)
  assert.deepEqual(zoomFromWheel(start, Number.NaN, LARGE_IMG, DESKTOP), start)

  // Extreme wheel spikes are capped by IMAGE_WHEEL_DELTA_CAP.
  const capped = zoomFromWheel(actualSizeTransform(), -10_000, LARGE_IMG, DESKTOP)
  const atCap = zoomFromWheel(actualSizeTransform(), -IMAGE_WHEEL_DELTA_CAP, LARGE_IMG, DESKTOP)
  assert.ok(Math.abs(capped.scale - atCap.scale) < 1e-9)

  // Cursor-anchored zoom keeps the image point under the pointer stationary (when unclamped).
  const zoomed = zoomToScale(actualSizeTransform(), 2, LARGE_IMG, DESKTOP, { x: 120, y: -80 })
  assert.equal(zoomed.scale, 2)
  assert.equal(zoomed.pan.x, -120)
  assert.equal(zoomed.pan.y, 80)
})

test("panning is disabled when image fits and bounded to edges when zoomed beyond stage", () => {
  const fit = fitTransform(LARGE_IMG, DESKTOP)
  assert.equal(canPanImage(LARGE_IMG, fit.scale, DESKTOP), false)
  assert.deepEqual(clampPan({ x: 500, y: -500 }, LARGE_IMG, fit.scale, DESKTOP), { x: 0, y: 0 })

  const actual = actualSizeTransform()
  assert.equal(canPanImage(LARGE_IMG, actual.scale, DESKTOP), true)
  const maxX = (LARGE_IMG.w - DESKTOP.w) / 2 + IMAGE_FIT_PADDING_PX
  const maxY = (LARGE_IMG.h - DESKTOP.h) / 2 + IMAGE_FIT_PADDING_PX

  const panned = panByDelta(actual, { x: 100, y: -60 }, LARGE_IMG, DESKTOP)
  assert.deepEqual(panned.pan, { x: 100, y: -60 })

  const clamped = panByDelta(actual, { x: 9999, y: -9999 }, LARGE_IMG, DESKTOP)
  assert.deepEqual(clamped.pan, { x: maxX, y: -maxY })
})

test("double-click toggles fit <-> 1:1 for large images and fit <-> 200% for small images", () => {
  const largeFit = fitTransform(LARGE_IMG, DESKTOP)
  const toActual = toggleDoubleClickZoom(largeFit, LARGE_IMG, DESKTOP)
  assert.equal(isAtActualSize(toActual), true)
  const backToFit = toggleDoubleClickZoom(toActual, LARGE_IMG, DESKTOP)
  assert.equal(isAtFit(backToFit, LARGE_IMG, DESKTOP), true)

  const smallFit = fitTransform(SMALL_IMG, DESKTOP)
  assert.equal(smallFit.scale, 1)
  const smallZoomed = toggleDoubleClickZoom(smallFit, SMALL_IMG, DESKTOP)
  assert.equal(smallZoomed.scale, IMAGE_DOUBLE_CLICK_ZOOM)
  const smallBack = toggleDoubleClickZoom(smallZoomed, SMALL_IMG, DESKTOP)
  assert.equal(isAtFit(smallBack, SMALL_IMG, DESKTOP), true)
})

test("resize recomputes fit scale in fit mode and preserves scale with clamped pan in custom mode", () => {
  const fit = fitTransform(LARGE_IMG, DESKTOP)
  const narrow = { w: 720, h: 600 }
  const refit = recomputeOnResize(fit, LARGE_IMG, narrow)
  assert.equal(refit.mode, "fit")
  assert.ok(refit.scale < fit.scale)
  assert.deepEqual(refit.pan, { x: 0, y: 0 })

  const custom = panByDelta(zoomToScale(fit, 1.5, LARGE_IMG, DESKTOP), { x: 9999, y: 9999 }, LARGE_IMG, DESKTOP)
  const wider = { w: 4000, h: 3000 }
  const resizedCustom = recomputeOnResize(custom, LARGE_IMG, wider)
  assert.equal(resizedCustom.mode, "custom")
  assert.equal(resizedCustom.scale, 1.5)
  assert.deepEqual(resizedCustom.pan, { x: 0, y: 0 })
})

test("zoom percentage formatting and gallery index stepping handle boundaries cleanly", () => {
  assert.equal(formatZoomPercent(1), "100%")
  assert.equal(formatZoomPercent(0.674), "67%")
  assert.equal(formatZoomPercent(2.5), "250%")

  assert.equal(clampIndex(-5, 3), 0)
  assert.equal(clampIndex(99, 3), 2)
  assert.equal(clampIndex(1, 0), 0)

  assert.equal(stepIndex(0, -1, 3), 0)
  assert.equal(stepIndex(0, 1, 3), 1)
  assert.equal(stepIndex(2, 1, 3), 2)

  assert.equal(swipeDirection(-80, 10), 1)
  assert.equal(swipeDirection(80, -10), -1)
  assert.equal(swipeDirection(30, 0), 0)
  assert.equal(swipeDirection(80, 70), 0)
})
