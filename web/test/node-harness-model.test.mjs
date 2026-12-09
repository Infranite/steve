import assert from "node:assert/strict"
import { test } from "node:test"
import {
  adapterInstallCliCommand,
  aggregateToolsAcrossNodes,
  attentionActionFor,
  authRecoveryMeta,
  effectiveDegradedReason,
  formatInstallCommand,
  harnessSection,
  harnessState,
  harnessSummary,
  partitionNodeHarnesses,
} from "../src/node-harness-model.ts"

const v = { linked: true }
const harness = (id, available = true, extra = {}) => ({
  id,
  name: id,
  available,
  version: "1.2",
  adapter_version: "3.4",
  models: [`${id}/model`],
  degraded_reason: null,
  installed: available === true,
  setup: null,
  error: null,
  ...extra,
})
const report = (hs = [], extra = {}) => ({
  state: "reported",
  checked_at: 1,
  attempted_at: 1,
  stale: false,
  refreshing: false,
  error: null,
  harnesses: hs,
  ...extra,
})

test("each summary uses only the supplied target report", () => {
  assert.equal(harnessSummary(v, report([harness("local-adapter")])), "1 个工具可用")
  assert.equal(harnessSummary(v, report([harness("local-adapter", true, { takeover: "managed" })])), "使用中：local-adapter")
  assert.equal(harnessSummary(v, report([harness("remote-adapter")])), "1 个工具可用")
  assert.match(harnessSummary(v, report()), /没有可用/)
  assert.match(harnessSummary(v, report([harness("absent", false)])), /没有可用/)
  assert.match(harnessSummary(v, report([harness("unprobed", null)])), /尚未探测/)
})

test("missing, unsupported, failed and offline reports are distinct from an empty success", () => {
  assert.match(harnessSummary(v), /尚未报告/)
  assert.match(harnessSummary(v, report([], { state: "unsupported" })), /不支持 AI 工具探测/)
  assert.match(harnessSummary(v, report([], { state: "failed", checked_at: null })), /探测失败.*重新/)
  assert.match(harnessSummary(v, report([harness("old")], { state: "failed" })), /探测失败.*上次/)
  assert.match(harnessSummary({ linked: false }), /离线.*尚无/)
  assert.match(harnessSummary({ linked: false }, report([harness("old")])), /离线.*过期/)
  assert.match(harnessSummary(v, report([harness("old")], { stale: true })), /过期.*1 个工具/)
})

test("installation and unknown availability have separate labels", () => {
  assert.equal(harnessState(harness("h", null)), "unknown")
  assert.equal(harnessState(harness("h", false, { installed: true, degraded_reason: "authentication_required" })), "authentication_required")
  assert.equal(harnessState(harness("h", false, { installed: true, degraded_reason: "command_not_in_service_path" })), "unavailable")
  assert.equal(harnessState(harness("h", false, { installed: false, setup: { state: "not_installed", components: [], can_install: false } })), "not_installed")
  assert.equal(harnessState(harness("h", false, { installed: true, setup: { state: "installing", components: [], can_install: false } })), "installing")
  assert.equal(harnessState(harness("h", false, { installed: true, degraded_reason: "initialize_failed" })), "unavailable")
  assert.equal(harnessState(harness("h")), "ready")
})

test("upgrade_only link explains version mismatch instead of probe failure", () => {
  const stale = { linked: true, linkMode: "upgrade_only", version: "0.9.0", hubVersion: "0.11.1", protocolOlder: "node" }
  assert.equal(
    harnessSummary(stale, report([], { state: "upgrade_required" })),
    "Node 版本 0.9.0 低于 Hub 0.11.1，升级后才能探测工具",
  )
  assert.equal(
    harnessSummary(stale, report([], { state: "failed" })),
    "Node 版本 0.9.0 低于 Hub 0.11.1，升级后才能探测工具",
  )
})

test("partitionNodeHarnesses separates inUse, available, and collapsed deterministically", () => {
  const item = (id, name, probe, update = null) => ({ id, name, probe, update, receipt: null, autoFailed: null })
  const partitioned = partitionNodeHarnesses([
    item("zebra", "Zebra CLI", harness("zebra", true, { takeover: "standby" })),
    item("alpha", "Alpha CLI", harness("alpha", true, { takeover: "standby" })),
    item("missing-cmd", "Missing Cmd", harness("missing-cmd", false, { installed: true, takeover: "managed", degraded_reason: "adapter_missing" })),
    item("path-mismatch", "Path Mismatch CLI", harness("path-mismatch", false, {
      installed: true,
      takeover: "managed",
      version: "",
      degraded_reason: "command_not_in_service_path",
      missing_command: {
        kind: "command_not_in_service_path",
        command: "agy",
        service_path: "/usr/bin:/bin",
        login_shell_path: "/Users/example/.local/bin/agy",
        login_shell: "/bin/zsh",
        refresh_command: "steve node refresh-env",
      },
    })),
    item("missing-acp", "Pi", harness("pi", false, {
      installed: true,
      takeover: "managed",
      version: "",
      degraded_reason: "adapter_package_missing",
      missing_command: {
        kind: "adapter_package_missing",
        command: "openma-pi-acp",
        adapter_package: "@openma/pi-acp",
        detected_cli: "pi",
        cli_service_path: "/usr/local/bin/pi",
        service_path: "/usr/local/bin:/usr/bin:/bin",
        refresh_command: "steve node refresh-env",
      },
      setup: {
        state: "not_installed",
        components: [{ id: "adapter", name: "Pi", package: "@openma/pi-acp", status: "missing" }],
        can_install: false,
        blocked_reason: "exec_denied",
      },
    })),
    item("outdated", "Outdated CLI", harness("outdated", false, { installed: true, takeover: "managed", degraded_reason: "version_outdated" })),
    item("need-auth", "Auth CLI", harness("need-auth", false, {
      installed: true,
      takeover: "managed",
      degraded_reason: "authentication_required",
      manual_login_command: "auth-cli login",
    })),
    item("broken-unused", "Broken Unused CLI", harness("broken-unused", false, { installed: true, takeover: "unmanaged", degraded_reason: "initialize_failed" })),
    item("stopped-by-user", "Disabled CLI", harness("stopped-by-user", true, { installed: true, takeover: "disabled" })),
    item("absent-b", "Beta Absent", harness("absent-b", false, { installed: false, takeover: "unmanaged", version: "" })),
    item("absent-a", "Alpha Installable", harness("absent-a", false, {
      installed: false,
      takeover: "unmanaged",
      version: "",
      setup: { state: "not_installed", components: [], can_install: true },
    })),
  ])

  assert.deepEqual(partitioned.available.map((x) => x.id), ["alpha", "zebra"])
  // inUse sorts by actionable severity: auth -> adapter_package_missing -> service PATH mismatch -> outdated -> adapter_missing
  assert.deepEqual(partitioned.inUse.map((x) => x.id), ["need-auth", "missing-acp", "path-mismatch", "outdated", "missing-cmd"])
  // collapsed groups user-stopped, broken unmanaged, and uninstalled (installable first)
  assert.deepEqual(partitioned.collapsed.map((x) => x.id), ["stopped-by-user", "broken-unused", "absent-a", "absent-b"])

  assert.equal(harnessSection(partitioned.available[0]), "available")
  assert.equal(harnessSection(partitioned.inUse[0]), "in_use")
  assert.equal(harnessSection(partitioned.collapsed[0]), "collapsed")
  assert.equal(effectiveDegradedReason(partitioned.inUse[0]), "authentication_required")
  assert.equal(effectiveDegradedReason(partitioned.inUse[1]), "adapter_package_missing")
  assert.equal(effectiveDegradedReason(partitioned.inUse[2]), "command_not_in_service_path")
  assert.equal(effectiveDegradedReason(partitioned.inUse[3]), "version_outdated")
  assert.equal(effectiveDegradedReason(partitioned.collapsed[0]), null)
  assert.equal(effectiveDegradedReason(partitioned.collapsed[1]), "initialize_failed")
  assert.equal(effectiveDegradedReason(partitioned.collapsed[2]), null)

  assert.equal(
    attentionActionFor(partitioned.inUse[1], "adapter_package_missing", { canInstall: true, canUpgrade: false, hasAdapterInstallCommand: true }),
    "install",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[1], "adapter_package_missing", { canInstall: false, canUpgrade: false, hasAdapterInstallCommand: true }),
    "copy_adapter_install",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[2], "command_not_in_service_path", { canInstallLocal: false, canUpgrade: false }),
    "copy_refresh_env",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[3], "version_outdated", { canInstallLocal: true, canUpgrade: false }),
    "install",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[0], "authentication_required", { canUpgrade: false, canExec: true }),
    "copy_login_command",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[0], "authentication_required", { canUpgrade: false, canExec: false }),
    "copy_login_command",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[0], "installing", { canInstall: false, canUpgrade: false }),
    "install",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[0], "probe_unknown", { canInstall: true, canUpgrade: false }),
    "install",
  )
  assert.equal(
    attentionActionFor(partitioned.inUse[0], "probe_unknown", { canInstall: false, canUpgrade: false }),
    "refresh",
  )
  assert.equal(authRecoveryMeta(partitioned.inUse[0], "linux", true).keychainApplies, false)
  assert.equal(authRecoveryMeta(partitioned.inUse[0], "linux", true).osKind, "linux")
  assert.equal(authRecoveryMeta(partitioned.inUse[0], "macos", true).keychainApplies, true)

  assert.equal(adapterInstallCliCommand(partitioned.inUse[1], false), "steve adapters install missing-acp node")
  assert.equal(adapterInstallCliCommand(partitioned.inUse[1], true), "steve adapters install missing-acp hub")
  assert.equal(formatInstallCommand("@google/gemini-cli"), "npm install -g @google/gemini-cli")
  assert.equal(
    formatInstallCommand("curl -fsSL https://antigravity.google/cli/install.sh | bash"),
    "curl -fsSL https://antigravity.google/cli/install.sh | bash",
  )

  const fleet = aggregateToolsAcrossNodes(
    [
      { id: "n1", name: "Mac Mini", local: false, state: "active", linked: true },
      { id: "n2", name: "Linux Box", local: false, state: "active", linked: true },
    ],
    {
      n1: report([harness("codex", true, { takeover: "managed", default_model: "gpt-5.3-codex", sessions_30d: 4, serving_bots: [{ bot_id: "b1", name: "Review", follows_default: true }] })]),
      n2: report([harness("codex", true, { takeover: "managed", default_model: "gpt-5.4", sessions_30d: 3, serving_bots: [{ bot_id: "b1", name: "Review", follows_default: true }] })]),
    },
  )
  assert.equal(fleet.length, 1)
  assert.equal(fleet[0].hasDefaultDrift, true)
  assert.equal(fleet[0].sessions30d, 7)

  const localPolicyDenied = aggregateToolsAcrossNodes(
    [{ id: "local", name: "Hub", local: true, state: "active", linked: true }],
    {
      local: {
        ...report([harness("claude-code", true, { takeover: "managed" })]),
        exec_allowed: false,
      },
    },
  )
  assert.equal(localPolicyDenied.length, 1)
  assert.equal(localPolicyDenied[0].perNode[0].execAllowed, false)
})
