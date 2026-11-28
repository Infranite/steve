/* Per-text-kind font size scales for Settings → Appearance (web/src/appearance-settings.tsx).
 * No DOM here, so node --test can load it directly. */

export const TEXT_KINDS = ["body", "heading", "meta", "code"] as const
export type TextKind = (typeof TEXT_KINDS)[number]

/** Smallest scale: keeps 12 px CJK footnotes/labels >= 10.5 px so metadata remains legible on 1x displays. */
export const TYPE_SCALE_MIN = 0.875
/** Baseline scale of Steve visual system v2 ("Quiet Precision": 14 px body, 20 px title, 12 px footnote, 12.5 px code). */
export const TYPE_SCALE_DEFAULT = 1
/** Largest scale verified to preserve single-line sidebar rows, 56 px SessionPanel labels, multi-column ItemRows, and 390 px mobile layouts without clipping or horizontal overflow. */
export const TYPE_SCALE_MAX = 1.25

export const TYPE_SIZE_IDS = ["sm", "md", "lg", "xl"] as const
export type TypeSizeId = (typeof TYPE_SIZE_IDS)[number]
export const DEFAULT_TYPE_SIZE_ID: TypeSizeId = "md"

export const TYPE_SIZE_SCALES: Record<TypeSizeId, number> = {
  sm: TYPE_SCALE_MIN,
  md: TYPE_SCALE_DEFAULT,
  lg: 1.125,
  xl: TYPE_SCALE_MAX,
}

export type TypeSizes = Record<TextKind, TypeSizeId>
export const DEFAULT_TYPE_SIZES: TypeSizes = {
  body: DEFAULT_TYPE_SIZE_ID,
  heading: DEFAULT_TYPE_SIZE_ID,
  meta: DEFAULT_TYPE_SIZE_ID,
  code: DEFAULT_TYPE_SIZE_ID,
}

export type TextKindSpec = {
  kind: TextKind
  cssVar: string
  basePx: number
  minScale: number
  maxScale: number
  defaultScale: number
}

export const TEXT_KIND_SPECS: Record<TextKind, TextKindSpec> = {
  body: { kind: "body", cssVar: "type-scale-body", basePx: 14, minScale: TYPE_SCALE_MIN, maxScale: TYPE_SCALE_MAX, defaultScale: TYPE_SCALE_DEFAULT },
  heading: { kind: "heading", cssVar: "type-scale-heading", basePx: 20, minScale: TYPE_SCALE_MIN, maxScale: TYPE_SCALE_MAX, defaultScale: TYPE_SCALE_DEFAULT },
  meta: { kind: "meta", cssVar: "type-scale-meta", basePx: 12, minScale: TYPE_SCALE_MIN, maxScale: TYPE_SCALE_MAX, defaultScale: TYPE_SCALE_DEFAULT },
  code: { kind: "code", cssVar: "type-scale-code", basePx: 12.5, minScale: TYPE_SCALE_MIN, maxScale: TYPE_SCALE_MAX, defaultScale: TYPE_SCALE_DEFAULT },
}

export function isTypeSizeId(v: unknown): v is TypeSizeId {
  return typeof v === "string" && (TYPE_SIZE_IDS as readonly string[]).includes(v)
}

/** Clamped scale factor for a text kind and step id. */
export function scaleOf(kind: TextKind, id: TypeSizeId): number {
  const spec = TEXT_KIND_SPECS[kind]
  const raw = TYPE_SIZE_SCALES[id] ?? spec.defaultScale
  return Math.min(spec.maxScale, Math.max(spec.minScale, raw))
}

/** Effective base pixel size (rounded to 0.1 px) for display in Settings. */
export function resolvedPx(kind: TextKind, id: TypeSizeId): number {
  return Math.round(TEXT_KIND_SPECS[kind].basePx * scaleOf(kind, id) * 10) / 10
}

/** Sanitizes persisted/partial type-size maps, filling missing or invalid keys with the default step. */
export function parseTypeSizes(raw: unknown): TypeSizes {
  const out: TypeSizes = { ...DEFAULT_TYPE_SIZES }
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return out
  const rec = raw as Record<string, unknown>
  for (const k of TEXT_KINDS) {
    if (isTypeSizeId(rec[k])) out[k] = rec[k]
  }
  return out
}

export function hasCustomTypeSizes(sizes: TypeSizes): boolean {
  return TEXT_KINDS.some((k) => sizes[k] !== DEFAULT_TYPE_SIZE_ID)
}

/** CSS custom properties (without leading "--") for non-default text-kind scales; defaults emit nothing. */
export function typeSizeVars(sizes: TypeSizes): Record<string, string> {
  const out: Record<string, string> = {}
  for (const k of TEXT_KINDS) {
    if (sizes[k] !== DEFAULT_TYPE_SIZE_ID) {
      out[TEXT_KIND_SPECS[k].cssVar] = String(scaleOf(k, sizes[k]))
    }
  }
  return out
}
