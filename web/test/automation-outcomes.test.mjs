import assert from "node:assert/strict"
import { test } from "node:test"
import {
  blockedGroupsOf,
  flowCountsMap,
  groupCountOf,
  isSignalGroupKey,
  repairActionKey,
  repairHrefFor,
  signalDotOf,
  signalGroupOf,
  signalInlineReason,
  signalRowKey,
  signalStatsOf,
} from "../src/auto/outcome-model.ts"

test("signalStatsOf trusts complete server-side counts beyond the 500-item page cap and falls back cleanly for legacy mocks", () => {
  // Server-side aggregation: 525 total, 3 failed, 2 blocked, 4 linked — even when items only carries 2 recent recorded rows.
  const full = signalStatsOf({
    stats: { total: 525, need: 1, failed: 3, blocked: 2, item: 5, linked: 4, quiet: 510 },
    items: [
      { id: "e1", group_key: null, outcome: "recorded", outcome_label: "只记录", reason: "", received: 2 },
      { id: "e2", group_key: null, outcome: "recorded", outcome_label: "只记录", reason: "", received: 1 },
    ],
  })
  assert.deepEqual(full, { total: 525, need: 1, failed: 3, blocked: 2, item: 5, linked: 4, quiet: 510 })
  assert.equal(groupCountOf("failed", 0, full), 3)
  assert.equal(groupCountOf("blocked", 0, full), 2)
  assert.equal(groupCountOf("item", 2, full), 9)

  // Legacy fixture without failed/blocked/linked fields falls back to counting items.
  const legacy = signalStatsOf({
    stats: { total: 2, need: 0, item: 0, quiet: 1 },
    items: [
      { id: "e1", group_key: null, outcome: "failed", outcome_label: "系统失败", reason: "boom", received: 2 },
      { id: "e2", group_key: null, outcome: "blocked", outcome_label: "环境受阻", reason: "cli old", received: 1 },
    ],
  })
  assert.equal(legacy.failed, 1)
  assert.equal(legacy.blocked, 1)
  assert.equal(legacy.linked, 0)
})

test("flowCountsMap prefers full server-side by_flow counts and separates failed from blocked", () => {
  const fromServer = flowCountsMap({
    by_flow: [
      { flow_id: "flw_a", failed: 4, blocked: 0 },
      { flow_id: "flw_b", failed: 0, blocked: 7 },
      { flow_id: "flw_c", failed: 1, blocked: 2 },
    ],
    items: [],
  })
  assert.deepEqual(fromServer.get("flw_a"), { failed: 4, blocked: 0 })
  assert.deepEqual(fromServer.get("flw_b"), { failed: 0, blocked: 7 })
  assert.deepEqual(fromServer.get("flw_c"), { failed: 1, blocked: 2 })

  const fallback = flowCountsMap({
    items: [
      { id: "1", group_key: null, outcome: "failed", outcome_label: "", reason: "", flow: { id: "flw_1", name: "A", kind: "flow" }, received: 1 },
      { id: "2", group_key: null, outcome: "blocked", outcome_label: "", reason: "", flow: { id: "flw_1", name: "A", kind: "flow" }, received: 2 },
      { id: "3", group_key: null, outcome: "ignored", outcome_label: "", reason: "", flow: { id: "flw_1", name: "A", kind: "flow" }, received: 3 },
    ],
  })
  assert.deepEqual(fallback.get("flw_1"), { failed: 1, blocked: 1 })
})

test("blockedGroupsOf deduplicates blockers and repairHrefFor routes each repair target cleanly", () => {
  const nodeBlocker = { kind: "node_unavailable", code: "local_node_updating", repair: "devices" }
  const connBlocker = { kind: "connection_unavailable", code: "token_expired", repair: "connections", adapter: "github_app" }
  const genericConnBlocker = { kind: "connection_unavailable", code: "missing_auth", repair: "connections" }
  const modelBlocker = { kind: "environment", code: "model_unconfigured", repair: "models" }

  assert.equal(repairHrefFor(nodeBlocker, "#/devices/nodes/local/harness"), "#/devices/nodes/local/harness")
  assert.equal(repairActionKey(nodeBlocker), "devices")
  assert.equal(repairHrefFor(connBlocker, "#/devices"), "#/auto/source/github_app")
  assert.equal(repairActionKey(connBlocker), "connections")
  assert.equal(repairHrefFor(genericConnBlocker, "#/devices"), "#/accounts")
  assert.equal(repairHrefFor(modelBlocker, "#/devices"), "#/settings/models")
  assert.equal(repairActionKey(modelBlocker), "models")
  assert.equal(repairHrefFor(null, "#/devices"), "#/devices")

  const grouped = blockedGroupsOf({
    items: [
      { id: "b1", group_key: null, outcome: "blocked", outcome_label: "本机 Node 正在升级", reason: "正在升级", blocker: nodeBlocker, received: 10 },
      { id: "b2", group_key: null, outcome: "blocked", outcome_label: "本机 Node 正在升级", reason: "正在升级（最新）", blocker: nodeBlocker, received: 20 },
      { id: "b3", group_key: null, outcome: "blocked", outcome_label: "GitHub 授权失效", reason: "请重新授权", blocker: connBlocker, received: 15 },
    ],
  })
  assert.equal(grouped.length, 2)
  assert.equal(grouped[0].count, 2)
  assert.equal(grouped[0].reason, "正在升级（最新）")
  assert.equal(grouped[1].count, 1)
  assert.equal(grouped[1].blocker?.adapter, "github_app")
})

test("signalGroupOf splits failed, blocked, and structured skip_reason groups cleanly", () => {
  assert.equal(signalGroupOf({ outcome: "need" }), "need")
  assert.equal(signalGroupOf({ outcome: "failed" }), "failed")
  assert.equal(signalGroupOf({ outcome: "blocked" }), "blocked")
  assert.equal(signalGroupOf({ outcome: "item" }), "item")
  assert.equal(signalGroupOf({ outcome: "linked" }), "item")
  assert.equal(signalGroupOf({ outcome: "digest" }), "digest")
  assert.equal(signalGroupOf({ outcome: "ignored", skip_reason: "target_stale" }), "ignored_stale")
  assert.equal(signalGroupOf({ outcome: "ignored", skip_reason: "rule_skipped" }), "ignored_rule")
  assert.equal(signalGroupOf({ outcome: "ignored", skip_reason: null }), "ignored")
  assert.equal(signalGroupOf({ outcome: "recorded" }), "recorded")
  assert.equal(signalGroupOf({ outcome: "pending" }), "pending")

  assert.equal(isSignalGroupKey("blocked"), true)
  assert.equal(isSignalGroupKey("ignored_stale"), true)
  assert.equal(isSignalGroupKey("unknown"), false)
  assert.equal(signalDotOf("blocked"), "wait")
  assert.equal(signalDotOf("failed"), "fail")
})

test("signalInlineReason avoids repeating group headers and signalRowKey keeps distinct skip/block reasons separate", () => {
  assert.equal(signalInlineReason({ outcome: "blocked", outcome_label: "环境受阻", reason: "CLI 版本过旧" }, "环境受阻"), "CLI 版本过旧")
  assert.equal(signalInlineReason({ outcome: "ignored", outcome_label: "PR 已合并", reason: "" }, "已跳过 · 对象已变化"), "PR 已合并")
  assert.equal(signalInlineReason({ outcome: "recorded", outcome_label: "只记录", reason: "" }, "只记录"), "")

  const staleKey = signalRowKey({ id: "1", group_key: "repo/x", outcome: "ignored", skip_reason: "target_stale" })
  const ruleKey = signalRowKey({ id: "2", group_key: "repo/x", outcome: "ignored", skip_reason: "rule_skipped" })
  assert.notEqual(staleKey, ruleKey)

  const blockA = signalRowKey({ id: "3", group_key: "repo/x", outcome: "blocked", blocker: { kind: "node_unavailable", code: "local_node_updating", repair: "devices" } })
  const blockB = signalRowKey({ id: "4", group_key: "repo/x", outcome: "blocked", blocker: { kind: "harness_unavailable", code: "cli_too_old", repair: "devices" } })
  assert.notEqual(blockA, blockB)
})
