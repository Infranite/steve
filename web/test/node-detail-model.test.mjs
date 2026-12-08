import assert from "node:assert/strict"
import { test } from "node:test"
import {
  NODE_TABS,
  collectFleetAttentionItems,
  parseNodeTab,
  nodeHref,
  nodeActionItems,
  nodeTabBadges,
  nodeDiagnosticSnapshot,
} from "../src/node-detail-model.ts"
import { LOCAL_DRAIN_NOTICE_AFTER_MS } from "../src/device-model.ts"

const NOW = Date.UTC(2026, 10, 25, 10, 0)
const view = (extra = {}) => ({
  id: "n-1",
  name: "Design Mac",
  local: false,
  state: "active",
  linked: true,
  paused: false,
  running: 1,
  waiting: 0,
  max: 6,
  version: "0.2.112",
  fingerprint: "9e3f5a07c21b84d60f9a77e3b10c4d52",
  lastSeen: NOW - 15_000,
  ...extra,
})

test("parseNodeTab accepts 3 tabs and falls back to overview; nodeHref omits overview", () => {
  assert.deepEqual(NODE_TABS, ["overview", "harness", "settings"])
  for (const tab of NODE_TABS) assert.equal(parseNodeTab(tab), tab)
  assert.equal(parseNodeTab(undefined), "overview")
  assert.equal(parseNodeTab(""), "overview")
  assert.equal(parseNodeTab("work"), "overview")
  assert.equal(parseNodeTab("access"), "overview")
  assert.equal(parseNodeTab("version"), "overview")
  assert.equal(parseNodeTab("diagnostics"), "overview")
  assert.equal(parseNodeTab("unknown-tab"), "overview")
  assert.equal(nodeHref("n-1"), "#/settings/mydevices/nodes/n-1")
  assert.equal(nodeHref("n-1", "overview"), "#/settings/mydevices/nodes/n-1")
  assert.equal(nodeHref("n-1", "harness"), "#/settings/mydevices/nodes/n-1/harness")
  assert.equal(nodeHref("a/b", "settings"), "#/settings/mydevices/nodes/a%2Fb/settings")
})

test("nodeActionItems surfaces offline, file access, harness auth, upgrades and waiting sessions in severity order", () => {
  const v = view({
    version: "0.2.109",
    node: {
      node_id: "n-1",
      name: "Design Mac",
      fingerprint: "9e3f5a07c21b84d60f9a77e3b10c4d52",
      state: "active",
      linked: true,
      local: false,
      host: {
        os: "macos",
        arch: "aarch64",
        file_access: {
          status: "missing",
          full_disk_access: "missing",
          locations: [{ location: "documents", status: "missing", path: "/Users/example/Documents" }],
          executable_path: "/Users/example/.steve-node/services/node-boot-runner",
        },
      },
      upgrade: {
        build: { version: "0.2.109", commit: "abc", target: "aarch64-apple-darwin" },
        policy: "notify",
        can: true,
        reason: "outdated",
        latest: {
          operation_id: "op1",
          version: "0.2.112",
          from_version: "0.2.109",
          phase: "rolled_back",
          error: "timeout",
          requested_by: "owner",
          force: false,
          created: NOW - 60_000,
          updated: NOW - 30_000,
        },
      },
    },
  })
  const harnessReport = {
    state: "reported",
    checked_at: NOW,
    attempted_at: NOW,
    stale: false,
    refreshing: false,
    error: null,
    harnesses: [
      { id: "h1", name: "Fixture CLI", available: false, version: "1.0", adapter_version: "1.0", degraded_reason: "authentication_required", takeover: "managed", sessions_30d: 3, models: [], error: null, setup: null },
      { id: "h2", name: "Unused Broken CLI", available: false, version: "1.0", adapter_version: "1.0", degraded_reason: "initialize_failed", takeover: "unmanaged", sessions_30d: 0, models: [], error: null, setup: null },
    ],
  }
  const items = nodeActionItems(v, {
    hubVersion: "0.2.112",
    harnessReport,
    attentionCount: 2,
    canUpgrade: true,
  })
  assert.deepEqual(
    items.map((i) => [i.kind, i.tone, i.tab, i.command]),
    [
      ["upgradeFailed", "bad", "settings", "startUpgrade"],
      ["fileAccess", "warn", "settings", "recheckFileAccess"],
      ["harnessAuth", "warn", "harness", "openTab"],
      ["sessionsWaiting", "warn", "overview", "openTab"],
    ],
  )
  assert.equal(items[0].rolledBack, true)

  const preSwitch = view({
    version: "0.2.109",
    node: {
      node_id: "n-1",
      name: "Design Mac",
      fingerprint: "9e3f5a07c21b84d60f9a77e3b10c4d52",
      state: "active",
      linked: true,
      local: false,
      upgrade: {
        build: { version: "0.2.109", commit: "abc", target: "aarch64-apple-darwin" },
        policy: "notify",
        can: true,
        reason: "outdated",
        latest: {
          operation_id: "op_stage",
          version: "0.2.112",
          from_version: "0.2.109",
          phase: "failed",
          failure: { step: "staging", code: "stage_stall", switched: false },
          requested_by: "usr_owner",
          force: false,
          created: NOW - 60_000,
          updated: NOW - 30_000,
        },
      },
    },
  })
  const preItems = nodeActionItems(preSwitch, { hubVersion: "0.2.112", canUpgrade: true })
  assert.equal(preItems[0].kind, "upgradeFailed")
  assert.equal(preItems[0].rolledBack, false)
  assert.equal(preItems[0].failureStep, "staging")
  const badges = nodeTabBadges(v, items, { activeSessions: 3, harnessInUseCount: 1 })
  assert.deepEqual(badges.settings, { count: 2, tone: "bad" })
  assert.deepEqual(badges.harness, { count: 1, tone: "warn" })
  assert.deepEqual(badges.overview, { count: 2, tone: "warn" })

  // initialize_failed on a managed tool triggers both L0 item and harness tab bad count
  const initBrokenReport = {
    state: "reported",
    checked_at: NOW,
    attempted_at: NOW,
    stale: false,
    refreshing: false,
    error: null,
    harnesses: [
      { id: "h1", name: "Fixture CLI", available: false, version: "1.0", adapter_version: "1.0", degraded_reason: "initialize_failed", takeover: "managed", sessions_30d: 1, models: [], error: "handshake failed", setup: null },
    ],
  }
  const brokenItems = nodeActionItems(view(), { hubVersion: "0.2.112", harnessReport: initBrokenReport })
  const brokenBadges = nodeTabBadges(view(), brokenItems)
  assert.deepEqual(brokenItems.map((i) => [i.kind, i.tone]), [["harnessBroken", "bad"]])
  assert.deepEqual(brokenBadges.harness, { count: 1, tone: "bad" })
  const fleetBroken = collectFleetAttentionItems([view()], { hubVersion: "0.2.112", harnesses: { "n-1": initBrokenReport } })
  assert.deepEqual(fleetBroken.map((i) => [i.node.id, i.kind, i.tone]), [["n-1", "harnessBroken", "bad"]])
})

test("nodeActionItems handles offline (only when queued or exclusive bots exist), upgrading, pending and revoked cleanly", () => {
  const offIdle = view({
    linked: false,
    node: {
      node_id: "n-off-idle",
      name: "iMac",
      fingerprint: "abcd",
      state: "active",
      linked: false,
      local: false,
      offline: { reason: "unreachable", since: NOW - 3_600_000, duration_ms: 3_600_000 },
    },
  })
  assert.equal(nodeActionItems(offIdle, { hubVersion: "0.2.112" }).length, 0)

  const offBusy = view({
    linked: false,
    queuedSessions: 1,
    node: {
      node_id: "n-off",
      name: "iMac",
      fingerprint: "abcd",
      state: "active",
      linked: false,
      local: false,
      offline: { reason: "unreachable", since: NOW - 3_600_000, duration_ms: 3_600_000 },
    },
  })
  const offItems = nodeActionItems(offBusy, { hubVersion: "0.2.112" })
  assert.equal(offItems.length, 1)
  assert.equal(offItems[0].kind, "offline")
  assert.equal(offItems[0].tab, "settings")

  const upgrading = view({
    running: 2,
    node: {
      node_id: "n-up",
      name: "Builder",
      fingerprint: "abcd",
      state: "active",
      linked: true,
      local: false,
      running: 2,
      upgrade: {
        policy: "notify",
        can: false,
        reason: "busy",
        latest: { operation_id: "op2", version: "0.2.112", from_version: "0.2.109", phase: "draining", requested_by: "owner", force: false, created: NOW, updated: NOW },
      },
    },
  })
  const upItems = nodeActionItems(upgrading, { hubVersion: "0.2.112", canUpgrade: true })
  assert.deepEqual(upItems.map((i) => [i.kind, i.command, i.tone]), [["upgradeRunning", "switchUpgradeNow", "info"]])

  assert.deepEqual(nodeActionItems(view({ state: "revoked", linked: false })), [])
})

test("nodeActionItems surfaces available harness updates with shared upgrade command and session count", () => {
  const harnessUpdates = {
    report: {
      node: "n-1",
      checking: false,
      harnesses: [
        {
          harness: "h-brew",
          name: "Brew Runtime",
          can_upgrade: true,
          active_sessions: 2,
          components: [
            {
              id: "cli",
              name: "Brew CLI",
              managed: false,
              source: "homebrew_cask",
              upgrade_method: "homebrew_cask",
              upgrade_command: "brew upgrade --cask fixture",
              can_upgrade: true,
              state: "available",
              installed: "1.0.0",
              latest: "2.0.0",
            },
          ],
        },
      ],
    },
    at: NOW,
    runs: {},
    retryable_unknown: [],
    auto_upgrade: { enabled: false, harnesses: {} },
    error: null,
    code: null,
  }
  const ownerItems = nodeActionItems(view(), {
    hubVersion: "0.2.112",
    harnessUpdates,
    canUpgradeHarness: true,
  })
  assert.deepEqual(
    ownerItems.map((i) => ({ kind: i.kind, tone: i.tone, tab: i.tab, command: i.command, count: i.count, names: i.names, running: i.running })),
    [{ kind: "harnessUpdatesAvailable", tone: "warn", tab: "harness", command: "upgradeHarnesses", count: 1, names: ["Brew Runtime"], running: 2 }],
  )
  const memberItems = nodeActionItems(view(), {
    hubVersion: "0.2.112",
    harnessUpdates,
    canUpgradeHarness: false,
  })
  assert.equal(memberItems[0].command, "openTab")
  const badges = nodeTabBadges(view(), ownerItems, { activeSessions: 2, harnessReadyCount: 1 })
  assert.deepEqual(badges.harness, { count: 1, tone: "warn" })
})

test("nodeDiagnosticSnapshot produces sanitized read-only state matching vitals and harness summaries", () => {
  const snap = nodeDiagnosticSnapshot(view(), {
    hubVersion: "0.2.112",
    now: NOW,
    vitals: {
      latest: { at: NOW, sampled_at: NOW, cpus: 8, load: [1, 1, 1], mem_total: 16 * 2 ** 30, mem_available: 8 * 2 ** 30, roots: [], sessions: 1, rtt_ms: 12 },
      series: [],
      gaps: [{ from: NOW - 120_000, to: NOW - 60_000 }],
      sampling: { interval_ms: 60_000, stale_after_ms: 180_000, now: NOW },
      tokens: { per_minute: 500, today: 12_000 },
    },
  })
  assert.equal(snap.captured_at, new Date(NOW).toISOString())
  assert.equal(snap.node.id, "n-1")
  assert.equal(snap.vitals?.gaps_count, 1)
  assert.equal(snap.vitals?.tokens.today, 12_000)
})

test("nodeActionItems surfaces single upgradeRequired item and suppresses harness errors on upgrade_only link", () => {
  const stale = view({
    version: "0.9.0",
    hubVersion: "0.11.1",
    linkMode: "upgrade_only",
    protocolOlder: "node",
    node: {
      node_id: "n-stale",
      name: "MacBook Pro",
      fingerprint: "abcd",
      state: "active",
      linked: true,
      local: false,
      link_mode: "upgrade_only",
      protocol: 12,
      protocol_older: "node",
      node_version: "0.9.0",
      hub_version: "0.11.1",
      upgrade: {
        build: { version: "0.9.0", commit: "abc", target: "aarch64-apple-darwin" },
        policy: "notify",
        can: true,
        reason: "outdated",
      },
    },
  })
  const items = nodeActionItems(stale, {
    hubVersion: "0.11.1",
    harnessReport: { state: "upgrade_required", checked_at: null, attempted_at: null, stale: false, refreshing: false, error: null, harnesses: [] },
    harnessesError: "should be suppressed on upgrade_only",
    canUpgrade: true,
  })
  assert.deepEqual(
    items.map((i) => [i.kind, i.tone, i.tab, i.command, i.from, i.version]),
    [["upgradeRequired", "bad", "settings", "startUpgrade", "0.9.0", "0.11.1"]],
  )
  const snap = nodeDiagnosticSnapshot(stale, { hubVersion: "0.11.1", now: NOW })
  assert.equal(snap.node.link_mode, "upgrade_only")
  assert.equal(snap.node.protocol, 12)
  assert.equal(snap.node.hub_version, "0.11.1")
})

test("nodeActionItems surfaces fileAccess for local macOS Nodes and skips non-macOS not_applicable", () => {
  const localMac = view({
    id: "local",
    local: true,
    node: {
      node_id: "local",
      name: "Hub Mac",
      fingerprint: "abcd",
      state: "active",
      linked: true,
      local: true,
      host: {
        os: "macos",
        arch: "aarch64",
        file_access: {
          status: "missing",
          full_disk_access: "missing",
          locations: [{ location: "documents", status: "missing", path: "/Users/example/Documents" }],
          executable_path: "/Users/example/.steve/current/bin/steve-hub",
        },
      },
    },
  })
  const macItems = nodeActionItems(localMac, { hubVersion: "0.2.112" })
  assert.deepEqual(
    macItems.map((i) => [i.kind, i.tone, i.tab, i.command, i.locations]),
    [["fileAccess", "warn", "settings", "recheckFileAccess", ["documents"]]],
  )

  const localLinux = view({
    id: "local",
    local: true,
    node: {
      node_id: "local",
      name: "Hub Linux",
      fingerprint: "abcd",
      state: "active",
      linked: true,
      local: true,
      host: {
        os: "linux",
        arch: "x86_64",
        file_access: {
          status: "not_applicable",
          full_disk_access: "not_applicable",
          locations: [],
        },
      },
    },
  })
  assert.deepEqual(nodeActionItems(localLinux, { hubVersion: "0.2.112" }), [])

  const unconfinedNode = view({
    node: {
      node_id: "n-1",
      name: "Unconfined",
      fingerprint: "abcd",
      state: "active",
      linked: true,
      local: false,
      host: {
        os: "linux",
        arch: "x86_64",
        confinement: { state: "unconfined", reason: "bubblewrap missing" },
      },
    },
  })
  const unconfItems = nodeActionItems(unconfinedNode, { hubVersion: "0.2.112" })
  assert.deepEqual(
    unconfItems.map((i) => [i.kind, i.tone, i.tab, i.confinementReason]),
    [["unconfined", "warn", "settings", "bubblewrap missing"]],
  )
  const snapUnconf = nodeDiagnosticSnapshot(unconfinedNode, { hubVersion: "0.2.112", now: NOW })
  assert.deepEqual(snapUnconf.host.confinement, { state: "unconfined", reason: "bubblewrap missing" })
})

test("nodeActionItems surfaces local Node draining with owner switchUpgradeNow and long-wait tone", () => {
  const baseLocal = (localUpdating) => view({
    id: "local",
    local: true,
    version: "0.18.0",
    hubVersion: "0.19.0",
    localUpdating,
  })
  const shortItems = nodeActionItems(
    baseLocal({ running: 2, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - 15_000, switching: false }),
    { hubVersion: "0.19.0", canSwitchLocal: true, now: NOW },
  )
  assert.deepEqual(
    shortItems.map((i) => [i.kind, i.tone, i.tab, i.command, i.running, i.local]),
    [["upgradeRunning", "info", "settings", "switchUpgradeNow", 2, true]],
  )

  const fleetShort = collectFleetAttentionItems(
    [baseLocal({ running: 2, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - 15_000, switching: false })],
    { hubVersion: "0.19.0", canSwitchLocal: true, now: NOW },
  )
  assert.deepEqual(
    fleetShort.map((i) => [i.node.id, i.kind, i.tone, i.command]),
    [["local", "upgradeRunning", "info", "switchUpgradeNow"]],
  )

  const longItems = nodeActionItems(
    baseLocal({ running: 2, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - LOCAL_DRAIN_NOTICE_AFTER_MS - 1_000, switching: false }),
    { hubVersion: "0.19.0", canSwitchLocal: true, now: NOW },
  )
  assert.deepEqual(
    longItems.map((i) => [i.kind, i.tone, i.tab, i.command]),
    [["upgradeRunning", "warn", "settings", "switchUpgradeNow"]],
  )

  const switchingItems = nodeActionItems(
    baseLocal({ running: 2, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - LOCAL_DRAIN_NOTICE_AFTER_MS - 1_000, switching: true }),
    { hubVersion: "0.19.0", canSwitchLocal: true, now: NOW },
  )
  assert.deepEqual(
    switchingItems.map((i) => [i.kind, i.tone, i.tab, i.command, i.running, i.switching]),
    [["upgradeRunning", "info", "settings", "openTab", 2, true]],
  )

  const naturalSwitchingItems = nodeActionItems(
    baseLocal({ running: 0, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - 15_000, switching: true }),
    { hubVersion: "0.19.0", canSwitchLocal: true, now: NOW },
  )
  assert.deepEqual(
    naturalSwitchingItems.map((i) => [i.kind, i.tone, i.tab, i.command, i.running, i.switching]),
    [["upgradeRunning", "info", "settings", "openTab", 0, true]],
  )

  for (const canSwitchLocal of [false, undefined]) {
    const memberShort = nodeActionItems(
      baseLocal({ running: 2, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - 15_000, switching: false }),
      { hubVersion: "0.19.0", ...(canSwitchLocal !== undefined ? { canSwitchLocal } : {}), now: NOW },
    )
    assert.deepEqual(
      memberShort.map((i) => [i.kind, i.tone, i.tab, i.command]),
      [["upgradeRunning", "info", "settings", "openTab"]],
    )

    const memberLong = nodeActionItems(
      baseLocal({ running: 2, from_version: "0.18.0", to_version: "0.19.0", draining_since: NOW - LOCAL_DRAIN_NOTICE_AFTER_MS - 1_000, switching: false }),
      { hubVersion: "0.19.0", ...(canSwitchLocal !== undefined ? { canSwitchLocal } : {}), now: NOW },
    )
    assert.deepEqual(
      memberLong.map((i) => [i.kind, i.tone, i.tab, i.command]),
      [["upgradeRunning", "warn", "settings", "openTab"]],
    )
  }
})
