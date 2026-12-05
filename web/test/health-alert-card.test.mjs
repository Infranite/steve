import assert from "node:assert/strict"
import test from "node:test"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import ts from "typescript"
import React from "react"
import * as jsxRuntime from "react/jsx-runtime"
import { renderToStaticMarkup } from "react-dom/server"
import i18n, { t } from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"

function loadTsx(relPath, mocks) {
  const source = readFileSync(new URL(relPath, import.meta.url), "utf8")
  const code = ts.transpileModule(source, {
    fileName: relPath,
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2023,
      jsx: ts.JsxEmit.ReactJSX,
    },
  }).outputText
  const mod = { exports: {} }
  const req = (spec) => {
    if (spec === "react") return React
    if (spec === "react/jsx-runtime") return jsxRuntime
    if (spec in mocks) return mocks[spec]
    throw new Error(`Unexpected import in test harness: ${spec}`)
  }
  runInNewContext(code, { exports: mod.exports, module: mod, require: req })
  return mod.exports
}

const { HealthAlertDecisionBody, healthAlertHref } = loadTsx("../src/health/alert-card.tsx", {
  "@/i18n": { useT: () => t },
  "@/data/sync": { decisionView: () => undefined },
  "@/store": {},
  "@/components/ui/badge": {
    Badge: ({ children, variant, ...rest }) => React.createElement("span", { "data-badge": variant, ...rest }, children),
  },
  "@/components/ui/button": {
    Button: ({ children, render, nativeButton: _nb, variant, size: _sz, ...rest }) =>
      render
        ? React.cloneElement(render, { ...rest, "data-btn": variant }, children)
        : React.createElement("button", { type: "button", "data-btn": variant, ...rest }, children),
  },
})

const CASES = [
  {
    name: "channel_inbound_silent",
    prompt: {
      fault_key: "channel_inbound:con_fs",
      class: "channel_inbound",
      severity: "warning",
      detail: {
        kind: "channel_inbound_silent",
        connection_id: "con_fs",
        name: "飞书机器人",
        adapter: "feishu_app",
        silent_hours: 26,
        threshold_hours: 24,
        last_inbound_at: 1_700_000_000_000,
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/connections",
    expectZh: ["26 小时没收到新消息", "发生了什么", "影响", "点哪处理", "状态显示正常"],
    expectEn: ["26 h", "What happened", "Impact", "How to fix"],
  },
  {
    name: "channel_disconnected",
    prompt: {
      fault_key: "channel_inbound:con_fs",
      class: "channel_inbound",
      severity: "critical",
      detail: {
        kind: "channel_disconnected",
        connection_id: "con_fs",
        name: "飞书机器人",
        adapter: "feishu_app",
        status: "error",
        last_error: "websocket closed",
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/connections",
    expectZh: ["连接已断开", "websocket closed"],
    expectEn: ["disconnected", "websocket closed"],
  },
  {
    name: "channel_outbound_failures",
    prompt: {
      fault_key: "channel_outbound:con_fs",
      class: "channel_outbound",
      severity: "critical",
      detail: {
        kind: "channel_outbound_failures",
        connection_id: "con_fs",
        name: "飞书机器人",
        adapter: "feishu_app",
        consecutive_failures: 4,
        threshold: 3,
        last_failed_at: 1_700_000_000_000,
        last_error: "card rejected",
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/connections",
    expectZh: ["连续 4 条消息发不出去", "card rejected"],
    expectEn: ["4 consecutive messages", "card rejected"],
  },
  {
    name: "disk_low_local",
    prompt: {
      fault_key: "disk_low:local:dev:1",
      class: "disk_low",
      severity: "critical",
      detail: {
        kind: "disk_low",
        node_id: "local",
        node_name: "local",
        local: true,
        volume_id: "dev:1",
        mount_display: "/srv/steve",
        free_bytes: 6 * 1024 ** 3,
        total_bytes: 500 * 1024 ** 3,
        low_bytes: 40 * 1024 ** 3,
        floor_bytes: 10 * 1024 ** 3,
        below_floor: true,
      },
    },
    options: ["reclaim_disk", "recheck", "dismiss"],
    expectHref: "#/settings/storage",
    expectZh: ["已低于开工下限", "回收构建缓存", "6.0 GB"],
    expectEn: ["below floor", "Reclaim build caches", "6.0 GB"],
  },
  {
    name: "node_outdated",
    prompt: {
      fault_key: "node_outdated:node_mac",
      class: "node_health",
      severity: "warning",
      detail: {
        kind: "node_outdated",
        node_id: "node_mac",
        node_name: "Build-Box",
        local: false,
        node_version: "0.21.0",
        hub_version: "0.23.0",
        upgrade_only: false,
        behind_mins: 45,
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/mydevices/nodes/node_mac",
    expectZh: ["0.21.0", "0.23.0", "去设备页升级"],
    expectEn: ["0.21.0", "0.23.0", "Upgrade Device"],
  },
  {
    name: "node_offline",
    prompt: {
      fault_key: "node_offline:node_linux",
      class: "node_health",
      severity: "critical",
      detail: {
        kind: "node_offline",
        node_id: "node_linux",
        node_name: "Linux-01",
        local: false,
        offline_mins: 35,
        threshold_mins: 15,
        last_seen: 1_700_000_000_000,
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/mydevices/nodes/node_linux",
    expectZh: ["已离线 35 分钟"],
    expectEn: ["offline for 35 min"],
  },
  {
    name: "orphan_resources_non_steve",
    prompt: {
      fault_key: "orphan_resources:local",
      class: "orphan_resources",
      severity: "warning",
      detail: {
        kind: "orphan_resources",
        process_count: 1,
        launch_agent_count: 0,
        items: [
          {
            kind: "process",
            disposition: "non_steve_untouched",
            reason: "foreign_process",
            label: "pid:52104",
            detail: "python3 -m http.server 8099",
            pid: 52104,
            pgid: 52001,
            item_id: "ST-108",
            age_secs: 600,
          },
        ],
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/health",
    expectZh: ["非 Steve · 未触碰", "pid:52104", "PGID 52001", "ST-108"],
    expectEn: ["Non-Steve · Untouched", "pid:52104", "PGID 52001", "ST-108"],
  },
  {
    name: "plugin_credential_empty",
    prompt: {
      fault_key: "plugin_credential:plugin:inst_1",
      class: "plugin_credential",
      severity: "critical",
      detail: {
        kind: "plugin_credential",
        scope: "plugin_instance",
        target_id: "inst_1",
        name: "feishu-channel",
        adapter: "official/feishu",
        problem: "empty_secret_field",
        field_labels: ["app_secret"],
      },
    },
    options: ["recheck", "dismiss"],
    expectHref: "#/settings/plugins",
    expectZh: ["密钥字段为空", "app_secret", "去插件页修复"],
    expectEn: ["secret field is empty", "app_secret", "Open Plugins"],
  },
]

test("HealthAlertDecisionBody renders plain-language what/impact/fix and links in zh-CN and en", async () => {
  for (const tc of CASES) {
    assert.equal(healthAlertHref(tc.prompt).href, tc.expectHref)
    const renderIn = async (lng) => {
      await i18n.changeLanguage(lng)
      try {
        const title = decisionText({ kind: "key", template: { code: "health_alert", ...tc.prompt } })
        const wait = {
          decision: "dec_test",
          type: "fail",
          subject: "health_alert",
          q: title,
          options: tc.options,
        }
        return renderToStaticMarkup(
          React.createElement(HealthAlertDecisionBody, {
            w: wait,
            act: async () => {},
            busy: false,
            head: (x) => React.createElement("h3", null, x),
            foot: (c) => React.createElement("footer", null, c),
            promptOverride: tc.prompt,
          }),
        )
      } finally {
        await i18n.changeLanguage("zh-CN")
      }
    }

    const zhHtml = await renderIn("zh-CN")
    for (const needle of tc.expectZh) {
      assert.ok(zhHtml.includes(needle), `${tc.name} zh-CN missing "${needle}" in ${zhHtml}`)
    }
    if (tc.name === "orphan_resources_non_steve") {
      assert.ok(!zhHtml.includes("0 个"), `should omit zero failed-reclaim count in zh-CN: ${zhHtml}`)
    }
    assert.ok(zhHtml.includes(`href="${tc.expectHref}"`), `${tc.name} missing href ${tc.expectHref}`)

    const enHtml = await renderIn("en")
    for (const needle of tc.expectEn) {
      assert.ok(enHtml.includes(needle), `${tc.name} en missing "${needle}" in ${enHtml}`)
    }
    if (tc.name === "orphan_resources_non_steve") {
      assert.ok(!enHtml.includes("0 failed"), `should omit zero failed-reclaim count in en: ${enHtml}`)
    }
  }
})
