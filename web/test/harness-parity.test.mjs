import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync, readdirSync, statSync } from "node:fs"
import { join, relative } from "node:path"
import { checkCounts } from "./support/guard-ratchet.mjs"
/* Harness parity guard (S0), in one-way ratchet mode: the web chooses by what an adapter declares in
 * `steve-harness-spec` (`src/gen/harness-meta.json`), never by a harness's name, brand regex,
 * MCP transport prefix, or hardcoded CLI template. Comments are left out. New or growing entries
 * fail; removals pass without touching the baseline and can be tightened on main with
 * STEVE_GUARD_BLESS=1 node --test web/test/harness-parity.test.mjs. */
const root = new URL("..", import.meta.url).pathname
const LIST = join(root, "test/harness-parity.txt")
const NAMES = [
  "claude-code", "claude-agent-acp", "claude-code-acp", "codex", "codex-acp",
  "claude", "claude-cli", "codex-cli", "gemini", "gemini-cli",
  "pi", "openma-pi-acp",
  "github-copilot-cli", "copilot", "opencode", "qwen-code", "qwen", "goose", "goose-acp",
  "kimi-code", "kimi", "grok-build", "grok", "kilo", "factory-droid", "droid", "codebuddy-code",
  "codebuddy", "cursor", "cursor-agent", "kiro", "kiro-cli", "mistral-vibe", "vibe", "vibe-acp", "qoder", "qodercli",
  "antigravity", "agy",
]
const PATTERNS = NAMES.flatMap((n) => [`"${n}"`, `'${n}'`, `\`${n}\``])
const SUBSTRINGS = [
  "mcp__steve__",
  "claude mcp add",
  "claude --resume",
  "codex resume",
]
// Catch JS regex literals matching harness brand names used in `.test(` / `.exec(` / `.replace(` / `.match(`.
const BRAND_REGEX_NAMES = [
  "claude", "codex", "gemini", "copilot", "cursor", "kimi", "mistral", "opencode", "qwen", "codebuddy",
]
const BRAND_REGEXES = BRAND_REGEX_NAMES.map((brand) => {
  const tok = brand === "cursor" ? "cursor(?!:)" : brand
  return [
    `/${brand}/`,
    new RegExp(
      `(?:[(,=:&|?!\\s]|^)\\/[^/\\n"'<>]*${tok}[^/\\n"'<>]*\\/[gimsuvy]*(?:\\s*\\.\\s*(?:test|exec)\\(|\\s*,)`,
      "g",
    ),
  ]
})
const files = (d) => readdirSync(d).flatMap((n) => { const p = join(d, n); return statSync(p).isDirectory() ? files(p) : /\.(ts|tsx)$/.test(n) ? [p] : [] })
const code = (src) => src.replace(/\/\*[\s\S]*?\*\//g, "").replace(/(^|[^:"'`])\/\/.*$/gm, "$1")

test("NAMES covers every built-in adapter id and binary in steve-harness-spec", () => {
  // The built-in catalog moved from steve-acp's Rust table to the declaration crate's TOML.
  const toml = readFileSync(join(root, "../hub-rs/crates/steve-harness-spec/src/builtins.toml"), "utf8")
  // each adapter's own keys come before its first sub-table ([adapters.properties], components, ...)
  const builtins = toml.split(/^\[\[adapters\]\]$/m).slice(1).map((b) => b.split(/^\[/m)[0]).join("\n")
  const ids = [...builtins.matchAll(/^id = "([^"]+)"/gm)].map((m) => m[1])
  const cliBins = [...builtins.matchAll(/^cli_bin = "([^"]+)"/gm)].map((m) => m[1])
  const detectBins = [...builtins.matchAll(/^detect_bins = \[([^\]]*)\]/gm)].flatMap((m) => [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]))
  assert.ok(ids.length >= 18, `expected >= 18 built-in adapters, found ${ids.length}`)
  for (const name of [...ids, ...cliBins, ...detectBins]) {
    assert.ok(NAMES.includes(name), `missing "${name}" in web/test/harness-parity.test.mjs NAMES`)
  }
})

test("harnesses are not told apart by name, brand regex, or MCP prefix in the web", () => {
  const now = new Map()
  for (const f of files(join(root, "src"))) {
    const rel = relative(root, f)
    const c = code(readFileSync(f, "utf8"))
    for (const p of [...PATTERNS, ...SUBSTRINGS]) {
      const n = c.split(p).length - 1
      if (n) now.set(`${rel}\t${p}`, n)
    }
    for (const [label, re] of BRAND_REGEXES) {
      const n = [...c.matchAll(re)].length
      if (n) now.set(`${rel}\t${label}`, n)
    }
  }
  checkCounts(now, {
    file: LIST, columns: 2,
    header: "# Places in web/src that still tell harnesses apart by name (harness-parity.test.mjs). Only shrinks.\n# Rewrite after removals: STEVE_GUARD_BLESS=1 node --test web/test/harness-parity.test.mjs\n",
    help: "choose by a declared adapter property",
  })
})
