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
    ["plugin.install", "official/openlark", { store: "official", plugin: "openlark", version: "0.1.0", sha256: "abc", kind: "channel" }, "安装插件「openlark」", "0.1.0", "Plugin installed: openlark", "0.1.0"],
    ["plugin.upgrade", "official/openlark", { store: "official", plugin: "openlark", from: "0.1.0", to: "0.2.0", sha256: "def", auto_rollback: false }, "升级插件「openlark」", "0.1.0 → 0.2.0", "Plugin upgraded: openlark", "0.1.0 → 0.2.0"],
    ["plugin.upgrade", "official/openlark", { store: "official", plugin: "openlark", from: "0.1.0", to: "0.2.0", sha256: "def", auto_rollback: true }, "升级插件「openlark」", "0.1.0 → 0.2.0、已自动回滚", "Plugin upgraded: openlark", "0.1.0 → 0.2.0, Auto-rolled back"],
    ["plugin.rollback", "official/openlark", { store: "official", plugin: "openlark", from: "0.2.0", to: "0.1.0", sha256: "abc" }, "回滚插件「openlark」", "0.2.0 → 0.1.0", "Plugin rolled back: openlark", "0.2.0 → 0.1.0"],
    ["plugin.uninstall", "official/openlark", { store: "official", plugin: "openlark", version: "0.1.0", disconnected_connections: 0, purged_data: false }, "卸载插件「openlark」", "0.1.0", "Plugin uninstalled: openlark", "0.1.0"],
    ["plugin.instance.start", "inst_1", { store: "official", plugin: "openlark", version: "0.2.0", instance: "inst_1", connection: "conn_1" }, "接入插件「openlark」", "0.2.0", "Plugin connected: openlark", "0.2.0"],
    ["plugin.instance.stop", "inst_1", { store: "official", plugin: "openlark", instance: "inst_1", connection: "conn_1", reason: "disconnected" }, "停止插件实例「openlark」", "已断开连接", "Plugin instance stopped: openlark", "Disconnected"],
    ["plugin.instance.crash", "inst_1", { store: "official", plugin: "openlark", instance: "inst_1", connection: "conn_1", consecutive_failures: 3, error: "exited (1)" }, "插件实例异常退出「openlark」", "连续失败 3 次", "Plugin instance crashed: openlark", "3 consecutive failures"],
  ]
  for (const [action, target, detail, zhTitle, zhSum, enTitle, enSum] of cases) {
    const e = { id: 1, ts: 0, actor: "usr_1", action, target, detail }
    assert.equal(m.auditTitle(e, w), zhTitle)
    assert.ok(!m.auditTitle(e, w).includes("plugin."), `bare action code leaked for ${action}`)
    assert.equal(m.auditSummary(e, w), zhSum)
    const rows = m.auditDetailRows(e, w)
    assert.ok(rows.length > 0)
    if (action === "plugin.instance.stop") {
      assert.deepEqual(rows.find((r) => r.label === "原因"), { label: "原因", value: "已断开连接" })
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
