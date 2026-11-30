import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { ACCENTS, BUILTIN, MONOS, NEUTRALS, RADIUS, SANS } from "../src/themes/builtin.ts"
import { combine, contrast, radiusVars, toCss, tokenValue, validateManifest } from "../src/themes/manifest.ts"
import {
  DEFAULT_TYPE_SIZES, DEFAULT_TYPE_SIZE_ID, TEXT_KINDS, TEXT_KIND_SPECS, TYPE_SCALE_DEFAULT, TYPE_SCALE_MAX, TYPE_SCALE_MIN,
  TYPE_SIZE_IDS, TYPE_SIZE_SCALES, hasCustomTypeSizes, parseTypeSizes, resolvedPx, scaleOf, typeSizeVars,
} from "../src/themes/type-sizes.ts"

const css = readFileSync(new URL("../src/index.css", import.meta.url), "utf8")
/** the declarations of the first `<sel> {` block of index.css */
function block(sel) {
  const i = css.indexOf(`\n${sel} {`)
  const body = css.slice(css.indexOf("{", i) + 1, css.indexOf("\n}", i))
  return Object.fromEntries([...body.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/--([a-z0-9-]+):\s*([^;]+);/g)].map((m) => [m[1], m[2].trim()]))
}
const base = { light: block(":root"), dark: block(".dark") }
const themeVars = block("@theme")

test("every built-in theme passes its own check", () => {
  for (const m of BUILTIN) assert.deepEqual(validateManifest(m), { ok: true, manifest: m }, m.id)
})

test("the default of each kind is exactly what index.css holds", () => {
  for (const mode of ["light", "dark"]) {
    for (const m of [ACCENTS[0], NEUTRALS[0]]) for (const [k, v] of Object.entries(m.tokens[mode])) assert.equal(v, base[mode][k], `${m.id} ${mode} --${k}`)
  }
  assert.equal(SANS[0].fonts.sans, themeVars["font-sans"])
  assert.equal(SANS[0].fonts.sans, themeVars["font-heading"])
  assert.equal(MONOS[0].fonts.mono, themeVars["font-mono"])
  assert.equal(RADIUS[0].radius, 1)
  for (const [k, v] of Object.entries(radiusVars(1))) if (k !== "radius") assert.equal(v, themeVars[k], k)
})

test("a manifest with anything outside the whitelist or the syntax is refused, with the reasons", () => {
  const ok = { id: "ocean", name: { "zh-CN": "海洋", en: "Ocean" }, kind: "accent", tokens: { light: { primary: "#0b6bc0", "--ring": "oklch(0.55 0.15 250)", blue: "rgb(11 107 192 / 90%)" }, dark: { primary: "var(--foreground)" } } }
  const c = validateManifest(ok)
  assert.equal(c.ok, true)
  assert.equal(c.manifest.tokens.light.ring, "oklch(0.55 0.15 250)", "a leading -- is accepted and dropped")
  const bad = (patch, why) => { const r = validateManifest({ ...ok, ...patch }); assert.equal(r.ok, false, why); return r.errors.join(" | ") }
  assert.match(bad({ tokens: { light: { background: "#fff" } } }), /not a token a accent theme may set/, "an accent may not touch the neutrals")
  assert.match(bad({ tokens: { light: { "font-size": "#fff" } } }), /font-size/, "a token outside the whitelist")
  assert.match(bad({ tokens: { light: { primary: "red; } body { display: none" } } }), /not a colour/, "CSS injection")
  assert.match(bad({ tokens: { light: { primary: "url(https://x/y.png)" } } }), /not a colour/)
  assert.match(bad({ tokens: { light: { primary: "var(--primary)" } } }), /not a colour/, "a token pointing at itself")
  assert.match(bad({ tokens: { light: { primary: "var(--evil)" } } }), /not a colour/, "a reference outside the whitelist")
  assert.match(bad({ tokens: { sepia: {} } }), /only light and dark/)
  assert.match(bad({ kind: "skin" }), /kind/)
  assert.match(bad({ id: "Bad Id" }), /id/)
  assert.match(bad({ name: {} }), /name/)
  assert.match(bad({ css: "body{}" }), /not a manifest field/)
  assert.match(bad({ radius: 1 }), /radius: not something a accent theme may set/)
  assert.match(bad({ kind: "radius", tokens: undefined, radius: 9 }), /0 to 2/)
  assert.match(bad({ kind: "sans", tokens: undefined, fonts: { sans: 'x; } * { content: url("a")' } }), /font-family/)
  assert.equal(validateManifest(null).ok, false)
  assert.equal(validateManifest("x").ok, false)
  /* a full skin may set shadows, statuses, fonts and radius; a shadow has to be a shadow */
  const skin = { id: "paper", name: "Paper", kind: "full", radius: 0.5, fonts: { sans: '"Iowan Old Style", serif', mono: "ui-monospace, monospace" },
    tokens: { light: { background: "#f7f3ea", success: "#2b7a4b", lift: "0 1px 2px rgb(0 0 0 / 0.1), inset 0 0 0 1px rgb(0 0 0 / 0.05)" } } }
  assert.equal(validateManifest(skin).ok, true)
  assert.equal(validateManifest({ ...skin, tokens: { light: { lift: "0 1px 2px url(x)" } } }).ok, false)
  assert.equal(validateManifest({ ...skin, tokens: { light: { lift: "red" } } }).ok, false)
})

test("the chosen manifests lay over each other in order, per mode, onto <html>", () => {
  const green = ACCENTS.find((a) => a.id === "green")
  const blue = ACCENTS.find((a) => a.id === "blue")
  const r = combine([NEUTRALS[2], green, SANS[1], RADIUS[1]])
  assert.equal(r.light.background, "#fcfcfb")
  assert.equal(r.dark.primary, "#00786e")
  assert.equal(r.common["font-sans"], SANS[1].fonts.sans)
  assert.equal(r.common["font-heading"], SANS[1].fonts.sans)
  assert.equal(r.common["radius-xl"], "8px")
  const later = combine([blue, { id: "x", name: "x", kind: "full", tokens: { light: { primary: "#111111" } } }])
  assert.equal(later.light.primary, "#111111", "a later layer wins")
  assert.equal(later.dark.primary, "#0b6bc0", "and only in the mode it sets")
  const out = toCss(r)
  assert.match(out, /^:root:root \{ --font-sans: /m)
  assert.match(out, /^:root:root:not\(\.dark\) \{ .*--background: #fcfcfb;/m)
  assert.match(out, /^:root:root\.dark \{ .*--primary: #00786e;/m)
  assert.equal(toCss(combine([])), "")
})

test("every accent on every neutral meets WCAG AA in both modes", () => {
  for (const n of NEUTRALS) for (const a of ACCENTS) for (const mode of ["light", "dark"]) {
    const r = combine([n, a]), v = (k) => tokenValue(k, mode, r, base)
    const at = `${a.id} on ${n.id}, ${mode}`
    assert.ok(contrast(v("primary-foreground"), v("primary")) >= 4.5, `text on primary, ${at}: ${contrast(v("primary-foreground"), v("primary")).toFixed(2)}`)
    for (const s of ["background", "card"]) {
      assert.ok(contrast(v("blue"), v(s)) >= 4.5, `blue text on ${s}, ${at}: ${contrast(v("blue"), v(s)).toFixed(2)}`)
      assert.ok(contrast(v("foreground"), v(s)) >= 7, `ink on ${s}, ${at}`)
      assert.ok(contrast(v("muted-foreground"), v(s)) >= 4.5, `secondary text on ${s}, ${at}`)
      assert.ok(contrast(v("primary"), v(s)) >= 3, `primary against ${s}, ${at}: ${contrast(v("primary"), v(s)).toFixed(2)}`)
      assert.ok(contrast(v("ring"), v(s)) >= 3, `focus ring against ${s}, ${at}: ${contrast(v("ring"), v(s)).toFixed(2)}`)
    }
    if (a.id === "ink") {
      assert.ok(contrast(v("blue"), v("foreground")) >= 3, `ink blue link against body text, ${at}: ${contrast(v("blue"), v("foreground")).toFixed(2)}`)
    }
  }
})

test("primary-only third-party accent keeps readable primary-foreground in dark mode", () => {
  const ocean = { id: "plugin.primaryonly", name: "Primary Only", kind: "accent", tokens: { light: { primary: "#0b5e8a" }, dark: { primary: "#0b5e8a" } } }
  const lightInk = { id: "plugin.lightink", name: "Light Ink", kind: "accent", tokens: { dark: { primary: "#edeef0" } } }
  const varInk = { id: "plugin.varink", name: "Var Ink", kind: "accent", tokens: { light: { primary: "var(--foreground)" }, dark: { primary: "var(--foreground)" } } }
  for (const n of NEUTRALS) {
    const rOcean = combine([n, ocean])
    for (const mode of ["light", "dark"]) {
      const v = (k) => tokenValue(k, mode, rOcean, base)
      assert.ok(contrast(v("primary-foreground"), v("primary")) >= 4.5, `primary-only dark/light contrast on ${n.id} (${mode}): ${contrast(v("primary-foreground"), v("primary")).toFixed(2)}`)
    }
    const rLight = combine([n, lightInk])
    const vLight = (k) => tokenValue(k, "dark", rLight, base)
    assert.ok(contrast(vLight("primary-foreground"), vLight("primary")) >= 4.5, `light hex primary in dark on ${n.id}: ${contrast(vLight("primary-foreground"), vLight("primary")).toFixed(2)}`)
    const rVar = combine([n, varInk])
    for (const mode of ["light", "dark"]) {
      const v = (k) => tokenValue(k, mode, rVar, base)
      assert.ok(contrast(v("primary-foreground"), v("primary")) >= 4.5, `var(--foreground) primary on ${n.id} (${mode}): ${contrast(v("primary-foreground"), v("primary")).toFixed(2)}`)
    }
  }
})

test("links and non-action surfaces never hijack text-primary or before:bg-primary", () => {
  const read = (rel) => readFileSync(new URL(`../src/${rel}`, import.meta.url), "utf8")
  for (const rel of ["feed.tsx", "caps/steve.tsx", "caps/bot.tsx", "people/contact.tsx", "notification-settings.tsx", "components/ui/badge.tsx"]) {
    assert.doesNotMatch(read(rel), /\btext-primary(?!-)\b/, `${rel} must not use text-primary for links or badges`)
  }
  const shell = read("shell.tsx")
  assert.doesNotMatch(shell, /data-sidebar-web-update[^>]*text-primary|text-primary[^>]*data-sidebar-web-update/)
  assert.doesNotMatch(shell, /data-sidebar-hub-update[^>]*text-primary|text-primary[^>]*data-sidebar-hub-update/)
  assert.match(shell, /data-sidebar-web-update/)
  assert.doesNotMatch(read("channels/message-body.tsx"), /blue:\s*"before:bg-primary"/, "blue card header tone should use bg-blue")
})

test("themes from elsewhere register through a check and never break what is chosen", async () => {
  const T = await import("../src/themes/index.ts")
  const warn = console.warn; console.warn = () => {}
  try {
    const before = T.themesFor("accent").map((m) => m.id)
    assert.deepEqual(before, ACCENTS.map((m) => m.id))
    assert.equal(T.registerTheme({ id: "evil", name: "Evil", kind: "accent", tokens: { light: { primary: "red;}" } } }).ok, false)
    assert.equal(T.registerTheme({ ...ACCENTS[1], name: { en: "Mine" } }).ok, false, "a built-in cannot be replaced")
    assert.deepEqual(T.themesFor("accent").map((m) => m.id), before)
    const ocean = { id: "plugin.ocean", name: { "zh-CN": "海洋", en: "Ocean" }, kind: "accent", tokens: { light: { primary: "#0b5e8a" }, dark: { primary: "#0b5e8a" } } }
    assert.equal(T.registerTheme(ocean).ok, true)
    assert.deepEqual(T.themesFor("accent").map((m) => m.id), [...before, "plugin.ocean"])
    assert.equal(T.themeName(T.getTheme("plugin.ocean"), "zh-CN"), "海洋")
    assert.equal(T.themeName(T.getTheme("plugin.ocean"), "fr"), "Ocean")
    /* a stored choice of a theme that is not there shows the default, and comes back with it */
    T.setAppearance({ accent: "plugin.ocean" })
    assert.match(T.appearanceCss(), /--primary: #0b5e8a/)
    T.unregisterTheme("plugin.ocean")
    assert.equal(T.chosen("accent").id, "ink")
    assert.equal(T.appearanceCss(), "", "the defaults add nothing")
    T.registerTheme(ocean)
    assert.equal(T.chosen("accent").id, "plugin.ocean")
    /* a skin only fills the skin slot, an accent never does */
    T.setAppearance({ skin: "plugin.ocean" })
    assert.equal(T.chosen("skin"), undefined)
    T.resetAppearance()
    assert.deepEqual(T.getAppearance(), T.DEFAULT_APPEARANCE)
    assert.equal(T.isDefaultAppearance(), true)
    /* a removed/retired accent ID (like old graphite) falls back cleanly and does not mark appearance customized */
    T.setAppearance({ accent: "graphite" })
    assert.equal(T.chosen("accent").id, "ink")
    assert.equal(T.isDefaultAppearance(), true)
    assert.equal(T.appearanceCss(), "")
    T.resetAppearance()

    /* per-text-kind sizes compose with theme overrides and reset cleanly */
    T.setTypeSize("heading", "xl")
    T.setAppearance({ typeSizes: { body: "sm", code: "lg" } })
    assert.deepEqual(T.getAppearance().typeSizes, { body: "sm", heading: "xl", meta: "md", code: "lg" })
    assert.equal(T.isDefaultAppearance(), false)
    const sizeCss = T.appearanceCss()
    assert.match(sizeCss, /--type-scale-body: 0\.875;/)
    assert.match(sizeCss, /--type-scale-heading: 1\.25;/)
    assert.match(sizeCss, /--type-scale-code: 1\.125;/)
    assert.doesNotMatch(sizeCss, /--type-scale-meta:/)
    T.resetAppearance()
    assert.deepEqual(T.getAppearance(), T.DEFAULT_APPEARANCE)
    assert.equal(T.isDefaultAppearance(), true)
    assert.equal(T.appearanceCss(), "")
  } finally { console.warn = warn }
})

test("per-text-kind type size contract, limits and index.css variables stay in sync", () => {
  assert.deepEqual(TEXT_KINDS, ["body", "heading", "meta", "code"])
  assert.deepEqual(TYPE_SIZE_IDS, ["sm", "md", "lg", "xl"])
  assert.equal(TYPE_SCALE_MIN, 0.875)
  assert.equal(TYPE_SCALE_DEFAULT, 1)
  assert.equal(TYPE_SCALE_MAX, 1.25)
  assert.equal(DEFAULT_TYPE_SIZE_ID, "md")
  assert.equal(TYPE_SIZE_SCALES[DEFAULT_TYPE_SIZE_ID], TYPE_SCALE_DEFAULT)
  for (const k of TEXT_KINDS) {
    const spec = TEXT_KIND_SPECS[k]
    assert.equal(spec.minScale, TYPE_SCALE_MIN)
    assert.equal(spec.maxScale, TYPE_SCALE_MAX)
    assert.equal(spec.defaultScale, TYPE_SCALE_DEFAULT)
    assert.equal(scaleOf(k, "sm"), TYPE_SCALE_MIN)
    assert.equal(scaleOf(k, "xl"), TYPE_SCALE_MAX)
    assert.equal(resolvedPx(k, "md"), spec.basePx)
  }
  assert.deepEqual(parseTypeSizes(null), DEFAULT_TYPE_SIZES)
  assert.deepEqual(parseTypeSizes(["xl"]), DEFAULT_TYPE_SIZES)
  assert.deepEqual(parseTypeSizes({ body: "xl", heading: "bogus", code: 42 }), { body: "xl", heading: "md", meta: "md", code: "md" })
  assert.equal(hasCustomTypeSizes(DEFAULT_TYPE_SIZES), false)
  assert.deepEqual(typeSizeVars(DEFAULT_TYPE_SIZES), {})
  assert.deepEqual(typeSizeVars({ body: "md", heading: "lg", meta: "sm", code: "xl" }), {
    "type-scale-heading": "1.125",
    "type-scale-meta": "0.875",
    "type-scale-code": "1.25",
  })
  assert.match(css, /--type-scale-body:\s*1;/)
  assert.match(css, /--type-scale-heading:\s*1;/)
  assert.match(css, /--type-scale-meta:\s*1;/)
  assert.match(css, /--type-scale-code:\s*1;/)
  assert.match(css, /--type-scale:\s*var\(--type-scale-body\);/)
  assert.doesNotMatch(css, /html\.font-large/)
})
