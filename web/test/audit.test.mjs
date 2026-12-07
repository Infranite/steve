import assert from "node:assert/strict"
import { test } from "node:test"

const m = await import("../src/audit.ts")
const entry = (action, detail) => ({ id: 1, ts: 0, actor: "usr_1", action, target: "default", detail })

test("an action's label key has no dots, so one action can be the start of another", () => {
  assert.equal(m.actionKey("settings.models"), "settings_models")
  assert.equal(m.actionKey("settings.models.migrate"), "settings_models_migrate")
  assert.equal(m.actionKey("plugin.store.add"), "plugin_store_add")
  assert.equal(m.actionKey("plugin.instance.start"), "plugin_instance_start")
})

test("every plugin lifecycle audit action renders localized title, summary and detail labels in zh-CN and en", async () => {
  const i18n = await import("../src/i18n/index.ts")
  const w = { names: {}, purposes: {}, workspaceId: "default" }
  const cases = [
    ["plugin.store.add", "official", { store: "official", address: "https://example.org/steve-store.json", plugins: 2 }, "添加插件库「official」", "2 个插件", "Plugin library added: official", "2 plugins"],
    ["plugin.store.remove", "official", { store: "official", address: "https://example.org/steve-store.json" }, "移除插件库「official」", "", "Plugin library removed: official", ""],
    ["plugin.store.refresh", "official", { store: "official", ok: true, plugins: 3 }, "刷新插件库「official」", "3 个插件", "Plugin library refreshed: official", "3 plugins"],
    ["plugin.store.refresh", "official", { store: "official", ok: false, plugins: 3, error: "timeout" }, "刷新插件库「official」", "刷新失败", "Plugin library refreshed: official", "Refresh failed"],
    ["plugin.install", "official/example-im", { store: "official", plugin: "example-im", version: "0.1.0", sha256: "abc", kind: "provider" }, "安装插件「example-im」", "0.1.0", "Plugin installed: example-im", "0.1.0"],
    ["plugin.upgrade", "official/example-im", { store: "official", plugin: "example-im", from: "0.1.0", to: "0.2.0", sha256: "def", auto_rollback: false }, "升级插件「example-im」", "0.1.0 → 0.2.0", "Plugin upgraded: example-im", "0.1.0 → 0.2.0"],
    ["plugin.upgrade", "official/example-im", { store: "official", plugin: "example-im", from: "0.1.0", to: "0.2.0", sha256: "def", auto_rollback: true }, "升级插件「example-im」", "0.1.0 → 0.2.0、已自动回滚", "Plugin upgraded: example-im", "0.1.0 → 0.2.0, Auto-rolled back"],
    ["plugin.rollback", "official/example-im", { store: "official", plugin: "example-im", from: "0.2.0", to: "0.1.0", sha256: "abc" }, "回滚插件「example-im」", "0.2.0 → 0.1.0", "Plugin rolled back: example-im", "0.2.0 → 0.1.0"],
    ["plugin.uninstall", "official/example-im", { store: "official", plugin: "example-im", version: "0.1.0", disconnected_connections: 0, purged_data: false }, "卸载插件「example-im」", "0.1.0", "Plugin uninstalled: example-im", "0.1.0"],
    ["plugin.instance.start", "inst_1", { store: "official", plugin: "example-im", version: "0.2.0", instance: "inst_1", connection: "conn_1" }, "接入插件「example-im」", "0.2.0", "Plugin connected: example-im", "0.2.0"],
    ["plugin.instance.stop", "inst_1", { store: "official", plugin: "example-im", instance: "inst_1", connection: "conn_1", reason: "disconnected" }, "停止插件实例「example-im」", "已断开连接", "Plugin instance stopped: example-im", "Disconnected"],
    ["plugin.instance.stop", "inst_2", { store: "official", plugin: "example-im", instance: "inst_2", connection: "conn_1", reason: "replaced" }, "停止插件实例「example-im」", "已被新连接替换", "Plugin instance stopped: example-im", "Replaced by a new connection"],
    ["plugin.instance.crash", "inst_1", { store: "official", plugin: "example-im", instance: "inst_1", connection: "conn_1", consecutive_failures: 3, error: "exited (1)" }, "插件实例异常退出「example-im」", "连续失败 3 次", "Plugin instance crashed: example-im", "3 consecutive failures"],
    ["plugin.companion.start", "official/example-im/gateway", { store: "official", plugin: "example-im", companion: "gateway", scope: "shared", version: "0.2.0" }, "启动插件伴生守护进程「example-im」", "0.2.0", "Plugin companion started: example-im", "0.2.0"],
    ["plugin.companion.stop", "official/example-im/gateway", { store: "official", plugin: "example-im", companion: "gateway", scope: "shared", reason: "uninstalled" }, "停止插件伴生守护进程「example-im」", "插件已卸载", "Plugin companion stopped: example-im", "Plugin uninstalled"],
    ["plugin.companion.crash", "official/example-im/gateway", { store: "official", plugin: "example-im", companion: "gateway", scope: "shared", consecutive_failures: 3, error: "exited (1)" }, "插件伴生守护进程异常退出「example-im」", "连续失败 3 次", "Plugin companion crashed: example-im", "3 consecutive failures"],
  ]
  for (const [action, target, detail, zhTitle, zhSum, enTitle, enSum] of cases) {
    const e = { id: 1, ts: 0, actor: "usr_1", action, target, detail }
    assert.equal(m.auditTitle(e, w), zhTitle)
    assert.ok(!m.auditTitle(e, w).includes("plugin."), `bare action code leaked for ${action}`)
    assert.equal(m.auditSummary(e, w), zhSum)
    const rows = m.auditDetailRows(e, w)
    assert.ok(rows.length > 0)
    if (action === "plugin.instance.stop" && detail.reason === "disconnected") {
      assert.deepEqual(rows.find((r) => r.label === "原因"), { label: "原因", value: "已断开连接" })
    }
    if (action === "plugin.instance.stop" && detail.reason === "replaced") {
      assert.deepEqual(rows.find((r) => r.label === "原因"), { label: "原因", value: "已被新连接替换" })
    }
    if (action === "plugin.companion.stop") {
      assert.deepEqual(rows.find((r) => r.label === "原因"), { label: "原因", value: "插件已卸载" })
      assert.deepEqual(rows.find((r) => r.label === "伴生守护进程"), { label: "伴生守护进程", value: "gateway" })
    }
    await i18n.default.changeLanguage("en")
    try {
      assert.equal(m.auditTitle(e, w), enTitle)
      assert.equal(m.auditSummary(e, w), enSum)
    } finally {
      await i18n.default.changeLanguage("zh-CN")
    }
  }
})

test("plugin audit targets, detail rows and collapsed steps ignore colliding workspace or bot names", () => {
  const w = {
    names: { default: "默认工作空间", echo: "Echo Bot", conn_1: "示例账号" },
    purposes: {},
    workspaceId: "default",
  }
  const storeEntry = {
    id: 10,
    ts: 0,
    actor: "usr_1",
    action: "plugin.store.remove",
    target: "default",
    detail: { store: "default", address: "/opt/default" },
  }
  assert.equal(m.auditTarget(storeEntry, w), "default")
  assert.equal(m.auditTitle(storeEntry, w), "移除插件库「default」")
  assert.equal(m.auditStepTask(storeEntry, w), "default")
  const storeRows = m.auditDetailRows(storeEntry, w)
  assert.deepEqual(storeRows.find((r) => r.label === "插件库"), { label: "插件库", value: "default" })

  const instEntry = {
    id: 11,
    ts: 0,
    actor: "usr_1",
    action: "plugin.instance.start",
    target: "echo",
    detail: { store: "default", plugin: "echo", version: "0.1.0", instance: "echo", connection: "conn_1" },
  }
  assert.equal(m.auditTarget(instEntry, w), "echo")
  assert.equal(m.auditStepTask(instEntry, w), "echo")
  const instRows = m.auditDetailRows(instEntry, w)
  assert.deepEqual(instRows.find((r) => r.label === "插件库"), { label: "插件库", value: "default" })
  assert.deepEqual(instRows.find((r) => r.label === "插件"), { label: "插件", value: "echo" })
  assert.deepEqual(instRows.find((r) => r.label === "实例"), { label: "实例", value: "echo" })
  assert.deepEqual(instRows.find((r) => r.label === "连接"), { label: "连接", value: "示例账号" })
})

test("an action on something of a type may be worded for that type, and goes by its own words otherwise", () => {
  assert.deepEqual(m.actionKeys(entry("party.create", { type: "org", self: true })), ["party_create_org", "party_create"])
  assert.deepEqual(m.actionKeys(entry("party.create", { type: 3 })), ["party_create"])
  assert.deepEqual(m.actionKeys(entry("party.create", { type: "a.b" })), ["party_create"])
  assert.deepEqual(m.actionKeys(entry("bot.create", null)), ["bot_create"])
})

test("a detail's ids go by their names, a model choice by its harness and models, a missing value by a dash", () => {
  const names = { ct_0123456789abcdef: "小李" }
  assert.equal(m.shown("ct_0123456789abcdef", names), "小李")
  assert.equal(m.shown("ct_unknown", names), "ct_unknown")
  assert.equal(m.shown(null), "—")
  assert.equal(m.shown(["name", "note"]), "name, note")
  assert.equal(m.shown({ harness: "h1", models: ["big", "small"], effort: "high" }), "h1 · big, small · high")
  assert.equal(m.shown({ harness: "h1", models: ["big"] }), "h1 · big")
  assert.equal(m.shown({ type: "contact", me: true }), '{"type":"contact","me":true}')
})

test("a before/after pair reads as what changed, one line a key, and names the purposes it touched", () => {
  const e = entry("settings.models", {
    before: { "models.route": null, "models.title": { harness: "h1", models: ["a"] }, "models.seeded": null },
    after: { "models.route": { harness: "h1", models: ["quick"] }, "models.title": { harness: "h1", models: ["a"] }, "models.seeded": true },
  })
  assert.deepEqual(m.changed(e), ["models.route", "models.seeded"])
  assert.deepEqual(m.detailLines(e), [["models.route", "— → h1 · quick"], ["models.seeded", "— → true"]])
  assert.deepEqual(m.changed(e).map(m.purposeOf).filter(Boolean), ["route"])
})

test("every other key of a detail is a line; an empty list says nothing; an entry without detail has no lines", () => {
  const names = { ct_0123456789abcdef: "小李" }
  assert.deepEqual(m.detailLines(entry("steward.link", { object_type: "bot", person: "ct_0123456789abcdef" }), names), [["object_type", "bot"], ["person", "小李"]])
  assert.deepEqual(m.detailLines(entry("onboard.bots", { created: ["写文档"], skipped: [] })), [["created", "写文档"]])
  assert.deepEqual(m.detailLines(entry("onboard.start", null)), [])
  assert.deepEqual(m.changed(entry("bot.create", { name: "写文档" })), [])
})

test("project node binding audit actions render localized titles in zh-CN and en", async () => {
  const i18n = await import("../src/i18n/index.ts")
  const w = { names: { prj_1: "Core" }, purposes: {}, workspaceId: "default" }
  const cases = [
    ["project.node.bind", "绑定项目节点「Core」", "Project Node bound: Core"],
    ["project.node.unbind", "解绑项目节点「Core」", "Project Node unbound: Core"],
    ["project.node.prune", "清理不可用项目节点「Core」", "Unavailable project Nodes pruned: Core"],
  ]
  for (const [action, zhTitle, enTitle] of cases) {
    const e = { id: 2, ts: 0, actor: "usr_1", action, target: "prj_1", detail: { node_id: "local" } }
    assert.equal(m.auditTitle(e, w), zhTitle)
    await i18n.default.changeLanguage("en")
    try {
      assert.equal(m.auditTitle(e, w), enTitle)
    } finally {
      await i18n.default.changeLanguage("zh-CN")
    }
  }
})

test("handoff default audit actions render localized titles in zh-CN and en", async () => {
  const i18n = await import("../src/i18n/index.ts")
  const w = { names: { steve: "Steve" }, purposes: {}, workspaceId: "default" }
  const cases = [
    ["bot.handoff_default", "交接并更新 Bot 默认执行面「Steve」", "Bot default surface updated on handoff: Steve"],
    ["bot.handoff_default_skipped", "交接时跳过更新 Bot 默认执行面「Steve」", "Bot default surface update skipped on handoff: Steve"],
  ]
  for (const [action, zhTitle, enTitle] of cases) {
    const e = { id: 3, ts: 0, actor: "usr_1", action, target: "steve", detail: { item: "ST-1", session: "ses_1" } }
    assert.equal(m.auditTitle(e, w), zhTitle)
    assert.ok(!m.auditTitle(e, w).includes("bot."), `bare action code leaked for ${action}`)
    await i18n.default.changeLanguage("en")
    try {
      assert.equal(m.auditTitle(e, w), enTitle)
    } finally {
      await i18n.default.changeLanguage("zh-CN")
    }
  }
})

test("permission policy and pre-authorized audit actions render localized titles in zh-CN and en", async () => {
  const i18n = await import("../src/i18n/index.ts")
  const w = { names: {}, purposes: {}, workspaceId: "default" }
  const cases = [
    ["permission_policy.set", null, "修改工作空间审批策略", "Workspace approval policy changed"],
    ["preauthorized.public_repo_push", null, "预授权：推公开仓分支并开 PR", "Pre-authorized: pushed branch to public repo and opened PR"],
    [
      "preauthorized.public_repo_push",
      { action: "push_branch_pr_open_failed" },
      "预授权：推公开仓分支（开 PR 失败）",
      "Pre-authorized: pushed branch to public repo (opening PR failed)",
    ],
    ["preauthorized.plugin_repo_merge", null, "预授权：合并插件仓 PR", "Pre-authorized: merged plugin repo PR"],
    ["preauthorized.plugin_install", null, "预授权：从已配置商店装插件", "Pre-authorized: installed plugin from configured store"],
  ]
  for (const [action, detail, zhTitle, enTitle] of cases) {
    const e = { id: 3, ts: 0, actor: "steve:preauthorized", action, target: "default", detail }
    assert.equal(m.auditTitle(e, w), zhTitle)
    await i18n.default.changeLanguage("en")
    try {
      assert.equal(m.auditTitle(e, w), enTitle)
    } finally {
      await i18n.default.changeLanguage("zh-CN")
    }
  }
})
