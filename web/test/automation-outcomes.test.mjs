import assert from "node:assert/strict"
import { test } from "node:test"
import {
  EMPTY_SIGNAL_STATS,
  blockedGroupsOf,
  flowCountsMap,
  groupCountOf,
  groupOutcomeFilter,
  isSignalGroupKey,
  repairActionKey,
  repairHrefFor,
  signalDotOf,
  signalGroupOf,
  signalInlineReason,
  signalRowKey,
  signalStatsOf,
  visibleOutcomeGroups,
} from "../src/auto/outcome-model.ts"

test("signalStatsOf, flowCountsMap, and blockedGroupsOf trust the strict server-side contract beyond the 500-item page cap", () => {
  const full = {
    stats: { total: 525, need: 1, failed: 3, blocked: 2, item: 5, linked: 4, quiet: 510 },
    by_flow: [
      { flow_id: "flw_a", failed: 3, blocked: 0 },
      { flow_id: "flw_b", failed: 0, blocked: 2 },
    ],
    blocked_groups: [
      {
        count: 2,
        label: "本机 Node 正在更新",
        reason: "本机 Node 正在更新，当前回合结束后将自动恢复",
        blocker: { kind: "node_unavailable", code: "local_node_updating", repair: "devices" },
        latest: 20,
      },
    ],
    items: [
      { id: "e1", group_key: null, outcome: "recorded", outcome_label: "只记录", reason: "", received: 2 },
      { id: "e2", group_key: null, outcome: "recorded", outcome_label: "只记录", reason: "", received: 1 },
    ],
  }

  assert.deepEqual(signalStatsOf(full), { total: 525, need: 1, failed: 3, blocked: 2, item: 5, linked: 4, quiet: 510 })
  assert.deepEqual(signalStatsOf(null), EMPTY_SIGNAL_STATS)
  assert.equal(groupCountOf("failed", 0, full.stats), 3)
  assert.equal(groupCountOf("blocked", 0, full.stats), 2)
  assert.equal(groupCountOf("item", 2, full.stats), 9)

  const counts = flowCountsMap(full)
  assert.deepEqual(counts.get("flw_a"), { failed: 3, blocked: 0 })
  assert.deepEqual(counts.get("flw_b"), { failed: 0, blocked: 2 })
  assert.equal(flowCountsMap(undefined).size, 0)

  const blocked = blockedGroupsOf(full)
  assert.equal(blocked.length, 1)
  assert.equal(blocked[0].count, 2)
  assert.deepEqual(blockedGroupsOf(undefined), [])
})

test("visibleOutcomeGroups retains non-empty groups pushed past the 500-item page cap and flags filtered fetch", () => {
  const stats = { total: 525, need: 0, failed: 3, blocked: 3, item: 0, linked: 1, quiet: 518 }
  const pageItems = [
    { id: "r1", group_key: null, outcome: "recorded", outcome_label: "只记录", reason: "", received: 100 },
    { id: "r2", group_key: null, outcome: "recorded", outcome_label: "只记录", reason: "", received: 99 },
  ]
  const groups = visibleOutcomeGroups(pageItems, stats)
  assert.deepEqual(groups.map((g) => g.key), ["failed", "blocked", "item", "recorded"])

  const failed = groups.find((g) => g.key === "failed")
  assert.equal(failed.totalCount, 3)
  assert.equal(failed.items.length, 0)
  assert.equal(failed.outcomeFilter, "failed")
  assert.equal(failed.needsFetch, true)

  const blocked = groups.find((g) => g.key === "blocked")
  assert.equal(blocked.totalCount, 3)
  assert.equal(blocked.items.length, 0)
  assert.equal(blocked.outcomeFilter, "blocked")
  assert.equal(blocked.needsFetch, true)

  const item = groups.find((g) => g.key === "item")
  assert.equal(item.totalCount, 1)
  assert.equal(item.outcomeFilter, "item,linked")
  assert.equal(item.needsFetch, true)

  const recorded = groups.find((g) => g.key === "recorded")
  assert.equal(recorded.needsFetch, false)
  assert.equal(groupOutcomeFilter("recorded"), null)

  // When all items of a group are already present on page 1, no extra filtered fetch is needed.
  const completeGroups = visibleOutcomeGroups(
    [{ id: "b1", group_key: null, outcome: "blocked", outcome_label: "环境受阻", reason: "cli old", received: 10 }],
    { total: 1, need: 0, failed: 0, blocked: 1, item: 0, linked: 0, quiet: 0 },
  )
  assert.equal(completeGroups.length, 1)
  assert.equal(completeGroups[0].needsFetch, false)
})

test("repairHrefFor and repairActionKey route each repair target cleanly", () => {
  const nodeBlocker = { kind: "node_unavailable", code: "local_node_updating", repair: "devices" }
  const connBlocker = { kind: "connection_unavailable", code: "token_expired", repair: "connections", adapter: "github_app" }
  const genericConnBlocker = { kind: "connection_unavailable", code: "missing_auth", repair: "connections" }
  const modelBlocker = { kind: "environment", code: "model_unconfigured", repair: "models" }

  assert.equal(repairHrefFor(nodeBlocker, "#/settings/mydevices/nodes/local/harness"), "#/settings/mydevices/nodes/local/harness")
  assert.equal(repairActionKey(nodeBlocker), "devices")
  assert.equal(repairHrefFor(connBlocker, "#/settings/mydevices"), "#/auto/source/github_app")
  assert.equal(repairActionKey(connBlocker), "connections")
  assert.equal(repairHrefFor(genericConnBlocker, "#/settings/mydevices"), "#/settings/connections/accounts")
  assert.equal(repairHrefFor(modelBlocker, "#/settings/mydevices"), "#/settings/models")
  assert.equal(repairActionKey(modelBlocker), "models")
  assert.equal(repairHrefFor(null, "#/settings/mydevices"), "#/settings/mydevices")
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

test("signalInlineReason avoids repeating group headers and signalRowKey distinguishes skip_reason, harness, node, adapter, and repair", () => {
  assert.equal(signalInlineReason({ outcome: "blocked", outcome_label: "环境受阻", reason: "CLI 版本过旧" }, "环境受阻"), "CLI 版本过旧")
  assert.equal(signalInlineReason({ outcome: "ignored", outcome_label: "PR 已合并", reason: "" }, "已跳过 · 对象已变化"), "PR 已合并")
  assert.equal(signalInlineReason({ outcome: "recorded", outcome_label: "只记录", reason: "" }, "只记录"), "")

  const staleKey = signalRowKey({ id: "1", group_key: "repo/x", outcome: "ignored", skip_reason: "target_stale" })
  const ruleKey = signalRowKey({ id: "2", group_key: "repo/x", outcome: "ignored", skip_reason: "rule_skipped" })
  assert.notEqual(staleKey, ruleKey)

  const claudeNodeA = signalRowKey({
    id: "3",
    group_key: "repo:acme/app",
    outcome: "blocked",
    blocker: { kind: "harness_unavailable", code: "cli_too_old", repair: "devices", harness: "claude-code", node: "node-a" },
  })
  const codexNodeB = signalRowKey({
    id: "4",
    group_key: "repo:acme/app",
    outcome: "blocked",
    blocker: { kind: "harness_unavailable", code: "cli_too_old", repair: "devices", harness: "codex", node: "node-b" },
  })
  assert.notEqual(claudeNodeA, codexNodeB)

  const ghApp = signalRowKey({
    id: "5",
    group_key: "repo:acme/app",
    outcome: "blocked",
    blocker: { kind: "connection_unavailable", code: "token_expired", repair: "connections", adapter: "github_app" },
  })
  const ghPat = signalRowKey({
    id: "6",
    group_key: "repo:acme/app",
    outcome: "blocked",
    blocker: { kind: "connection_unavailable", code: "token_expired", repair: "connections", adapter: "github_pat" },
  })
  assert.notEqual(ghApp, ghPat)

  const repairDevices = signalRowKey({
    id: "7",
    group_key: "repo:acme/app",
    outcome: "blocked",
    blocker: { kind: "environment", code: "missing_config", repair: "devices" },
  })
  const repairModels = signalRowKey({
    id: "8",
    group_key: "repo:acme/app",
    outcome: "blocked",
    blocker: { kind: "environment", code: "missing_config", repair: "models" },
  })
  assert.notEqual(repairDevices, repairModels)
})
