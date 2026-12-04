import assert from "node:assert/strict"
import { test } from "node:test"
import { CHECK_RATE_LIMITED_STALE_MS, CHECK_TRANSIENT_STALE_MS, checkStale, committedFailure, downloadPercent, enableOneClick, installLabel, macosConfirmCommand, macosOneShotUpgradeCommand, macosRollbackCommand, operationTitle, restoredVersion, serviceCommands, showUpgradeDrain, stageIndex, stageLabel, summarizeDrainRequests, upgradeGuide, upgradeStages, verifyUpgrade } from "../src/upgrade-guide.ts"
import i18n from "../src/i18n/index.ts"

const home = "/Users/example/.steve", repo = "/Users/example/Agents/steve"

test("a local signing identity uses release packages and has an offline diagnostic entry", () => {
  const g = upgradeGuide({ kind: "local_release", home, release: "0.2.17-local-51826fc", repo }, "v0.2.20")
  const commands = g.steps.map(s => s.command).filter(Boolean)
  assert.deepEqual(commands, [], "a missing upgrade prerequisite must not send ordinary users to a compiler")
  assert.match(g.summary, /预编译发行包/)
  assert.match(g.backup, /\/Users\/example\/\.steve\/backups/)
  assert.match(g.recovery.join("\n"), /新版本和数据库会保留/)
  assert.deepEqual(serviceCommands("/opt/Steve data"), [
    "steve hub status --home '/opt/Steve data'",
    "steve hub doctor --home '/opt/Steve data'",
  ])
  assert.equal(g.steps.at(-1).title, "回到本页核对")
})

test("each other installation gets its own way, never legacy scripts", () => {
  const script = upgradeGuide({ kind: "release_script", home, repo }, "0.2.20")
  assert.ok(script.steps.some(s => s.command === `steve hub doctor --home ${home}`))
  assert.ok(script.steps.some(s => s.command === `steve setup --home ${home}`))
  assert.match(script.recovery.join("\n"), /steve hub restart --home/)
  const source = upgradeGuide({ kind: "source", home, repo }, "0.2.20")
  assert.match(source.steps[0].command, /steve-hub --admin backup --reason pre-upgrade/, "source runs back up before anything else")
  assert.ok(source.steps.some(s => s.command?.includes("git -C /Users/example/Agents/steve checkout v0.2.20")))
  const external = upgradeGuide({ kind: "external", home }, "0.2.20")
  assert.equal(external.steps.filter(s => s.command).length, 0, "nothing to run when Steve can't tell who owns the files")
  for (const g of [script, source, external]) {
    const serialized = JSON.stringify(g)
    assert.ok(!serialized.includes("local-release.py"))
    assert.ok(!serialized.includes("ops/release.sh"))
    assert.ok(!serialized.includes("steve-service.py"))
    assert.ok(!serialized.includes("run-managed.sh"))
  }
})

test("progress follows the supervisor's journal and ends with this page's own check", () => {
  assert.equal(stageIndex("staging"), 0)
  assert.equal(stageIndex("backing_up"), 3)
  assert.equal(stageIndex("committed"), stageIndex("verifying"))
  assert.equal(stageIndex("succeeded"), upgradeStages.length - 1)
  assert.equal(stageIndex("rolled_back"), -1, "a failure is shown as recovery, not as a step")
})

test("upgraded only when the Hub, the served web, this page and health all agree", () => {
  const healthy = { ok: true, version: "0.2.20", web_version: "0.2.20", drain: false, recovery: { state: "ok" } }
  assert.equal(verifyUpgrade("v0.2.20", healthy, "0.2.20").done, true)
  const stale = verifyUpgrade("0.2.20", healthy, "0.2.17")
  assert.deepEqual([stale.done, stale.needsReload], [false, true], "an old page asks for a reload, it never claims success")
  const oldHub = verifyUpgrade("0.2.20", { ...healthy, version: "0.2.17" }, "0.2.20")
  assert.deepEqual([oldHub.done, oldHub.needsReload, oldHub.items.find(i => i.key === "hub").ok], [false, false, false])
  assert.equal(verifyUpgrade("0.2.20", { ...healthy, web_version: "0.2.17" }, "0.2.20").done, false, "a mixed pair is not upgraded")
  assert.equal(verifyUpgrade("0.2.20", { ...healthy, drain: true }, "0.2.20").done, false, "still in maintenance")
  assert.equal(verifyUpgrade("0.2.20", { ...healthy, recovery: { state: "failed" } }, "0.2.20").done, false)
  assert.equal(verifyUpgrade("0.2.20", { ...healthy, recovery: { state: "partial" } }, "0.2.20").done, true)
  const down = verifyUpgrade("0.2.20", null, "0.2.20")
  assert.deepEqual([down.done, down.items[0].detail], [false, "暂时连不上服务"])
})

test("only measured download bytes supply a percentage", () => {
  const p = (received_bytes, total_bytes, step = "downloading") => ({ step, download: { received_bytes, total_bytes } })
  assert.equal(downloadPercent(p(5, 10)), 50)
  assert.equal(downloadPercent(p(999, 1000)), 99, "rounding must not announce a finished download")
  assert.equal(downloadPercent(p(1000, 1000)), 100)
  for (const progress of [undefined, p(0, 0), p(20, 10), p(-1, 10), p(1, Infinity), p(10, 10, "signing")]) {
    assert.equal(downloadPercent(progress), undefined, "unknown progress is not a fabricated percent")
  }
  assert.equal(stageLabel("staging"), "下载并校验")
  assert.equal(stageLabel("backingUp"), "备份数据库")
  assert.equal(enableOneClick("local_release"), undefined, "no Keychain migration asked of a local build any more")
  assert.match(enableOneClick("release_script"), /steve setup/)
  assert.doesNotMatch(enableOneClick("release_script"), /run-managed\.sh/)
})

test("the instance manager's page checks by itself when the last answer is missing or old, never during an upgrade", () => {
  const now = 10 * 3600_000
  const capability = { managed: false, can_execute: true, reason: "", owner: true }
  const check = (age) => ({ status: "up_to_date", checked_at: now - age, version: "0.2.0", release_url: null, notes: null, error: null })
  assert.equal(checkStale({ capability, check: null, operation: null }, now), true)
  assert.equal(checkStale({ capability, check: check(60_000), operation: null }, now), false)
  assert.equal(checkStale({ capability, check: check(2 * 3600_000), operation: null }, now), true)
  assert.equal(checkStale({ capability: { ...capability, owner: false }, check: null, operation: null }, now), false, "a check is the owner's to spend")
  assert.equal(checkStale({ capability: { ...capability, owner: undefined }, check: null, operation: null }, now), false, "an older Hub doesn't say")
  assert.equal(checkStale({ capability, check: null, operation: { phase: "staging" } }, now), false)
  assert.equal(checkStale({ capability, check: null, operation: { phase: "failed" } }, now), true)
})

test("a failure after the switch is recognised by typed error_code regardless of error wording", () => {
  assert.equal(committedFailure({ phase: "failed", error: "any localized text", error_code: "committed_startup_failed" }), true)
  assert.equal(committedFailure({ phase: "failed", error: "Upgrade committed without code" }), false)
  assert.equal(committedFailure({ phase: "failed", error: "部署在切换前停止", error_code: null }), false)
  assert.equal(committedFailure({ phase: "rolled_back", error: "x", error_code: "committed_startup_failed" }), false)
})

test("legacy macOS launchd service provides the Rust one-shot upgrade command and manual rollback", () => {
  assert.ok(installLabel("legacy_macos_service").length > 0)
  const gWithVer = upgradeGuide({ kind: "legacy_macos_service", home, legacy_service: "run_sh" }, "v0.13.0", "Infranite/steve")
  assert.equal(
    gWithVer.steps[0].command,
    macosOneShotUpgradeCommand(home, "v0.13.0", "Infranite/steve"),
  )
  assert.match(gWithVer.steps[0].command, /\/tmp\/steve-upgrade\/bin\/steve-hub --local-release upgrade-macos --home \/Users\/example\/\.steve/)
  assert.match(gWithVer.steps[0].command, /releases\/download\/v0\.13\.0\/steve-0\.13\.0-aarch64-apple-darwin\.tar\.gz/)
  assert.equal(gWithVer.steps.length, 2)
  assert.ok(gWithVer.recovery.join("\n").includes(macosRollbackCommand(home)))
  assert.ok(gWithVer.recovery.join("\n").includes(macosConfirmCommand(home)))
  const gUnchecked = upgradeGuide({ kind: "legacy_macos_service", home, legacy_service: "run_managed_sh" }, "")
  assert.match(gUnchecked.steps[0].command, /brew upgrade steve && "\$\(brew --prefix steve\)\/libexec\/bin\/steve-hub" --local-release upgrade-macos --home \/Users\/example\/\.steve/)
  assert.equal(gUnchecked.steps.length, 1)
  const serialized = JSON.stringify([gWithVer, gUnchecked])
  assert.ok(!serialized.includes("ops/run.sh"))
  assert.ok(!serialized.includes("run-managed.sh"))
  assert.ok(!serialized.includes("steve-service.py"))
})

test("transient unavailable checks become stale sooner than healthy checks", () => {
  const now = 10 * 3600_000
  const capability = { managed: false, can_execute: true, reason: "", owner: true }
  const unavailable = (age, error_kind = "upstream_server") => ({ status: "unavailable", error_kind, checked_at: now - age, version: null, release_url: null, notes: null, error: "HTTP 500" })
  assert.equal(checkStale({ capability, check: unavailable(30_000), operation: null }, now), false)
  assert.equal(checkStale({ capability, check: unavailable(CHECK_TRANSIENT_STALE_MS + 1), operation: null }, now), true)
  assert.equal(checkStale({ capability, check: unavailable(CHECK_TRANSIENT_STALE_MS + 1, "rate_limited"), operation: null }, now), false)
  assert.equal(checkStale({ capability, check: unavailable(CHECK_RATE_LIMITED_STALE_MS + 1, "rate_limited"), operation: null }, now), true)
})

test("rolled-back and terminal-deploy titles name the exact target and restored versions in zh-CN and en", async () => {
  assert.equal(restoredVersion({ previous_version: "0.11.0", previous: "/Users/example/.steve/releases/0.11.0-local-51826fc" }), "0.11.0")
  assert.equal(restoredVersion({ previous: "/Users/example/.steve/releases/0.11.0-local-51826fc" }), "0.11.0")
  assert.equal(restoredVersion({ previous: "/Users/example/.steve/releases/0.11.0-550e8400-e29b-41d4-a716-446655440000" }), "0.11.0")
  assert.equal(restoredVersion({ previous: "/Users/example/.steve/releases/20261102-092840-46ac3591" }), null)

  assert.equal(operationTitle({ phase: "rolled_back", version: "0.12.0", previous_version: "0.11.0", previous: null }), "升级到 0.12.0 失败，已恢复到 0.11.0")
  assert.equal(operationTitle({ phase: "rolled_back", version: "v0.12.0", previous: "/Users/example/.steve/releases/0.11.0-local-51826fc" }), "升级到 0.12.0 失败，已恢复到 0.11.0")
  assert.equal(operationTitle({ phase: "rolled_back", version: "0.12.0", previous: null }), "升级到 0.12.0 失败，已恢复旧版本")
  assert.equal(operationTitle({ phase: "succeeded", version: "0.12.0", previous: null, source: "terminal_deploy" }), "已通过终端部署 0.12.0")

  await i18n.changeLanguage("en")
  try {
    assert.equal(operationTitle({ phase: "rolled_back", version: "0.12.0", previous_version: "0.11.0", previous: null }), "Upgrade to 0.12.0 failed, restored to 0.11.0")
    assert.equal(operationTitle({ phase: "rolled_back", version: "0.12.0", previous: null }), "Upgrade to 0.12.0 failed, restored to previous version")
    assert.equal(operationTitle({ phase: "succeeded", version: "0.12.0", previous: null, source: "terminal_deploy" }), "Deployed 0.12.0 via terminal")
  } finally {
    await i18n.changeLanguage("zh-CN")
  }
})

test("summarizeDrainRequests groups by route with oldest age first and showUpgradeDrain preserves timed-out blockers", () => {
  const now = 1_000_000
  const reqs = [
    { method: "POST", route: "/api/other", started_at: now - 15_000, age_ms: 15_000 },
    { method: "POST", route: "/api/channels/cleanup/preview", started_at: now - 300_000, age_ms: 250_000 },
    { method: "POST", route: "/api/channels/cleanup/preview", started_at: now - 90_000, age_ms: 90_000 },
  ]
  assert.deepEqual(summarizeDrainRequests(reqs, { active: true, now }), [
    { method: "POST", route: "/api/channels/cleanup/preview", count: 2, oldestAgeMs: 300_000 },
    { method: "POST", route: "/api/other", count: 1, oldestAgeMs: 15_000 },
  ])
  assert.deepEqual(summarizeDrainRequests(reqs, { active: false, now: now + 600_000 }), [
    { method: "POST", route: "/api/channels/cleanup/preview", count: 2, oldestAgeMs: 250_000 },
    { method: "POST", route: "/api/other", count: 1, oldestAgeMs: 15_000 },
  ])

  const blockedDrain = { maintenance: true, ready: false, running: { http_mutation: 1 }, acp: 0, node: 0, adapters_stopped: true, unknown_mail: 0, source_release_busy: false }
  const readyDrain = { ...blockedDrain, ready: true }
  assert.equal(showUpgradeDrain({ phase: "draining", drain: blockedDrain }), true)
  assert.equal(showUpgradeDrain({ phase: "failed", drain: blockedDrain }), true)
  assert.equal(showUpgradeDrain({ phase: "failed", drain: readyDrain }), false)
  assert.equal(showUpgradeDrain({ phase: "succeeded", drain: blockedDrain }), false)
})
