import assert from "node:assert/strict"
import { test } from "node:test"

import { resolveLegacyHash } from "../src/nav-redirects.ts"

test("resolveLegacyHash covers every Appendix F legacy route for Hub admins", () => {
  const cases = [
    // Signals -> Automation 4th tab (preserving ?e= and ?g= query params)
    ["#/signals", "#/auto/signals"],
    ["#/signals/", "#/auto/signals"],
    ["/signals", "#/auto/signals"],
    ["#/signals?e=sig_42", "#/auto/signals?e=sig_42"],
    ["#/signals?g=blocked", "#/auto/signals?g=blocked"],
    ["#/signals?g=failed&from=auto", "#/auto/signals?g=failed&from=auto"],
    ["#/signals/detail/1", "#/auto/signals/detail/1"],

    // Integrations (connections)
    ["#/integrations", "#/settings/connections"],
    ["#/integrations/", "#/settings/connections"],
    ["#/integrations/feishu", "#/settings/connections/feishu"],
    ["#/integrations/calendar", "#/settings/connections/calendar"],
    ["#/integrations/connections/con_gh?focus=repo", "#/settings/connections/connections/con_gh?focus=repo"],
    ["#/integrations/connections/con_29eaf?focus=im", "#/settings/connections/connections/con_29eaf?focus=im"],

    // Accounts (incl. backend OAuth callbacks in connections/service.rs:648-651, 1606-1617 & mail target.rs:141)
    ["#/accounts", "#/settings/connections/accounts"],
    ["#/accounts?error=a+b%26c", "#/settings/connections/accounts?error=a+b%26c"],
    ["#/accounts?error=%E6%8E%88%E6%9D%83%E5%A4%B1%E8%B4%A5", "#/settings/connections/accounts?error=%E6%8E%88%E6%9D%83%E5%A4%B1%E8%B4%A5"],
    ["#/accounts/acc_123", "#/settings/connections/accounts/acc_123"],
    ["#/accounts/acc_123/reauth", "#/settings/connections/accounts/acc_123/reauth"],
    ["/accounts/acc_oauth_1", "#/settings/connections/accounts/acc_oauth_1"],

    // GitHub (incl. backend manifest callbacks in steve-github/src/manifest.rs:58-61, 267, 411 & repo links)
    ["#/github", "#/settings/connections/github"],
    ["#/github?app=created", "#/settings/connections/github?app=created"],
    ["#/github?error=vault+required&error_code=vault_needed", "#/settings/connections/github?error=vault+required&error_code=vault_needed"],
    ["#/github?link=proj_1", "#/settings/connections/github?link=proj_1"],
    ["#/github/ghr_7001", "#/settings/connections/github/ghr_7001"],
    ["#/github/ghr_7001?tab=prs", "#/settings/connections/github/ghr_7001?tab=prs"],

    // Capabilities (MCP / skills / A2A)
    ["#/capabilities", "#/settings/caps"],
    ["#/capabilities/mcp", "#/settings/caps/mcp"],
    ["#/capabilities/skills", "#/settings/caps/skills"],
    ["#/capabilities/a2a", "#/settings/caps/a2a"],
    ["#/capabilities/skills?q=review", "#/settings/caps/skills?q=review"],

    // Vault
    ["#/vault", "#/settings/vault"],
    ["#/vault/v_item_1", "#/settings/vault/v_item_1"],
    ["#/vault/v_item_1?reveal=0", "#/settings/vault/v_item_1?reveal=0"],

    // Devices (incl. Mac app menu links MacShellViews.swift:56, 322 & MacMenuBarPopoverView.swift:41)
    ["#/devices", "#/settings/mydevices"],
    ["#/devices/", "#/settings/mydevices"],
    ["#/devices/overview", "#/settings/mydevices"],
    ["#/devices/overview?ref=menu", "#/settings/mydevices?ref=menu"],
    ["#/devices/nodes", "#/settings/mydevices/nodes"],
    ["#/devices/nodes/local", "#/settings/mydevices/nodes/local"],
    ["#/devices/nodes/local/harness", "#/settings/mydevices/nodes/local/harness"],
    ["#/devices/nodes/n-auth/diagnostics", "#/settings/mydevices/nodes/n-auth/diagnostics"],
    ["#/devices/nodes/node%201/access?from=bot", "#/settings/mydevices/nodes/node%201/access?from=bot"],
    ["#/devices/clients", "#/settings/mydevices/clients"],
    ["#/devices/clients/c2", "#/settings/mydevices/clients/c2"],
    ["#/devices/hub", "#/settings/devices"],
    ["#/devices/hub?focus=name", "#/settings/devices?focus=name"],
    ["#/devices/hub/access", "#/settings/devices/access"],
    ["#/devices/monitor", "#/settings/health"],
    ["#/devices/monitor?range=24h", "#/settings/health?range=24h"],
    ["#/devices/unknown-tab", "#/settings/mydevices"],

    // Renamed & legacy settings categories (incl. steve-core/src/changes.rs:1383 & former manage.tsx:525 shims)
    ["#/settings/data", "#/settings/retention"],
    ["#/settings/data?section=backup", "#/settings/retention?section=backup"],
    ["#/settings/stats", "#/settings/models"],
    ["#/settings/stats?sync=1", "#/settings/models?sync=1"],
    ["#/settings/runtime", "#/settings/mydevices"],
    ["#/settings/accounts", "#/settings/connections/accounts"],
    ["#/settings/accounts/acc_9", "#/settings/connections/accounts/acc_9"],
  ]

  for (const [input, expected] of cases) {
    assert.equal(resolveLegacyHash(input, { hubAdmin: true }), expected, `admin: ${input}`)
    // Idempotence: redirecting the destination again must return null (no redirect loops).
    assert.equal(resolveLegacyHash(expected, { hubAdmin: true }), null, `no loop for ${expected}`)
  }
})

test("resolveLegacyHash sends non-admin Hub/monitor device routes to Settings · About", () => {
  assert.equal(resolveLegacyHash("#/devices/hub", { hubAdmin: false }), "#/settings/about")
  assert.equal(resolveLegacyHash("#/devices/hub?from=mac", { hubAdmin: false }), "#/settings/about?from=mac")
  assert.equal(resolveLegacyHash("#/devices/hub/extra", { hubAdmin: false }), "#/settings/about")
  assert.equal(resolveLegacyHash("#/devices/monitor", { hubAdmin: false }), "#/settings/about")
  assert.equal(resolveLegacyHash("#/devices/monitor?tab=reclaim", { hubAdmin: false }), "#/settings/about?tab=reclaim")

  // Personal device routes still land on My devices for non-admins.
  assert.equal(resolveLegacyHash("#/devices", { hubAdmin: false }), "#/settings/mydevices")
  assert.equal(resolveLegacyHash("#/devices/nodes/n1", { hubAdmin: false }), "#/settings/mydevices/nodes/n1")
  assert.equal(resolveLegacyHash("#/devices/clients", { hubAdmin: false }), "#/settings/mydevices/clients")
  assert.equal(resolveLegacyHash("#/settings/about", { hubAdmin: false }), null)
})

test("resolveLegacyHash leaves canonical, Mac modal, and notification routes untouched", () => {
  const untouched = [
    "",
    "#",
    "#/",
    "#/inbox",
    "#/items",
    "#/items/ST-42",
    "#/calendar",
    "#/todos?view=goals",
    "#/projects",
    "#/knowledge?mem=1",
    "#/feed?entry=ent_1",
    "#/channels",
    "#/channels/acc/con_1",
    "#/mail/t/thr_1",
    "#/contacts/me",
    "#/orgs/o1",
    "#/teams/t1",
    "#/bots/steve",
    "#/sessions/s1",
    "#/auto",
    "#/auto/rules",
    "#/auto/schedules",
    "#/auto/sources",
    "#/auto/signals",
    "#/auto/signals?g=blocked",
    "#/stats",
    "#/publications",
    "#/more",
    "#/c/chan%3A123",
    "#/im/con_1",
    "#/hub/add",
    "#/hub/pair",
    "#/settings",
    "#/settings/general",
    "#/settings/workspace",
    "#/settings/items",
    "#/settings/tags",
    "#/settings/notify",
    "#/settings/look",
    "#/settings/models",
    "#/settings/connections",
    "#/settings/connections/accounts",
    "#/settings/connections/github",
    "#/settings/caps",
    "#/settings/vault",
    "#/settings/vault/items",
    "#/settings/mydevices",
    "#/settings/devices",
    "#/settings/health",
    "#/settings/audit",
    "#/settings/plugins",
    "#/settings/retention",
    "#/settings/about",
    "relative-no-slash",
  ]

  for (const hash of untouched) {
    assert.equal(resolveLegacyHash(hash, { hubAdmin: true }), null, `admin untouched: ${hash}`)
    assert.equal(resolveLegacyHash(hash, { hubAdmin: false }), null, `member untouched: ${hash}`)
  }
})
