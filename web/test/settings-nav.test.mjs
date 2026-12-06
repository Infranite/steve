/* Unit tests for Phase 1 A2 Settings IA catalog, route resolution, legacy redirect
 * alignment, and personal vs shared connection partitioning.
 * Executed directly under `node --test` (zero DOM, zero bundler). */
import test from "node:test"
import assert from "node:assert/strict"

import {
  SETTINGS_BODY_GROUPS,
  SETTINGS_CATEGORIES,
  SETTINGS_DEFAULT_CAT,
  SETTINGS_DEFAULT_WIDTH_PX,
  SETTINGS_GROUPS,
  SETTINGS_WIDE_WIDTH_PX,
  findSettingsCategory,
  resolveSettingsCategory,
  settingsHref,
  settingsWidthPx,
  visibleSettingsCategories,
  visibleSettingsGroups,
} from "../src/settings-nav.ts"
import { resolveLegacyHash } from "../src/nav-redirects.ts"
import {
  buildConnectionsModel,
  connectionHrefWithBase,
  isPersonalConnection,
} from "../src/integrations/connections-model.ts"

const EXPECTED_ADMIN_ORDER = [
  /* mine (6) */
  "profile",
  "general",
  "notify",
  "look",
  "myconn",
  "mydevices",
  /* workspace (10) */
  "workspace",
  "permissions",
  "items",
  "tags",
  "models",
  "connections",
  "caps",
  "vault",
  "retention",
  "audit",
  /* hub (4) */
  "devices",
  "health",
  "plugins",
  "storage",
  /* end (1) */
  "about",
]

const ADMIN_ONLY_IDS = ["audit", "devices", "health", "plugins", "storage"]

test("settings catalog defines exact 3 body groups + end footer and 21 unique categories in design order", () => {
  assert.deepEqual([...SETTINGS_GROUPS], ["mine", "workspace", "hub", "end"])
  assert.deepEqual([...SETTINGS_BODY_GROUPS], ["mine", "workspace", "hub"])
  const ids = SETTINGS_CATEGORIES.map((c) => c.id)
  assert.equal(ids.length, 21)
  assert.equal(new Set(ids).size, 21)
  assert.deepEqual(ids, EXPECTED_ADMIN_ORDER)
})

test("Hub admin sees 21 categories across 4 groups; non-admin sees 16 across 3 groups (no hub group, no audit)", () => {
  const adminCats = visibleSettingsCategories({ hubAdmin: true })
  assert.equal(adminCats.length, 21)
  const adminGroups = visibleSettingsGroups({ hubAdmin: true })
  assert.deepEqual(
    adminGroups.map((g) => [g.id, g.items.length]),
    [
      ["mine", 6],
      ["workspace", 10],
      ["hub", 4],
      ["end", 1],
    ],
  )

  const memberCats = visibleSettingsCategories({ hubAdmin: false })
  assert.equal(memberCats.length, 16)
  for (const id of ADMIN_ONLY_IDS) {
    assert.equal(memberCats.some((c) => c.id === id), false, `non-admin must not see ${id}`)
  }
  const memberGroups = visibleSettingsGroups({ hubAdmin: false })
  assert.deepEqual(
    memberGroups.map((g) => [g.id, g.items.length]),
    [
      ["mine", 6],
      ["workspace", 9],
      ["end", 1],
    ],
  )
})

test("wide categories use 880px and standard categories use 720px; workspace-scoped personal pages are flagged", () => {
  const wideIds = SETTINGS_CATEGORIES.filter((c) => c.wide).map((c) => c.id)
  assert.deepEqual(wideIds, ["myconn", "mydevices", "models", "connections", "health", "plugins"])
  assert.equal(settingsWidthPx("models"), SETTINGS_WIDE_WIDTH_PX)
  assert.equal(settingsWidthPx("general"), SETTINGS_DEFAULT_WIDTH_PX)
  const wsScoped = SETTINGS_CATEGORIES.filter((c) => c.wsScoped).map((c) => c.id)
  assert.deepEqual(wsScoped, ["notify", "myconn"])
})

test("resolveSettingsCategory never produces blank states for empty, unknown, or forbidden categories", () => {
  /* empty -> general on desktop, index on mobile */
  const deskDefault = resolveSettingsCategory(undefined, { hubAdmin: false, isDesktop: true })
  assert.equal(deskDefault.kind, "ok")
  assert.equal(deskDefault.spec.id, SETTINGS_DEFAULT_CAT)
  assert.equal(deskDefault.widthPx, SETTINGS_DEFAULT_WIDTH_PX)

  assert.deepEqual(resolveSettingsCategory("", { hubAdmin: true, isDesktop: false }), { kind: "index" })
  assert.deepEqual(resolveSettingsCategory("?foo=1", { hubAdmin: false, isDesktop: false }), { kind: "index" })

  /* query strings and trailing slashes are stripped */
  const withQuery = resolveSettingsCategory("profile?focus=timezone", { hubAdmin: false, isDesktop: true })
  assert.equal(withQuery.kind, "ok")
  assert.equal(withQuery.spec.id, "profile")
  assert.equal(findSettingsCategory("/models/?advanced")?.id, "models")

  /* admin-only categories resolve ok for admin and forbidden for non-admin */
  for (const id of ADMIN_ONLY_IDS) {
    const ok = resolveSettingsCategory(id, { hubAdmin: true, isDesktop: true })
    assert.equal(ok.kind, "ok")
    assert.equal(ok.spec.id, id)

    const denied = resolveSettingsCategory(id, { hubAdmin: false, isDesktop: true })
    assert.equal(denied.kind, "forbidden")
    assert.equal(denied.spec.id, id)
  }

  /* unknown category resolves explicitly to unknown */
  assert.deepEqual(resolveSettingsCategory("no-such-tab?x=1", { hubAdmin: true, isDesktop: true }), {
    kind: "unknown",
    raw: "no-such-tab",
  })
  assert.deepEqual(resolveSettingsCategory("legacy-junk/", { hubAdmin: false, isDesktop: false }), {
    kind: "unknown",
    raw: "legacy-junk",
  })

  assert.equal(settingsHref("permissions"), "#/settings/permissions")
  assert.equal(settingsHref("caps", "skills"), "#/settings/caps/skills")
  assert.equal(settingsHref("mydevices", "/nodes/local"), "#/settings/mydevices/nodes/local")
})

test("every legacy redirect targeting #/settings/* lands on a valid visible A2 category", () => {
  const legacySamples = [
    "#/integrations",
    "#/integrations/feishu",
    "#/integrations/connections/con_1?focus=im",
    "#/accounts",
    "#/accounts/acc_1?error=denied",
    "#/github",
    "#/github/ghr_1",
    "#/capabilities",
    "#/capabilities/skills",
    "#/vault",
    "#/vault/v_1",
    "#/devices",
    "#/devices/overview",
    "#/devices/nodes/local/harness",
    "#/devices/clients/cli_1",
    "#/devices/hub",
    "#/devices/monitor",
    "#/settings/data",
    "#/settings/stats",
    "#/settings/runtime",
    "#/settings/accounts",
  ]
  for (const hubAdmin of [true, false]) {
    for (const raw of legacySamples) {
      const target = resolveLegacyHash(raw, { hubAdmin })
      assert.ok(target && target.startsWith("#/settings/"), `expected settings target for ${raw} (admin=${hubAdmin}), got ${target}`)
      const catSeg = target.slice("#/settings/".length).split(/[/?]/)[0]
      const res = resolveSettingsCategory(catSeg, { hubAdmin, isDesktop: true })
      assert.equal(res.kind, "ok", `${raw} -> ${target} should resolve ok for admin=${hubAdmin}, got ${res.kind}`)
    }
  }
})

test("isPersonalConnection and buildConnectionsModel cleanly partition mine vs shared connections", () => {
  const makeConn = (overrides) => ({
    id: "c_default",
    account_id: "a_default",
    adapter: "feishu_app",
    adapter_name: "Feishu",
    identity: "bot",
    name: "Conn",
    handle: "h",
    status: "ok",
    health: { last_ok: 1, last_error: "", error_at: 0 },
    last_sync: 1,
    capabilities: [{ area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] }],
    installed: true,
    ...overrides,
  })

  const bot = makeConn({ id: "c_bot", identity: "bot", owner: { party_id: "p_org", name: "Org", is_me: false } })
  const ghApp = makeConn({ id: "c_app", adapter: "github_app", identity: "app", owner: { party_id: "p_me", name: "Me", is_me: true }, capabilities: [{ area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read"] }] })
  const selfConn = makeConn({ id: "c_self", adapter: "feishu_user", identity: "self", owner: { party_id: "p_me", name: "Me", is_me: true } })
  const myMail = makeConn({ id: "c_mymail", adapter: "imap", identity: "account", owner: { party_id: "p_me", name: "Me", is_me: true }, capabilities: [{ area: "mail", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["mail.read"] }] })
  const sharedMail = makeConn({ id: "c_teammail", adapter: "imap", identity: "account", owner: { party_id: "p_team", name: "Support", is_me: false }, capabilities: [{ area: "mail", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["mail.read"] }] })
  const unownedAccount = makeConn({ id: "c_ics", adapter: "ics", identity: "account", capabilities: [{ area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] }] })

  assert.equal(isPersonalConnection(bot), false)
  assert.equal(isPersonalConnection(ghApp), false)
  assert.equal(isPersonalConnection(selfConn), true)
  assert.equal(isPersonalConnection(myMail), true)
  assert.equal(isPersonalConnection(sharedMail), false)
  assert.equal(isPersonalConnection(unownedAccount), true)
  assert.equal(isPersonalConnection(unownedAccount, "steve"), false)

  const integrations = {
    areas: [],
    callback_urls: [],
    installations: [],
    providers: [
      {
        id: "feishu",
        name: "Feishu",
        status: "supported",
        adapters: [],
        areas: [{ area: "channel", state: "supported" }],
        connections: [bot, selfConn],
      },
      {
        id: "github",
        name: "GitHub",
        status: "supported",
        adapters: [],
        areas: [{ area: "repo", state: "supported" }],
        connections: [ghApp],
      },
      {
        id: "mail",
        name: "Mail",
        status: "supported",
        adapters: [],
        areas: [{ area: "mail", state: "supported" }],
        connections: [myMail, sharedMail],
      },
      {
        id: "ics",
        name: "ICS",
        status: "supported",
        adapters: [],
        areas: [{ area: "calendar", state: "supported" }],
        connections: [unownedAccount],
      },
    ],
  }

  const all = buildConnectionsModel(integrations, "all").all.map((r) => r.connection.id).sort()
  const mine = buildConnectionsModel(integrations, "mine").all.map((r) => r.connection.id).sort()
  const shared = buildConnectionsModel(integrations, "shared").all.map((r) => r.connection.id).sort()

  assert.deepEqual(mine, ["c_ics", "c_mymail", "c_self"])
  assert.deepEqual(shared, ["c_app", "c_bot", "c_teammail"])
  assert.deepEqual([...mine, ...shared].sort(), all)
  assert.equal(mine.filter((id) => shared.includes(id)).length, 0)

  assert.equal(connectionHrefWithBase("#/settings/myconn", "con/1", "im"), "#/settings/myconn/connections/con%2F1?focus=im")
  assert.equal(connectionHrefWithBase("#/settings/connections/", "con_2"), "#/settings/connections/connections/con_2")
})
