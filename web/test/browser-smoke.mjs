// Runs headless Chromium browser tests against a web dev server of this checkout (CI runs both tiers on Linux).
// The server's Hub address goes nowhere: every test answers the API itself (or starts its own loopback mock), so
// none can reach an installed or development Hub. Every web/test/*.browser.mjs file belongs to SMOKE or EXTENDED,
// partitioned by CI_SMOKE_THRESHOLD_S; web/test/browser-inventory.test.mjs enforces that no unowned test exists.
// Usage:
//   node web/test/browser-smoke.mjs                          # run SMOKE
//   node web/test/browser-smoke.mjs --extended               # run all EXTENDED
//   node web/test/browser-smoke.mjs --extended --shard=1/2   # run shard 1 of 2 of EXTENDED
//   node web/test/browser-smoke.mjs --all                    # run SMOKE + EXTENDED
//   node web/test/browser-smoke.mjs [name…]                  # run named *.browser.mjs tests
// Needs Playwright with Chromium (`npx playwright install --only-shell chromium`, or PLAYWRIGHT_MODULE/_EXECUTABLE).
// Concurrency defaults to min(4, availableParallelism()); set STEVE_BROWSER_JOBS=1 to run serially.
import { availableParallelism } from "node:os"
import { resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { createWebServerSupervisor, runBrowserSuite, TEST_LIMIT_MS } from "./support/web-server-supervisor.mjs"

/**
 * CI-measured per-test duration ceiling (seconds) for SMOKE.
 * Basis: GitHub Actions `ubuntu-22.04` (4 vCPU, jobs=4) run 46972381735 (every EXTENDED test measured
 * directly on CI; SMOKE promotion thresholds from run 46863113868).
 * Tests < 30 s on CI stay in SMOKE (74 tests, run in CI's `web` job);
 * tests >= 30 s on CI move to EXTENDED (33 tests, packed across EXTENDED_SHARDS parallel runners using
 * deterministic LPT weighted bin-packing so shard totals stay within MAX_SHARD_IMBALANCE_S).
 */
export const CI_SMOKE_THRESHOLD_S = 30
export const EXTENDED_SHARDS = 2
/** Maximum allowed weighted duration difference (seconds) between the heaviest and lightest EXTENDED shard. */
export const MAX_SHARD_IMBALANCE_S = 30
/** Conservative fallback duration weight (seconds) when sharding tests without an entry in EXTENDED_WEIGHT_S. */
export const DEFAULT_SHARD_WEIGHT_S = 35

/* Fast browser tests (< CI_SMOKE_THRESHOLD_S on CI): run in CI's `web` job (keep alphabetically sorted). */
export const SMOKE = Object.freeze([
  "appearance",
  "attention-read",
  "audit-channels",
  "bot-mcp",
  "bot-skills",
  "bots",
  "capabilities",
  "channel-record",
  "channel-states",
  "chat-anchor-restore",
  "chat-right-decision",
  "chat-right-rail",
  "chat-todos",
  "cleanup",
  "comm-pages",
  "command-audit",
  "composer-run",
  "config-cards",
  "connections-by-domain",
  "debug",
  "decision-ask-markdown",
  "decision-cards",
  "decision-im-context",
  "delivery-isolation",
  "delivery-offers",
  "devices",
  "devices-install",
  "devices-monitor",
  "disk",
  "effort-mapping",
  "external-write-gates",
  "feishu",
  "feishu-proxy",
  "github-apps",
  "harness-tab",
  "harness-updates",
  "image-viewer",
  "item-card",
  "item-feed",
  "item-relations",
  "item-rename",
  "item-state",
  "knowledge",
  "local-harness-unify",
  "local-node-drain",
  "look",
  "markdown-highlight",
  "markdown-images",
  "me-page",
  "message-cards",
  "message-media",
  "message-surfaces",
  "models-settings",
  "no-executor",
  "node-harnesses",
  "node-policy",
  "node-tabs",
  "offer-card",
  "onboarding",
  "people-management",
  "permissions",
  "person-avatar",
  "personal-triggers",
  "plugins",
  "private-profile",
  "project-node-decisions",
  "project-nodes",
  "proposals",
  "queued-comments",
  "run-bar",
  "running-pill",
  "runtime-evidence",
  "session-panel",
  "sessions-cost",
  "settings-ia",
  "settings-panes",
  "sidebar-versions",
  "sign-in",
  "stats-prices",
  "stream-resume",
  "thread-routing-refs",
  "tool-approval",
  "tool-pins",
  "usage-ledger",
  "work-trail",
])

/**
 * Slow browser tests (>= CI_SMOKE_THRESHOLD_S on CI) and their CI-measured duration weights in seconds
 * (single source of truth for EXTENDED membership and LPT shard packing; keep keys alphabetically sorted).
 * Every weight comes directly from GitHub Actions `ubuntu-22.04` (4 vCPU, jobs=4) run 46972381735.
 */
export const EXTENDED_WEIGHT_S = Object.freeze({
  "a2ui": 68.2,
  "auto": 23.0,
  "calendar": 39.1,
  "channel-reply": 52.4,
  "channel-reply-refresh": 29.2,
  "chat-history": 62.5,
  "chat-layout": 50.1,
  "chat-panel": 137.9,
  "conversations": 43.3,
  "decision-source": 35.8,
  "delivery": 28.6,
  "devices-look": 68.5,
  "digest-parent": 24.0,
  "feed": 37.0,
  "handoff-card": 71.6,
  "hub-management": 48.9,
  "item-rows": 24.8,
  "item-session-ux": 81.6,
  "model-recovery": 29.0,
  "native-shell": 44.6,
  "nav-ia": 18.0,
  "notifications": 42.9,
  "outputs": 30.2,
  "page-followup": 26.2,
  "reply-preview": 14.1,
  "run-progress": 19.2,
  "runtime-scope": 51.1,
  "runtime-setup": 44.0,
  "send-authorization": 36.1,
  "stats": 42.2,
  "thinking-state": 45.8,
  "todos": 27.1,
  "type-sizes": 64.0,
  "updates": 115.8,
})

/* Slow browser tests: run in CI's sharded `browser-extended` job when web files change. */
export const EXTENDED = Object.freeze(Object.keys(EXTENDED_WEIGHT_S))

export function parseShard(spec) {
  const m = /^(\d+)\/(\d+)$/.exec(spec)
  if (!m) throw new Error(`invalid --shard value "${spec}" (expected k/N, e.g. 1/2)`)
  const index = Number(m[1]), total = Number(m[2])
  if (!Number.isInteger(index) || !Number.isInteger(total) || total < 1 || index < 1 || index > total) {
    throw new Error(`invalid --shard range "${spec}" (expected 1 <= k <= N)`)
  }
  return { index, total }
}

export function weightOf(name, weights = EXTENDED_WEIGHT_S) {
  const w = Object.hasOwn(weights, name) ? weights[name] : DEFAULT_SHARD_WEIGHT_S
  if (typeof w !== "number" || !Number.isFinite(w) || w <= 0) {
    throw new Error(`invalid shard weight for "${name}": ${w}`)
  }
  return w
}

/**
 * Deterministic Longest-Processing-Time-first (LPT) greedy bin-packing by measured duration weight.
 * Sorts tests heaviest-first (tie-breaking by UTF-16 code-unit name order for locale independence) and
 * assigns each test to the shard with the lowest accumulated weight (tie-breaking by lowest shard index).
 * Each shard retains descending weight order so its parallel worker pool launches the slowest tests first.
 */
export function selectShard(names, index, total, weights = EXTENDED_WEIGHT_S) {
  if (!Number.isInteger(total) || total < 1 || !Number.isInteger(index) || index < 1 || index > total) {
    throw new Error(`invalid shard range "${index}/${total}" (expected 1 <= k <= N)`)
  }
  const ranked = names
    .map((name) => ({ name, weight: weightOf(name, weights) }))
    .sort((a, b) => b.weight - a.weight || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
  const loads = Array.from({ length: total }, () => 0)
  const buckets = Array.from({ length: total }, () => [])
  for (const item of ranked) {
    let target = 0
    for (let s = 1; s < total; s++) {
      if (loads[s] < loads[target]) target = s
    }
    buckets[target].push(item.name)
    loads[target] += item.weight
  }
  return buckets[index - 1]
}

function parseArgs(argv) {
  let mode = null
  let shard = null
  const picked = []
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === "--extended" || arg === "--all") {
      if (mode) throw new Error(`conflicting flags: ${mode} and ${arg}`)
      mode = arg
    } else if (arg === "--shard") {
      if (i + 1 >= argv.length) throw new Error("--shard requires a k/N argument")
      shard = parseShard(argv[++i])
    } else if (arg.startsWith("--shard=")) {
      shard = parseShard(arg.slice("--shard=".length))
    } else if (arg.startsWith("-")) {
      throw new Error(`unknown option: ${arg}`)
    } else {
      picked.push(arg)
    }
  }
  if (mode && picked.length) throw new Error(`cannot combine ${mode} with explicit test names`)
  let label = "browser smoke"
  let names = SMOKE
  if (mode === "--extended") {
    label = "browser extended"
    names = EXTENDED
  } else if (mode === "--all") {
    label = "browser all"
    names = [...SMOKE, ...EXTENDED]
  } else if (picked.length) {
    names = picked
  }
  if (shard) {
    names = selectShard(names, shard.index, shard.total)
    label += ` (shard ${shard.index}/${shard.total})`
  } else if (mode === "--extended") {
    names = selectShard(names, 1, 1)
  }
  return { label, names }
}

async function main() {
  const { label, names } = parseArgs(process.argv.slice(2))
  if (!names.length) {
    console.log(`${label}: ok (0 tests in 0.0 s, jobs=0)`)
    return
  }

  const jobs = Math.max(1, Math.min(names.length, Number(process.env.STEVE_BROWSER_JOBS) || Math.min(4, availableParallelism())))
  const web = fileURLToPath(new URL("..", import.meta.url))
  const supervisor = createWebServerSupervisor({ webRoot: web })

  const handleSignal = (signal) => {
    console.log(`${label}: interrupted by ${signal}, shutting down web server`)
    void supervisor.close().finally(() => process.exit(1))
  }
  process.once("SIGINT", () => handleSignal("SIGINT"))
  process.once("SIGTERM", () => handleSignal("SIGTERM"))

  let result
  try {
    await supervisor.start()
    result = await runBrowserSuite({
      names,
      jobs,
      testFileFor: (name) => fileURLToPath(new URL(`${name}.browser.mjs`, import.meta.url)),
      supervisor,
      testLimitMs: TEST_LIMIT_MS,
    })
  } finally {
    await supervisor.close()
  }

  if (result.restarts.length > 0) {
    console.log(`[web-server] summary: ${result.restarts.length} restart(s) occurred during this run:`)
    for (const r of result.restarts) {
      console.log(`  #${r.attempt} at ${r.at}: port ${r.oldPort ?? "none"} -> ${r.newPort} (reason: ${r.reason})`)
    }
  }

  const total = (result.totalMs / 1000).toFixed(1)
  if (result.fatalServerError) {
    console.log(`${label}: aborted due to web server failure: ${result.fatalServerError}`)
  }
  if (result.failed.length || result.fatalServerError) {
    console.log(`${label}: ${result.failed.length}/${names.length} failed in ${total} s: ${result.failed.join(", ") || "none"}`)
    process.exit(1)
  }
  console.log(`${label}: ok (${names.length} tests in ${total} s, jobs=${jobs})`)
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) {
  await main()
}
