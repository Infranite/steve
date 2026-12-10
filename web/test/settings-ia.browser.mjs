/* Browser smoke test for Phase 1 A2 Settings IA (ia-a2-settings-S.md):
 * 1. Entering #/settings replaces the entire desktop left sidebar with SettingsSidebar (no dual sidebars).
 * 2. Hub admin sees 3 groups (mine:6, workspace:10, hub:4) + pinned About footer (21 total).
 *    Non-admin sees 2 groups (mine:6, workspace:9, no audit) + pinned About footer (16 total).
 * 3. Entering from a collapsed icon rail displays SettingsSidebar expanded without overwriting sidebar_state=false;
 *    returning via ‹ 返回 or Esc restores the previous route AND restores the collapsed rail.
 * 4. Esc inside inputs, dialogs, dropdowns and inline danger confirms does NOT leave Settings.
 * 5. G then S keyboard chord opens Settings.
 * 6. Opens EVERY single one of the 21 categories (+ nested sub-routes: node detail, account detail, GitHub, vault item)
 *    with zero pageerrors and verifies non-blank expected DOM, including:
 *    - `general` omits retired B1 `home` ("打开时进入", `data-select="home"`) setting
 *    - `profile` renders avatar, call, call_external, lang, timezone (`UserTimezoneControl`)
 *    - `myconn` shows ONLY personal connections; `connections` shows ONLY shared/company connections + GitHub repos + accounts & match rules
 *    - `mydevices` shows Nodes + Clients + Passkeys (local verification) + Access tokens
 *    - `vault` is unified (items + master key + recovery + passkey link to `#/settings/mydevices`)
 *    - `models` includes both primary model & price table (`StatsSettingsPane`)
 *    - `permissions` hosts approval policy + delegated approval; `workspace` (`概况`) no longer duplicates it
 *    - `retention` shows all 3 settings (`keepSess`, `keepRaw`, `keepMail`) + danger zone; `storage` holds HubData + Disk (`工作目录与磁盘`) + Outbox
 *    - `devices` (`这台 Hub · 设备`) shows Hub metadata, B4 Hub-admin all-nodes table (`data-hub-all-nodes-slot` with teammate computer pause & two-step revoke), defaults, sign-in methods
 *    - `health` shows unified monitor dashboard; `about` keeps link pointing to `#/settings/health`
 * 7. Unknown category (`#/settings/no-such-page`) and non-admin visiting `#/settings/devices` / `#/settings/audit`
 *    render a non-blank fallback notice (never empty!).
 * 8. Appendix D collapsed duplicates: Bot list `无人可接时` is read-only + link to `#/settings/items`;
 *    Bot Steve model tab is read-only + link to `#/settings/models`.
 * 9. Mobile 390px: `#/settings` 3-group list + `< 我的` back breadcrumb; `general` hides keyboard shortcuts;
 *    `我的` `权限` row routes to `#/settings/permissions`; zero horizontal overflow in light & dark. */
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { mkdir } from "node:fs/promises"
import { settingEditAccess, settingRequiresWorkspaceOwner } from "../src/settings-access.ts"
import { WORKSPACE_SETTINGS_SCHEMA } from "../src/gen/settings-schema.ts"
import { agentEntry, capsHub, mcpServer, skillEntry } from "./caps-mock.mjs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const sseClients = new Set()
let sseSeq = 1
const sseServer = createServer((req, res) => {
  if (req.url?.startsWith("/api/stream")) {
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store" })
    res.write(": ok\n\n")
    sseClients.add(res)
    req.on("close", () => sseClients.delete(res))
    return
  }
  res.writeHead(404).end()
})
await new Promise((resolve) => sseServer.listen(0, "127.0.0.1", resolve))
const ssePort = sseServer.address().port
const emitSse = (payload) => {
  const frame = `id: e1:${sseSeq++}\ndata: ${JSON.stringify(payload)}\n\n`
  for (const res of sseClients) res.write(frame)
}
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5195"
const shots = process.env.STEVE_TEST_ARTIFACTS || process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })

const NOW = Date.now()
const ws = { id: "ws_prod", name: "产品研发", description: "核心产品与基础服务", item_prefix: "ST", sort: 0, created: NOW - 86_400_000 * 30, role: "owner" }
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: "claude-opus-5-5", reasoning_effort: "high", rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "ask", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: NOW, workspaces: ["ws_prod"], memories: 2 },
  { id: "dev", name: "开发", role: "代码实现", main: false, harness: "claude-code", model: "claude-sonnet-5-5", reasoning_effort: "default", rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: NOW, workspaces: ["ws_prod"], memories: 1 },
]

function makeDefaultAdminNodes(owner) {
  return [
    { node_id: "local", name: "办公室 Mac mini", local: true, owner_kind: "hub", owner: "usr_00000000000000a1", owner_name: null, owner_is_hub_admin: false, is_mine: false, state: "active", linked: true, node_version: "0.4.12", version_behind: false, last_seen: NOW, max_sessions: 4, running: 1, waiting: 0, created: 1 },
    { node_id: "node_mbp", name: "林舟的 MacBook Pro", local: false, owner_kind: "user", owner: "usr_00000000000000a1", owner_name: "林舟", owner_is_hub_admin: true, is_mine: owner, state: "active", linked: true, node_version: "0.4.13", version_behind: false, last_seen: NOW - 30_000, max_sessions: 4, running: 0, waiting: 0, created: 2 },
    { node_id: "node_takeover", name: "苏岩的台式机", local: false, owner_kind: "user", owner: "usr_00000000000000a2", owner_name: "苏岩", owner_is_hub_admin: true, is_mine: false, state: "paused", pause_reason: "takeover_suspected", linked: true, node_version: "0.4.12", version_behind: false, last_seen: NOW - 180_000, max_sessions: 4, running: 0, waiting: 0, created: 3 },
    { node_id: "node_member", name: "王磊的 MacBook Pro", local: false, owner_kind: "user", owner: "usr_00000000000000b1", owner_name: "王磊", owner_is_hub_admin: false, is_mine: !owner, state: "active", linked: true, node_version: "0.4.11", version_behind: true, last_seen: NOW - 120_000, max_sessions: 2, running: 2, waiting: 0, created: 4 },
    { node_id: "node_offline", name: "实习生工作站", local: false, owner_kind: "user", owner: "usr_00000000000000b2", owner_name: null, owner_is_hub_admin: false, is_mine: false, state: "active", linked: false, offline: { reason: "protocol_mismatch", since: NOW - 7_200_000, duration_ms: 7_200_000 }, node_version: "0.4.9", version_behind: true, last_seen: NOW - 7_200_000, max_sessions: 2, running: 0, waiting: 0, created: 5 },
    { node_id: "node_revoked", name: "测试 Linux", local: false, owner_kind: "user", owner: "usr_00000000000000b1", owner_name: "王磊", owner_is_hub_admin: false, is_mine: !owner, state: "revoked", linked: false, offline: { reason: "revoked", since: NOW - 3_600_000, duration_ms: 3_600_000 }, node_version: "0.4.10", version_behind: true, last_seen: NOW - 86_400_000, revoked_at: NOW - 3_600_000, revoked_by: "usr_00000000000000a1", revoked_by_name: "林舟", max_sessions: 1, running: 0, waiting: 0, created: 6 },
  ]
}

function makeMocks({ owner = true, updateOwner = owner, wsRole = owner ? "owner" : "member", includePersonalConns = true, botPatches = [], settingsPatches = [], vaultInitCalls = [], vaultInitialized = true, adminState } = {}) {
  const isWsOwner = wsRole === "owner"
  const botList = bots.map((b) => ({ ...b, fallback_surfaces: [...(b.fallback_surfaces ?? [])] }))
  const settings = { awayH: "4", quiet: "23:00 – 08:00", noExecutor: "ask", accDefault: "auto", keepSess: "永久", keepRaw: "7", keepMail: "90" }
  let statsTzExplicit = null
  let statsTzSource = "hub"
  const meUser = isWsOwner
    ? { id: owner ? "usr_00000000000000a1" : "usr_00000000000000a2", party_id: owner ? "p_owner" : "p_ws_owner", name: "林舟", login: "linzhou", email: "linzhou@example.com", role: owner ? "owner" : "member" }
    : { id: "usr_00000000000000b1", party_id: "p_member", name: "王磊", login: "wanglei", email: "wanglei@example.com", role: owner ? "owner" : "member" }
  const state = adminState ?? {
    reads: 0,
    acts: [],
    failNextPause: false,
    nodes: makeDefaultAdminNodes(owner),
  }

  let contact = {
    id: meUser.party_id,
    name: meUser.name,
    is_me: true,
    kind: "real",
    aliases: [],
    rels: ["me"],
    tags: [],
    org: null,
    avatar: null,
    note: "",
    status: "active",
    visibility: "private",
    profile: { checked: 1, next_check: null, source: null, fields: {} },
    jobs: [],
    attrs: [
      { id: "at_call", key: "call", label: "Steve 叫你", value: meUser.name, source: "me", source_label: "你确认", status: "confirmed", level: "public" },
      { id: "at_ext", key: "call_external", label: "向别人介绍你", value: `${meUser.name}（产品研发）`, source: "me", source_label: "你确认", status: "confirmed", level: "public" },
      { id: "at_lang", key: "lang", label: "语言", value: "简体中文", source: "me", source_label: "你确认", status: "confirmed", level: "public" },
    ],
    teams: [],
    merges: [],
    reports_to: [],
  }

  const personalConn = {
    id: "con_self_fs",
    account_id: "acc_self_fs",
    adapter: "feishu_user",
    adapter_name: "飞书",
    identity: "self",
    name: meUser.name,
    handle: "user_1",
    provider: "feishu",
    provider_name: "飞书",
    status: "ok",
    health: { last_ok: NOW - 60_000, last_error: "", error_at: 0 },
    last_sync: NOW - 60_000,
    capabilities: [{ area: "send_as_you", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive", "msg.send_as_user"] }],
    caps: ["msg.receive", "msg.send_as_user"],
    available_caps: ["msg.receive", "msg.send_as_user"],
    owner: { party_id: meUser.party_id, name: meUser.name, is_me: true },
    linked: [{ domain: "im", count: 7, href: "#/channels" }],
    installed: true,
  }
  const sharedBotConn = {
    id: "con_bot_fs",
    account_id: "acc_bot_fs",
    adapter: "feishu_app",
    adapter_name: "飞书",
    identity: "bot",
    name: "Steve 助手",
    handle: "cli_bot",
    provider: "feishu",
    provider_name: "飞书",
    status: "ok",
    health: { last_ok: NOW - 60_000, last_error: "", error_at: 0 },
    last_sync: NOW - 60_000,
    capabilities: [{ area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] }],
    caps: ["msg.receive"],
    available_caps: ["msg.receive"],
    owner: { party_id: "p_org", name: "示例公司", is_me: false },
    linked: [{ domain: "im", count: 5, href: "#/channels" }],
    installed: true,
  }
  const sharedGhConn = {
    id: "con_gh_app",
    account_id: "acc_gh_app",
    adapter: "github_app",
    adapter_name: "GitHub App",
    identity: "app",
    name: "steve-ops",
    handle: "steve-ops",
    provider: "github",
    provider_name: "GitHub",
    status: "ok",
    health: { last_ok: NOW - 60_000, last_error: "", error_at: 0 },
    last_sync: NOW - 60_000,
    capabilities: [{ area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read"] }],
    caps: ["repo.read"],
    available_caps: ["repo.read"],
    owner: { party_id: "p_org", name: "示例公司", is_me: false },
    linked: [{ domain: "repo", count: 1, href: "#/settings/connections/github" }],
    installed: true,
  }

  const integrations = {
    areas: [],
    callback_urls: [],
    installations: [
      {
        id: "inst_fs",
        provider: "feishu",
        provider_name: "飞书",
        name: "Steve 助手",
        status: "ok",
        missing: 0,
        identities: [
          { kind: "steve", connection: sharedBotConn },
          ...(includePersonalConns ? [{ kind: "you", connection: personalConn }] : []),
        ],
      },
    ],
    providers: [
      {
        id: "feishu",
        name: "飞书",
        status: "supported",
        adapters: [
          { id: "feishu_app", name: "机器人", identity: "bot", auth: "credential", device: false, capabilities: [], pairing: null, channel: null },
          { id: "feishu_user", name: "你本人", identity: "self", auth: "oauth", device: true, capabilities: [], pairing: null, channel: null },
        ],
        areas: [{ area: "channel", state: "supported" }, { area: "calendar", state: "supported" }],
        connections: includePersonalConns ? [sharedBotConn, personalConn] : [sharedBotConn],
      },
      {
        id: "github",
        name: "GitHub",
        status: "supported",
        adapters: [
          { id: "github_app", name: "GitHub App", identity: "app", auth: "managed", device: false, capabilities: [], pairing: null, channel: null },
        ],
        areas: [{ area: "repo", state: "supported" }],
        connections: [sharedGhConn],
      },
    ],
  }

  const accountMine = {
    id: "acc_self_fs",
    system: { id: "feishu", name: "飞书", kind: "comm" },
    party: { id: meUser.party_id, name: meUser.name, type: "person", is_me: true },
    kind: "personal",
    handle: meUser.login,
    display_name: meUser.name,
    verified: true,
    confidence: 1,
    source: "connect",
    source_label: "你接入",
    connection: { id: "con_self_fs", status: "ok", caps: ["msg.receive", "msg.send_as_user"], last_sync: NOW },
    vault_items: [],
    revision: 1,
  }
  const accountPlain = {
    id: "acc_plain",
    system: { id: "mail", name: "邮箱", kind: "comm" },
    party: { id: meUser.party_id, name: meUser.name, type: "person", is_me: true },
    kind: "personal",
    handle: meUser.email,
    display_name: meUser.email,
    verified: true,
    confidence: 1,
    source: "manual",
    source_label: "手动记录",
    connection: null,
    vault_items: [],
    revision: 1,
  }
  const accountColleague = {
    id: "acc_colleague_fs",
    system: { id: "feishu", name: "飞书", kind: "comm" },
    party: { id: "pty_chenmin", name: "陈敏", type: "contact", is_me: false },
    kind: "personal",
    handle: "chenmin",
    display_name: "陈敏",
    verified: true,
    confidence: 1,
    source: "sync",
    source_label: "通讯录",
    connection: null,
    vault_items: [],
    revision: 1,
  }
  const accountOrg = {
    id: "acc_org_gh",
    system: { id: "github", name: "GitHub", kind: "code" },
    party: { id: "pty_org", name: "示例科技", type: "org", is_me: false },
    kind: "company",
    handle: "example-tech",
    display_name: "示例科技",
    verified: true,
    confidence: 1,
    source: "connect",
    source_label: "公司接入",
    connection: null,
    vault_items: [],
    revision: 1,
  }

  const vaultItem = {
    id: "vi_1",
    title: "生产库只读账号",
    template: "login",
    sensitivity: "normal",
    site: "db.example.com",
    vault: { id: "v_shared", name: "共享保险箱", scope: "shared" },
    account: null,
    grants: [],
    fields: [{ id: "f_1", label: "用户名", secret: false, value: "readonly" }],
    updated: NOW - 3_600_000,
    created: NOW - 86_400_000,
  }

  const ghOverview = {
    apps: [{ app_id: 101, slug: "steve-ops", owner: "example-org", account_type: "Organization", html_url: "https://github.com/apps/steve-ops", installed: true, private: false }],
    connections: [{ id: "con_gh_app", kind: "app", account: "steve-ops", target: "example-org", status: "ok", health: { last_ok: NOW, last_error: "", error_at: 0 } }],
    repos: [
      {
        id: "ghr_1",
        full_name: "example-org/billing-api",
        private: true,
        default_branch: "main",
        enabled: true,
        healthy: true,
        problem: null,
        ingest: "app",
        open_prs: 2,
        open_issues: 4,
        last_delivery: NOW - 600_000,
        project: { id: "prj_1", name: "支付后台" },
        connection: { id: "con_gh_app", kind: "app", account: "steve-ops" },
        settings: { merge_method: "squash", delete_branch: true, ci_fail: "supplement" },
        revision: 1,
      },
    ],
    suggestions: [],
  }

  const healthPayload = {
    window: "15m",
    window_seconds: 900,
    sampled_at: NOW,
    series: [
      { at: NOW - 120_000, http_p95: 0.08, write_lock_wait_p95: 0.01, hub_cpu: 0.14, hub_memory: 268_435_456 },
      { at: NOW - 60_000, http_p95: 0.09, write_lock_wait_p95: 0.012, hub_cpu: 0.16, hub_memory: 272_629_760 },
      { at: NOW, http_p95: 0.07, write_lock_wait_p95: 0.009, hub_cpu: 0.15, hub_memory: 270_000_000 },
    ],
    checks: [
      { key: "http_p95", value: 0.07, unit: "seconds", max: 0.5 },
      { key: "write_lock_wait_p95", value: 0.009, unit: "seconds", max: 0.1 },
      { key: "hub_cpu", value: 0.15, unit: "ratio", max: 0.8 },
      { key: "hub_memory", value: 270_000_000, unit: "bytes", max: 2_147_483_648 },
      { key: "node_link", subject: "local", value: 1, unit: "up" },
    ],
    warnings: [],
  }

  const caps = capsHub({
    mcp: [mcpServer("bmcp_1", "github", "stdio", { command: "npx", args: ["-y", "example-mcp"], bots: [{ id: "dev", enabled: true }] })],
    skill: [skillEntry("bskill_1", "code-review", "合并前审查改动。", "# 审查", { bots: [{ id: "dev", enabled: true }] })],
    a2a: [agentEntry("a2a_1", "helper", "示例助手", { skills: [], bots: [] })],
  })

  return async (route) => {
    const req = route.request()
    const u = new URL(req.url())
    if (u.origin !== base) return route.abort()
    const p = u.pathname
    const m = req.method()
    const json = (body, status = 200) => route.fulfill({ status, json: body })

    if (p === "/auth/hello") return json({ name: "steve", version: "0.4.12", api: 2, login: { token: false, oidc: false } })
    if (!p.startsWith("/api/")) return route.continue()
    if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })

    if (p === "/api/shell") {
      return json({
        version: "0.4.12",
        web_version: "0.4.12",
        owner,
        update: { version: "0.4.13", owner: updateOwner },
        me: { user_id: meUser.id, ...meUser },
        user_timezone: { explicit: "Asia/Shanghai", effective: "Asia/Shanghai", hub: "Asia/Shanghai", source: "user" },
        workspace: { ...ws, role: wsRole },
        workspaces: [{ ...ws, role: wsRole }],
        bots: botList,
        allBots: botList.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })),
        projects: [{ id: "prj_1", name: "支付后台", archived: false, color: "#3b82f6", dir: "/tmp/billing", description: "" }],
        tags: [{ id: "bug", name: "修复", cat: "kind", desc: "缺陷修复", by: "builtin", created: "" }],
        tagUses: { bug: 2 },
        settings: { ...settings },
        devices: [{ id: "local", name: "办公室 Mac mini", local: true, online: true, max_sessions: 4, active_sessions: 1 }],
        runtimes: [{ id: "claude-code", name: "Claude Code", ok: true, version: "1.0.0", path: "/usr/local/bin/claude", models: ["claude-opus-5-5"], note: "", modes: ["ask", "auto"] }],
      })
    }
    if (p === "/api/snapshot") return json({ epoch: "e1", rev: 1, cursor: "e1:1", views: { item: [], session: [], decision: [] } })
    if (p === "/api/summary") return json({ ws: ws.id, workspace_name: ws.name, thinking: false, hold: null })
    if (p === "/api/views/page") return json({ rev: 1, views: [], next: null })
    if (p === "/api/me") return json({ user: meUser, version: "0.4.12", web_version: "0.4.12" })
    if (p.startsWith("/api/stewards/")) return json({ object: { object_type: "bot", object_id: "steve", type_label: "Bot", name: "Steve", kind: null, detail: "", party_id: null }, stewards: [] })
    if (p === "/api/me/contact" || p === "/api/contacts/me") return json(contact)
    if (p === "/api/me/profile") {
      return json({
        user_id: meUser.id,
        has_directory_plugin: false,
        name: { value: meUser.name, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
        title: { value: null, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
        department: { chain: [], directory_chain: [], origin: null, overridden: false, source_label: null, updated_at: null },
        manager: { value: null, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
        work_location: { value: null, directory_value: null, origin: null, overridden: false, directory_provides_location: false, source_label: null, updated_at: null },
        timezone: { iana: "Asia/Shanghai", configured: true, local_time: "09:30" },
        online_hours: { status: "not_enough_data", windows: null, origin: null, overridden: false, sample_days: 0, min_active_days: 10, window_days: 28, computed_at: null },
        languages: { shares: [], origin: null, overridden: false, sample_days: 0, computed_at: null },
        who_i_am: [],
        how_i_communicate: [],
        rules: [],
        can_edit_memory: true,
        current_focus: [],
        recent_results: { items: [], computed_at: null, window_days: 28 },
        help_with: [],
        interests: [],
        data_sources: [],
        prompt_header_preview: null,
        prompt_header_chars: 0,
        prompt_header_max_chars: 300,
      })
    }
    if (p.startsWith("/api/attrs/") && m === "PATCH") {
      const id = p.split("/").at(-1)
      const body = req.postDataJSON()
      contact = { ...contact, attrs: contact.attrs.map((a) => (a.id === id ? { ...a, ...body } : a)) }
      return json({ ok: true })
    }
    if (p === "/api/hub-metadata") {
      return json({
        can_edit: owner,
        edit_reason: owner ? null : "owner_only",
        device_id: "hub",
        metadata: { hub_id: "hub_demo_01", display_name: "办公室 Mac mini", purpose_note: "团队研发 Hub", revision: 3, updated_at: NOW, updated_by: "林舟" },
        addresses: [{ url: base, page: base, kind: "lan" }],
      })
    }
    if (p === "/api/nodes") {
      return json({
        hub_version: "0.4.12",
        nodes: [
          { node_id: "local", name: "办公室 Mac mini", fingerprint: "fp_local_0001", local: true, state: "active", linked: true, node_version: "0.4.12", max_sessions: 4, running: 1, waiting: 0, host: { os: "macos", arch: "arm64", cpus: 10, hostname: "office-mini.local" } },
          { node_id: "node_mbp", name: `${meUser.name}的 MacBook Pro`, fingerprint: "fp_mbp_0002", local: false, state: "active", linked: true, node_version: "0.4.12", max_sessions: 4, running: 0, waiting: 0, link: { route: "lan", tls: true }, host: { os: "macos", arch: "arm64", cpus: 12, hostname: "mbp.local" } },
        ],
      })
    }
    if (p === "/api/admin/nodes") {
      state.reads += 1
      if (!owner) return json({ error: "只有 Hub 管理员能查看和管理所有人的电脑" }, 403)
      return json({
        hub_version: "0.4.12",
        nodes: state.nodes,
      })
    }
    if (p.startsWith("/api/admin/nodes/") && m === "POST") {
      const parts = p.split("/")
      const id = decodeURIComponent(parts[4] || "")
      const action = parts[5] || ""
      if (!owner) return json({ error: "仅 Hub 管理员可以管理全部 Node", code: "forbidden", reason: "node.admin_only" }, 403)
      if (id === "local") return json({ error: "这台 Hub 自带的内置电脑请在原卡片里暂停、恢复或管理", code: "conflict", reason: "node.admin_local_managed_separately" }, 409)
      if (state.failNextPause && action === "pause") {
        state.failNextPause = false
        return json({ error: "not possible", code: "conflict", reason: "node.admin_state_conflict" }, 409)
      }
      state.acts.push({ id, action })
      state.nodes = state.nodes.map((n) => {
        if (n.node_id !== id) return n
        if (action === "pause") return { ...n, state: "paused", pause_reason: "manual" }
        if (action === "resume") {
          const { pause_reason: _drop, ...rest } = n
          return { ...rest, state: "active" }
        }
        if (action === "revoke") return { ...n, state: "revoked", linked: false, offline: { reason: "revoked", since: NOW, duration_ms: 0 }, revoked_at: NOW, revoked_by: meUser.id, revoked_by_name: meUser.name }
        return n
      })
      return json({ ok: true })
    }
    if (p === "/api/node-tags") return json({ tags: {} })
    if (p === "/api/devices") {
      return json({
        devices: [
          { id: "hub", node_id: "local", name: "办公室 Mac mini", roles: ["Hub"], connected: true, can_configure: owner, revision: 0, os: "macos", version: "0.4.12", status: "online", max_sessions: 4, seen: NOW, created: NOW },
        ],
        runtimes: [],
      })
    }
    if (p === "/api/node-harnesses") return json({ harnesses: {} })
    if (p === "/api/nodes/vitals" || p === "/api/vitals") return json({ vitals: {}, nodes: {} })
    if (p === "/api/nodes/harnesses") return json({ harnesses: {} })
    if (p === "/api/nodes/maintenance-log") return json({ entries: [] })
    if (/^\/api\/nodes\/[^/]+\/dispatch$/.test(p)) return json({ node_id: p.split("/")[3], bots: [] })
    if (p === "/api/nodes/tailcat") return json({ available: true, enabled: false, running: false })
    if (p === "/api/nodes/upgrade-default") return json({ policy: "auto" })
    if (p === "/api/nodes/context-default") return json({ load_owner_context: true })
    if (p === "/api/node-context") return json({ owner_context: "on" })
    if (p === "/api/access") {
      return json({
        me: meUser.id,
        all: false,
        current: "cli_cur",
        route: "lan",
        users: { [meUser.id]: meUser.name },
        clients: [
          { id: "cli_cur", name: "Chrome · 这台 Mac", kind: "browser", platform: "macOS", user_id: meUser.id, created: NOW - 86_400_000, last_seen: NOW, last_route: "lan", online: true, revoked: null },
          { id: "cli_mac", name: "Steve for Mac", kind: "mac", platform: "macOS", user_id: meUser.id, created: NOW - 86_400_000 * 5, last_seen: NOW - 3_600_000, last_route: "lan", online: false, revoked: null },
        ],
        tokens: [{ id: "tok_1", name: "ci-scripts", created: NOW - 86_400_000 * 10, last_used: NOW - 86_400_000, expires: null, revoked: null }],
      })
    }
    if (p === "/api/access/oidc") return owner ? json({ source: "none", callback: `${base}/auth/callback`, issuer: "", client_id: "", has_secret: false }) : json({ error: "forbidden" }, 403)
    if (p === "/api/connections/integrations") return json(integrations)
    if (p === "/api/accounts") {
      const scope = u.searchParams.get("scope")
      if (scope === "mine") return json([accountMine, accountPlain])
      if (scope === "company") return json([accountColleague, accountOrg])
      return json([accountMine, accountPlain, accountColleague, accountOrg])
    }
    if (p === "/api/accounts/acc_self_fs") return json(accountMine)
    if (p === "/api/connections/con_self_fs") return json({ ...personalConn, auth: "oauth" })
    if (p === "/api/match-rules") return json([{ id: "r_1", kind: "email_prefix", enabled: true, config: { same_org_only: true, exclude: ["admin", "noreply"], min_len: 4 } }])
    if (p === "/api/systems") return json([{ id: "feishu", name: "飞书", kind: "comm" }, { id: "mail", name: "邮箱", kind: "comm" }])
    if (p === "/api/connections/adapters") return json([])
    if (p === "/api/github") return json(ghOverview)
    if (p.startsWith("/api/github/ghr_1/")) return json([])
    if (p === "/api/vault/status") {
      return json(vaultInitialized
        ? { initialized: true, keychain: "ok", kek_version: 2, rotating: false, passkeys: 1, keystore: { kind: "keychain", label: "macOS 钥匙串" } }
        : { initialized: false, keychain: "ok", kek_version: null, rotating: false, passkeys: 0 })
    }
    if (p === "/api/vaults") return json([{ id: "v_shared", name: "共享保险箱", scope: "shared", backend: "local", items: 1 }])
    if (p === "/api/vault/templates") return json([{ id: "login", name: "网站登录", fields: [], default_sensitivity: "normal", source: "builtin" }])
    if (p === "/api/vault/items") return json([vaultItem])
    if (p === "/api/vault/items/vi_1") return json(vaultItem)
    if (p === "/api/vault/init" && m === "POST") {
      vaultInitCalls.push(m)
      return isWsOwner ? json({ recovery_code: "RC-1234-5678" }) : json({ error: "forbidden" }, 403)
    }
    if (p === "/api/vault/uses") return json([])
    if (p === "/api/passkeys") return json([{ id: "pk_1", name: "MacBook Pro Touch ID", rp_id: "steve.local", created: NOW - 86_400_000 * 7, last_used: NOW - 3_600_000 }])
    if (p === "/api/permission-policy") return json({ policy: { mode: "auto", preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: true }, revision: 1, actor: "linzhou" }, editable: isWsOwner, harnesses: [{ id: "claude-code", name: "Claude Code", ready: true, auto: true, auto_mode: "auto", full_access: true, full_access_mode: "bypassPermissions", nested_sandbox: true }], unconfined_harnesses: [] })
    if (p === "/api/permission-policy/delegated") return json({ policy: { enabled: false, min_confidence_pct: 85, categories: { tool_call: true, question: false, action: false, stall: true, acceptance: false }, revision: 1, actor: null }, editable: isWsOwner, breaker: { tripped: false, consecutive_errors: 0, limit: 3, last_error: null, tripped_at: null }, stats: { approved: 0, rejected: 0, escalated: 0, blocked_red_line: 0, errors: 0 }, recent: [] })
    if (p === "/api/runtimes") return json([{ id: "claude-code", name: "Claude Code", ok: true, version: "1.0.0", path: "/usr/local/bin/claude", models: ["claude-opus-5-5"], note: "", modes: ["ask", "auto"], skills: true }])
    if (p === "/api/settings/models") {
      return json({
        max: 3,
        steve: { bot_id: "steve", name: "Steve", harness: "claude-code", model: "claude-opus-5-5", bot_effort: "high", runs_on: "claude-code", models: ["claude-opus-5-5"], effort: "high", note: null, model_note: null },
        harnesses: [
          { id: "claude-code", name: "Claude Code", efforts: [{ key: "low", label: "低" }, { key: "medium", label: "中" }, { key: "high", label: "高" }], default_models: ["claude-opus-5-5", "claude-haiku-5-5"] },
        ],
        purposes: [
          { key: "chat", label: "对话回答", desc: "默认对话", value: null, follows: true, effective: { harness: "claude-code", models: ["claude-opus-5-5"], effort: "high" }, recommended: null, codex_note: null, recent: null },
          { key: "route", label: "分流", desc: "轻量分流", value: { harness: "claude-code", models: ["claude-haiku-5-5"], effort: null }, follows: false, effective: { harness: "claude-code", models: ["claude-haiku-5-5"], effort: null }, recommended: { harness: "claude-code", models: ["claude-haiku-5-5"], effort: null }, codex_note: null, recent: null },
        ],
        agents: [{ harness: "claude-code", name: "Claude Code", models: [], value: null, default: "claude-opus-5-5" }],
      })
    }
    if (p === "/api/system/models" || (p.startsWith("/api/runtimes/") && p.endsWith("/models"))) {
      return json({ harness: "claude-code", name: "Claude Code", source: "mock", default: "claude-opus-5-5", families: ["main"], models: ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"].map((id) => ({ id, label: id, family: "main", via: null, note: null, efforts: [] })) })
    }
    if (p === "/api/stats/prices") {
      const table = [{ match: "claude-opus-5-5", input: 5, output: 25, cache_read: 0.5, cache_write: 6.25, note: "builtin" }]
      return json({
        tz: statsTzExplicit ?? "Asia/Shanghai",
        tz_explicit: statsTzExplicit,
        tz_source: statsTzSource,
        hub_tz: "Asia/Shanghai",
        can_edit_tz: isWsOwner,
        custom: false,
        defaults: table,
        catalog: { source: "Models.dev", url: "https://models.dev/api.json", enabled: true, synced: NOW - 3_600_000, models: 320, error: null, tried: NOW - 3_600_000 },
        unpriced: [],
        models: [{ model: "claude-opus-5-5", tokens: 1250000, match: "claude-opus-5-5", via: null, price: { ...table[0], source: "models_dev", via: null, since: 0 } }],
        prices: table,
      })
    }
    if (p === "/api/stats/timezone" && m === "PUT") {
      if (!isWsOwner) return json({ error: "forbidden" }, 403)
      const body = req.postDataJSON() ?? {}
      statsTzExplicit = body.timezone ?? null
      statsTzSource = statsTzExplicit ? "workspace" : "hub"
      return json({
        explicit: statsTzExplicit,
        effective: statsTzExplicit ?? "Asia/Shanghai",
        hub: "Asia/Shanghai",
        source: statsTzSource,
        can_edit: isWsOwner,
        rebuilding: false,
      })
    }
    if (p === "/api/settings" && m === "PATCH") {
      const body = req.postDataJSON() ?? {}
      if (!isWsOwner && Object.keys(body).some((k) => settingRequiresWorkspaceOwner(k))) {
        return json({ error: "workspace_owner_required" }, 403)
      }
      Object.assign(settings, body)
      settingsPatches.push(body)
      return json({ ok: true })
    }
    if (p === "/api/system/health") return owner ? json(healthPayload) : json({ error: "forbidden" }, 403)
    if (p === "/api/system/health-watch") return owner ? json({ swept_at: NOW, active: [], recent_reclaims: [], thresholds: { sweep_interval_secs: 300, channel_inbound_silence_hours: 24, channel_startup_grace_hours: 2, outbound_consecutive_fails: 3, outbound_failure_window_hours: 1, disk_low_bytes: 60 * 2 ** 30, disk_floor_bytes: 20 * 2 ** 30, disk_hysteresis_bytes: 5 * 2 ** 30, node_offline_mins: 10, node_version_grace_mins: 30, orphan_min_age_secs: 3600, orphan_scan_every_sweeps: 6 } }) : json({ error: "forbidden" }, 403)
    if (p === "/api/system/backup") return owner ? json({ available: true, database: "/var/lib/steve/steve.db", dir: "/var/backups/steve", settings: { enabled: true, keep_days: 14 }, last: { snapshot_id: "snap_1", at: NOW - 7_200_000 }, repository: { bytes: 1_073_741_824, available_bytes: 107_374_182_400 }, error: null }) : json({ error: "forbidden" }, 403)
    if (p === "/api/system/workspaces") return owner ? json({ root: "/var/lib/steve/worktrees", free: 500 * 2 ** 30, total: 1000 * 2 ** 30, pressure: "ok", policy: { floor: 20 * 2 ** 30, low: 60 * 2 ** 30, idle_ms: 86_400_000 * 7 }, measured_at: NOW, entries: [], scratch: [], orphans: [], trash: 0, git: "2.45.0" }) : json({ error: "forbidden" }, 403)
    if (p === "/api/system/outbox") return owner ? json({ total: 0, dead: 0, groups: [] }) : json({ error: "forbidden" }, 403)
    if (p === "/api/plugins") return json({ owner, stores: [], entries: [], updates: 0 })
    if (p === "/api/plugins/themes") return json({ themes: [] })
    if (p === "/api/audit") return owner ? json({ entries: [], names: {}, more: false }) : json({ error: "forbidden" }, 403)
    if (p === "/api/updates" || p === "/api/updates/status") return json({ repository: "example/steve", current: { hub: "0.4.12", web: "0.4.12" }, capability: { owner, managed: false, can_execute: false, reason: "dev" }, check: { status: "up_to_date", checked_at: NOW }, operation: null, history: [] })
    if (p === "/api/me/notification-policy") return json({ enabled: false, mode: "log", party_id: meUser.party_id, space_id: null, quiet_start: null, quiet_end: null, starred_in_quiet: false })
    if (p === "/api/me/notification-targets") return json({ targets: [] })
    if (p === "/api/me/notifications") return json([])
    if (p === "/api/bot-teams") return json({ default: "team_1", editable: isWsOwner, teams: [{ id: "team_1", name: "核心交付", members: [{ bot: "dev", nodes: null }] }] })
    if (await caps.handle(route, m, p)) return
    if (p === "/api/channels") return json({ accounts: [] })
    if (p === "/api/spaces" || p === "/api/personas") return json([])
    if (p === "/api/todos") return json({ todos: [] })
    if (p === "/api/proposals/settings") return json({ weekly_cap_mode: "limit", weekly_cap_limit: 35, weekly_digest_enabled: true, auto_archive_days: 90, repetition_wake_threshold: 3, revision: 1, updated_by: "owner", updated_at: NOW })
    if (p === "/api/proposals/filter-rules") return json({ rules: [] })
    if (p === "/api/proposals/audit") return json({ logs: [] })
    if (p === "/api/calendar/events") return json({ events: [] })
    if (p.startsWith("/api/stats/summary")) return json({ agents: { turns: 0, tools: 0 }, throughput: { done: 0, wip: 0 }, quality: { first_pass: 0, first_pass_n: 0 }, time: { lead: { avg: null, p50: null } }, per_item: { est_avg: null }, spend: { est: 0 }, usage: { hit_rate: 0, total: 0 } })
    if (p.startsWith("/api/bots/") && m === "PATCH") {
      const id = p.split("/").at(-1)
      const body = req.postDataJSON() ?? {}
      botPatches.push({ id, body })
      const touchesMainModel = ["harness", "model", "reasoning_effort", "fallback_surfaces"].some((k) => k in body)
      if (id === "steve" && !owner && touchesMainModel) {
        return json({ error: "Only the instance admin can change the main Bot's model settings" }, 403)
      }
      const idx = botList.findIndex((b) => b.id === id)
      if (idx >= 0) {
        botList[idx] = { ...botList[idx], ...body, revision: botList[idx].revision + 1 }
        return json(botList[idx])
      }
      return json({ ok: true })
    }
    if (m === "GET") return json({})
    return json({ ok: true })
  }
}

async function openPage({ owner = true, updateOwner = owner, wsRole = owner ? "owner" : "member", includePersonalConns = true, width = 1512, height = 900, scheme = "light", hash = "/#/items", vaultInitialized = true } = {}) {
  const ctx = await browser.newContext({ locale: "zh-CN", viewport: { width, height }, reducedMotion: "reduce", colorScheme: scheme })
  const page = await ctx.newPage()
  page.setDefaultTimeout(10_000)
  const errors = []
  const botPatches = []
  const settingsPatches = []
  const adminState = {
    reads: 0,
    acts: [],
    failNextPause: true,
    nodes: makeDefaultAdminNodes(owner),
  }
  const vaultInitCalls = []
  page.on("pageerror", (e) => { console.error("[pageerror]", e.stack || e.message); errors.push(e.message) })
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route("**/*", makeMocks({ owner, updateOwner, wsRole, includePersonalConns, botPatches, settingsPatches, vaultInitCalls, vaultInitialized, adminState }))
  await page.goto(base + hash)
  return { ctx, page, errors, botPatches, settingsPatches, vaultInitCalls, adminState }
}

try {
  // 1. Admin desktop: sidebar swap, 3 groups + About = 21 items, collapsed rail restore, Esc blocking, G S chord, ALL 21 pages
  {
    const { ctx, page, errors, botPatches, settingsPatches, adminState } = await openPage({ owner: true, width: 1512, hash: "/#/items" })
    try {
      // Collapse main sidebar first (writes sidebar_state=false cookie)
      await page.locator("[data-sidebar-toggle]").click()
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")
      assert.match(await page.evaluate(() => document.cookie), /sidebar_state=false/)

      // Open Settings via G then S keyboard chord
      await page.keyboard.press("g")
      await page.keyboard.press("s")
      await page.waitForFunction(() => location.hash === "#/settings")
      await page.locator("[data-settings-sidebar]").waitFor()

      // A3 Item #2: Hub admin sees blue About update dot in SettingsSidebar (not orange bg-attention)
      const sidebarAboutDot = page.locator('[data-settings-sidebar] [data-settings-update-dot]')
      assert.equal(await sidebarAboutDot.count(), 1, "Hub admin sees About dot in SettingsSidebar")
      const dotStyles = await sidebarAboutDot.evaluate((el) => {
        const probe = document.createElement("span")
        probe.style.backgroundColor = "var(--blue)"
        document.body.appendChild(probe)
        const blueBg = getComputedStyle(probe).backgroundColor
        probe.remove()
        return {
          hasBlueClass: el.classList.contains("bg-blue"),
          hasAttentionClass: el.classList.contains("bg-attention"),
          bg: getComputedStyle(el).backgroundColor,
          blueBg,
        }
      })
      assert.equal(dotStyles.hasBlueClass, true)
      assert.equal(dotStyles.hasAttentionClass, false)
      assert.equal(dotStyles.bg, dotStyles.blueBg)

      // Main sidebar is replaced (no dual sidebars!)
      assert.equal(await page.locator("[data-sidebar-nav]").count(), 0, "main sidebar replaced by SettingsSidebar")
      assert.equal(await page.locator("[data-settings-sidebar]").count(), 1)
      // SettingsSidebar is forced expanded despite collapsed main rail, cookie stays false!
      assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "expanded")
      assert.match(await page.evaluate(() => document.cookie), /sidebar_state=false/, "entering Settings must not overwrite sidebar_state cookie")

      // Verify exact 3 body groups + end footer and 21 items in design order
      const groups = await page.locator("[data-settings-sidebar] [data-settings-group]").evaluateAll((els) =>
        els.map((el) => [
          el.getAttribute("data-settings-group"),
          [...el.querySelectorAll("[data-settings-cat]")].map((a) => a.getAttribute("data-settings-cat")),
        ]),
      )
      assert.deepEqual(groups, [
        ["mine", ["profile", "general", "notify", "look", "myconn", "mydevices"]],
        ["workspace", ["workspace", "permissions", "items", "proposals", "tags", "models", "connections", "caps", "vault", "retention", "audit"]],
        ["hub", ["devices", "health", "plugins", "storage"]],
        ["end", ["about"]],
      ])

      // ⌘B inside Settings must NOT collapse it or flip cookie
      await page.keyboard.press("ControlOrMeta+b")
      assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "expanded")
      assert.match(await page.evaluate(() => document.cookie), /sidebar_state=false/)

      // Esc leaves back to #/items AND restores collapsed icon rail!
      await page.keyboard.press("Escape")
      await page.waitForFunction(() => location.hash === "#/items")
      await page.locator("[data-sidebar-nav]").waitFor()
      assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "collapsed", "collapsed rail restored after leaving Settings")

      // Re-enter via footer settings button and test Esc blocking inside input, dialog, and danger confirm
      await page.locator('[data-sidebar-footer-nav] [data-nav="settings"]').click()
      await page.locator('[data-settings-pane="general"]').waitFor()
      assert.match(await page.locator('[data-row="away"] [data-scope-hint="user"]').innerText(), /只影响你，按工作空间保存/)
      // B1 removed retired workspace `home` ("打开时进入") setting
      assert.equal(await page.locator('[data-select="home"]').count(), 0, "retired 打开时进入 stays removed")
      assert.equal(await page.locator("[data-general-shortcuts]").isVisible(), true, "desktop general shows shortcuts row")

      // Esc inside ShortcutsDialog closes dialog only, stays in Settings
      await page.locator("[data-general-shortcuts]").click()
      await page.locator("[data-shortcuts-dialog]").waitFor()
      await page.keyboard.press("Escape")
      await page.locator("[data-shortcuts-dialog]").waitFor({ state: "detached" })
      assert.ok((await page.evaluate(() => location.hash)).startsWith("#/settings"), "Esc closed dialog without leaving Settings")

      // Esc inside text input (workspace name) does NOT leave Settings
      await page.locator('[data-settings-cat="workspace"]').click()
      await page.locator('[data-settings-pane="workspace"]').waitFor()
      assert.equal(await page.locator("[data-permission-policy]").count(), 0, "审批策略 moved out of workspace (概况)")
      await page.locator("[data-ws-name]").click()
      await page.keyboard.type("X")
      await page.keyboard.press("Escape")
      assert.equal(await page.evaluate(() => location.hash), "#/settings/workspace", "Esc inside input stays in Settings")

      // Esc inside inline DangerRow confirm closes confirm only, stays in Settings
      await page.locator('[data-settings-cat="retention"]').click()
      await page.locator('[data-settings-pane="retention"]').waitFor()
      assert.equal(await page.locator("[data-keep-sess]").count(), 1)
      assert.equal(await page.locator("[data-keep-raw]").count(), 1)
      assert.equal(await page.locator("[data-keep-mail]").count(), 1)
      assert.equal(await page.locator("[data-retention-storage-link]").count(), 1)
      await page.locator("[data-danger-open-btn]").click()
      await page.locator("[data-danger-confirm]").waitFor()
      await page.keyboard.press("Escape")
      await page.locator("[data-danger-confirm]").waitFor({ state: "detached" })
      assert.equal(await page.evaluate(() => location.hash), "#/settings/retention", "Esc inside danger confirm stays in Settings")

      // Visit EVERY remaining category and verify real DOM
      await page.locator('[data-settings-cat="profile"]').click()
      await page.locator('[data-settings-pane="profile"] [data-profile-settings]').waitFor()
      assert.equal(await page.locator('[data-profile-value="call"]').innerText(), "林舟")
      assert.equal(await page.locator("[data-me-timezone]").count(), 1)

      await page.locator('[data-settings-cat="notify"]').click()
      await page.locator('[data-settings-pane="notify"] [data-personal-notifications]').waitFor()
      assert.equal(await page.locator("[data-tz-follow-link]").getAttribute("href"), "#/settings/profile?focus=timezone")
      // A3 Item #3: Notifications cross-link row pointing to 我的连接 › 消息
      const pullQuietCrosslink = page.locator("[data-notify-pull-quiet-link]")
      await pullQuietCrosslink.waitFor()
      const crosslinkText = await pullQuietCrosslink.innerText()
      assert.match(crosslinkText, /飞书自动拉取的安静时段，在 我的连接 › 消息/)
      assert.match(crosslinkText, /那是整个工作空间共用的另一项设置/)
      await pullQuietCrosslink.click()
      await page.waitForFunction(() => location.hash === "#/settings/myconn")
      await page.locator('[data-settings-pane="myconn"] [data-row="pull-quiet"]').waitFor()

      await page.locator('[data-settings-cat="look"]').click()
      await page.locator('[data-settings-pane="look"] [data-language-row]').waitFor()
      assert.match(await page.locator("[data-language-row]").innerText(), /界面语言/)
      await page.locator('[data-settings-pane="look"] [data-switch="reduce-motion"]').waitFor()
      assert.equal(await page.locator("[data-reduce-motion-owner-only]").count(), 0)
      assert.equal(await page.locator('[data-settings-pane="look"] [data-ask-steve]').count(), 0, "look pane must not render AskSteve after B3")
      // A3 Item #5: reduceMotion carries single device ScopeHint with no duplicated suffix in subline
      const motionRow = page.locator('[data-settings-pane="look"] [data-row="motion"]')
      assert.match(await motionRow.locator('[data-scope-hint="device"]').innerText(), /只影响这台设备/)
      assert.equal(((await motionRow.innerText()).match(/只影响这台设备/g) ?? []).length, 1, "reduceMotion mentions device scope once")
      if (shots) await page.screenshot({ path: `${shots}/settings-look-owner-desktop.png`, fullPage: true, animations: "disabled" })

      await page.locator('[data-settings-cat="myconn"]').click()
      await page.locator('[data-settings-pane="myconn"] [data-connections-scope="mine"]').waitFor()
      assert.equal(await page.locator('[data-connection-row="con_self_fs"]').count(), 1, "personal connection shown in 我的连接")
      assert.equal(await page.locator('[data-connection-row="con_bot_fs"]').count(), 0, "company bot excluded from 我的连接")
      // A3 Item #4: Feishu auto-fetch quiet hours editable by workspace owner right below Feishu row (aligned in both domain & account views)
      const quietRow = page.locator('[data-domain-section="im"] [data-row="pull-quiet"]')
      await quietRow.waitFor()
      const imOrderOk = await page.locator('[data-domain-section="im"]').evaluate((sec) => {
        const rows = [...sec.querySelectorAll('[role="listitem"]')]
        const connIdx = rows.findIndex((r) => r.getAttribute("data-connection-row") === "con_self_fs")
        const quietIdx = rows.findIndex((r) => r.getAttribute("data-row") === "pull-quiet")
        return connIdx >= 0 && quietIdx === connIdx + 1
      })
      assert.equal(imOrderOk, true, "pull-quiet sits immediately after Feishu IM connection row")
      const domainAlignDelta = await page.locator('[data-domain-section="im"]').evaluate((sec) => {
        const connTitle = sec.querySelector('[data-connection-row="con_self_fs"] [data-slot="item-title"]')
        const quietTitle = sec.querySelector('[data-row="pull-quiet"] [data-slot="item-title"]')
        if (!connTitle || !quietTitle) return 999
        return Math.abs(quietTitle.getBoundingClientRect().left - connTitle.getBoundingClientRect().left)
      })
      assert.ok(domainAlignDelta <= 2, `domain view pull-quiet aligns with connection name (delta=${domainAlignDelta}px)`)
      const quietSelect = page.locator('[data-select="settings-feishu-quiet"]')
      assert.equal(await quietSelect.isDisabled(), false)
      assert.match(await quietSelect.innerText(), /23:00 – 08:00/)
      assert.match(await quietRow.locator('[data-scope-hint="ws"]').innerText(), /整个工作空间共用 · 按工作空间主人的时区/)
      await quietSelect.click()
      await page.getByRole("option", { name: "22:00 – 09:00" }).click()
      await page.waitForFunction(() => document.querySelector('[data-select="settings-feishu-quiet"]')?.textContent?.includes("22:00 – 09:00"))
      assert.deepEqual(settingsPatches.at(-1), { quiet: "22:00 – 09:00" })

      // Must-fix #3: switching to 按账号 (account) view keeps Feishu quiet-hours row right under Feishu account, aligned & editable
      await page.locator('[data-connections-view-toggle] [data-view-opt="account"]').click()
      const acctQuietRow = page.locator('[data-account-list] [data-row="pull-quiet"]')
      await acctQuietRow.waitFor()
      const acctOrderOk = await page.locator('[data-account-list]').evaluate((sec) => {
        const rows = [...sec.querySelectorAll('[role="listitem"]')]
        const connIdx = rows.findIndex((r) => r.getAttribute("data-account-row") === "con_self_fs")
        const quietIdx = rows.findIndex((r) => r.getAttribute("data-row") === "pull-quiet")
        return connIdx >= 0 && quietIdx === connIdx + 1
      })
      assert.equal(acctOrderOk, true, "account view pull-quiet sits immediately after Feishu account row")
      const acctAlignDelta = await page.locator('[data-account-list]').evaluate((sec) => {
        const connTitle = sec.querySelector('[data-account-row="con_self_fs"] [data-slot="item-title"]')
        const quietTitle = sec.querySelector('[data-row="pull-quiet"] [data-slot="item-title"]')
        if (!connTitle || !quietTitle) return 999
        return Math.abs(quietTitle.getBoundingClientRect().left - connTitle.getBoundingClientRect().left)
      })
      assert.ok(acctAlignDelta <= 2, `account view pull-quiet aligns with account name (delta=${acctAlignDelta}px)`)
      const acctQuietSelect = acctQuietRow.locator('[data-select="settings-feishu-quiet"]')
      assert.equal(await acctQuietSelect.isDisabled(), false)
      await acctQuietSelect.click()
      await page.getByRole("option", { name: "关闭" }).click()
      await page.waitForFunction(() => document.querySelector('[data-account-list] [data-select="settings-feishu-quiet"]')?.textContent?.includes("关闭"))
      assert.deepEqual(settingsPatches.at(-1), { quiet: "off" })
      await page.locator('[data-connections-view-toggle] [data-view-opt="domain"]').click()

      await page.locator('[data-settings-cat="mydevices"]').click()
      await page.locator('[data-settings-pane="mydevices"] [data-my-devices-pane]').waitFor()
      await page.locator('[data-node-row="local"]').waitFor()
      await page.locator("[data-access-clients]").waitFor()
      await page.locator('[data-passkey="MacBook Pro Touch ID"]').waitFor()
      await page.locator("[data-access-tokens]").waitFor()
      // Open nested Node detail inside Settings frame
      await page.goto(base + "/#/settings/mydevices/nodes/node_mbp")
      await page.locator('[data-node-detail="node_mbp"]').waitFor()
      assert.equal(await page.locator("[data-settings-sidebar]").count(), 1)

      await page.locator('[data-settings-cat="permissions"]').click()
      await page.locator('[data-settings-pane="permissions"] [data-permission-policy]').waitFor()
      await page.locator("[data-delegated-approval]").waitFor()

      await page.locator('[data-settings-cat="items"]').click()
      await page.locator('[data-settings-pane="items"] [data-select="settings-no-executor"]').waitFor()
      {
        const collectControlStates = async () =>
          page.locator("[data-setting-key]").evaluateAll((els) =>
            els.map((el) => {
              const interactive = [...el.querySelectorAll("button[data-select], button[data-seg]")]
              return {
                key: el.getAttribute("data-setting-key"),
                attrEditable: el.getAttribute("data-setting-editable"),
                allDisabled: interactive.length > 0 && interactive.every((b) => b.disabled),
                anyEnabled: interactive.some((b) => !b.disabled),
                interactiveCount: interactive.length,
              }
            }),
          )
        const ownerSeen = new Map()
        for (const cat of ["general", "myconn", "items"]) {
          await page.locator(`[data-settings-cat="${cat}"]`).click()
          await page.locator(`[data-settings-pane="${cat}"] [data-setting-key]`).first().waitFor()
          for (const row of await collectControlStates()) ownerSeen.set(row.key, row)
        }
        const expectedSpecs = [
          ...WORKSPACE_SETTINGS_SCHEMA.general,
          ...WORKSPACE_SETTINGS_SCHEMA.myconn,
          ...WORKSPACE_SETTINGS_SCHEMA.items,
        ]
        assert.deepEqual(
          [...ownerSeen.keys()].sort(),
          expectedSpecs.map((s) => s.key).sort(),
          "owner DOM [data-setting-key] set matches schema categories",
        )
        for (const spec of expectedSpecs) {
          const row = ownerSeen.get(spec.key)
          const expected = settingEditAccess(spec.key, { wsOwner: true })
          assert.ok(row.interactiveCount > 0, `${spec.key} has interactive control`)
          assert.equal(row.attrEditable, String(expected.editable), `${spec.key} owner attrEditable`)
          assert.equal(!row.allDisabled && row.anyEnabled, expected.editable, `${spec.key} owner disabled matches schema`)
        }
      }

      await page.locator('[data-settings-cat="tags"]').click()
      await page.locator('[data-settings-pane="tags"] [data-tags-pane]').waitFor()

      await page.locator('[data-settings-cat="models"]').click()
      await page.locator('[data-settings-pane="models"] [data-models-settings]').waitFor()
      assert.match(await page.locator('[data-models-default] [data-scope-hint="hub"]').innerText(), /所有工作空间共用 · 只有 Hub 管理员能改/)
      assert.equal(await page.locator('[data-steve-model-control="settings"]').isDisabled(), false)
      await page.locator('[data-settings-pane="models"] [data-stats-settings] [data-stats-tz]').waitFor()
      await page.locator('[data-settings-pane="models"] [data-stats-tz-select]').waitFor()
      assert.equal(await page.locator('[data-settings-pane="models"] [data-stats-tz-source]').getAttribute("data-stats-tz-source"), "hub")
      assert.equal(await page.locator('[data-settings-pane="models"] [data-catalog-sync]').isDisabled(), false)
      assert.equal(await page.locator('[data-settings-pane="models"] [data-stats-rebuild]').isDisabled(), false)
      if (shots) {
        await page.locator('[data-settings-pane="models"] [data-stats-tz]').scrollIntoViewIfNeeded()
        await page.screenshot({ path: `${shots}/settings-models-tz-owner-desktop.png`, fullPage: true, animations: "disabled" })
      }

      await page.locator('[data-settings-cat="connections"]').click()
      await page.locator('[data-settings-pane="connections"] [data-connections-scope="shared"]').waitFor()
      assert.equal(await page.locator('[data-connection-row="con_bot_fs"]').count(), 1, "company bot shown in 连接与账号")
      assert.equal(await page.locator('[data-connection-row="con_self_fs"]').count(), 0, "personal connection excluded from 连接与账号")
      await page.locator('[data-gh-repos-embed] [data-gh-repo="example-org/billing-api"]').waitFor()
      await page.locator("[data-accounts-embed] [data-accounts-view-all]").waitFor()
      // MF-2: non-self contact and org parties use person/org avatars, never system CpuIcon
      assert.equal(
        await page.locator('[data-accounts-person="p_owner"] [data-actor-avatar]').getAttribute("data-actor-kind"),
        "person",
        "MF-2: self account row renders person avatar",
      )
      assert.equal(
        await page.locator('[data-accounts-person="pty_chenmin"] [data-actor-avatar]').getAttribute("data-actor-kind"),
        "person",
        "MF-2: non-self colleague pty_* renders person avatar, not system CPU",
      )
      assert.equal(await page.locator('[data-accounts-person="pty_chenmin"] svg.lucide-cpu').count(), 0, "MF-2: colleague has no CpuIcon")
      assert.equal(
        await page.locator('[data-accounts-person="pty_org"] [data-actor-avatar]').getAttribute("data-actor-kind"),
        "org",
        "MF-2: non-self org pty_* renders org avatar, not system CPU",
      )
      assert.equal(await page.locator('[data-accounts-person="pty_org"] svg.lucide-cpu').count(), 0, "MF-2: org has no CpuIcon")
      // Nested accounts & GitHub views stay inside Settings frame
      await page.locator("[data-accounts-view-all]").click()
      await page.waitForFunction(() => location.hash === "#/settings/connections/accounts")
      assert.equal(await page.locator("[data-settings-sidebar]").count(), 1)
      await page.goto(base + "/#/settings/connections/github")
      await page.locator('[data-gh-app="steve-ops"]').waitFor()
      assert.equal(await page.locator("[data-settings-sidebar]").count(), 1)

      await page.locator('[data-settings-cat="caps"]').click()
      await page.locator('[data-settings-pane="caps"] [data-caps-page="mcp"]').waitFor()

      await page.locator('[data-settings-cat="vault"]').click()
      await page.locator('[data-settings-pane="vault"] [data-vault-unified]').waitFor()
      await page.locator('[data-vault-row="生产库只读账号"]').waitFor()
      await page.locator("[data-vault-settings-pane] [data-rotate]").waitFor()
      assert.equal(await page.locator("[data-passkeys-section]").count(), 0, "passkeys live only in 我的设备, not duplicated in vault")
      await page.locator("[data-vault-passkeys-link]").waitFor()
      await page.locator('[data-vault-row="生产库只读账号"]').click()
      await page.waitForFunction(() => location.hash === "#/settings/vault/vi_1")
      assert.equal(await page.locator("[data-settings-sidebar]").count(), 1)

      await page.locator('[data-settings-cat="audit"]').click()
      await page.locator('[data-settings-pane="audit"]').waitFor()

      await page.locator('[data-settings-cat="devices"]').click()
      await page.locator('[data-settings-pane="devices"] [data-devices-hub]').waitFor()
      await page.locator("[data-hub-management]").waitFor()
      await page.locator("[data-hub-all-nodes-slot]").waitFor()
      await page.locator('[data-admin-nodes-table]').waitFor()
      const localAdminRow = page.locator('[data-admin-node="local"]')
      await localAdminRow.waitFor()
      assert.match(await localAdminRow.innerText(), /这台 Hub/)
      assert.equal(await localAdminRow.locator("[data-admin-node-pause]").count(), 0, "built-in Hub Node offers no admin pause")
      assert.equal(await localAdminRow.locator("[data-admin-node-resume]").count(), 0, "built-in Hub Node offers no admin resume")
      assert.equal(await localAdminRow.locator("[data-admin-node-revoke]").count(), 0, "built-in Hub Node cannot be revoked")
      await localAdminRow.locator("[data-admin-node-manage-local]").waitFor()

      const mbpRow = page.locator('[data-admin-node="node_mbp"]')
      assert.equal(await mbpRow.locator("[data-admin-node-version-behind]").count(), 0, "newer node than Hub is never version_behind")

      const takeoverRow = page.locator('[data-admin-node="node_takeover"]')
      await takeoverRow.locator('[data-admin-node-pause-reason="takeover_suspected"]').waitFor()
      await takeoverRow.locator('[data-admin-node-resume="node_takeover"]').click()
      const takeoverDialog = page.locator("[data-admin-node-resume-dialog]")
      await takeoverDialog.locator("[data-admin-node-takeover-warning]").waitFor()
      assert.match(await takeoverDialog.locator("[data-admin-node-takeover-warning]").innerText(), /steve-node rotate/)
      await page.keyboard.press("Escape")
      await takeoverDialog.waitFor({ state: "detached" })

      const offlineRow = page.locator('[data-admin-node="node_offline"]')
      assert.match(await offlineRow.innerText(), /未命名成员/)
      assert.equal((await offlineRow.innerText()).includes("usr_00000000000000b2"), false, "unnamed owner never exposes raw user ID")
      assert.match(await offlineRow.locator('[data-admin-node-offline-reason="protocol_mismatch"]').innerText(), /协议/)

      const memberAdminRow = page.locator('[data-admin-node="node_member"]')
      await memberAdminRow.waitFor()
      assert.match(await memberAdminRow.innerText(), /王磊/)
      assert.match(await memberAdminRow.innerText(), /在线/)
      assert.match(await memberAdminRow.locator("[data-admin-node-version-behind]").innerText(), /版本落后/)
      assert.equal(await page.locator('[data-admin-node="node_revoked"] button').count(), 0, "revoked node has no action buttons")
      // Pause teammate's computer via explicit confirmation dialog naming owner + computer + running count;
      // first attempt returns 409 reason `node.admin_state_conflict` which must render localized i18n text.
      await memberAdminRow.locator('[data-admin-node-pause="node_member"]').click()
      const pauseDialog = page.locator("[data-admin-node-pause-dialog]")
      await pauseDialog.waitFor()
      assert.match(await pauseDialog.innerText(), /王磊/)
      assert.match(await pauseDialog.innerText(), /王磊的 MacBook Pro/)
      assert.match(await pauseDialog.locator("[data-admin-node-pause-running]").innerText(), /2 个运行中的会话/)
      await pauseDialog.locator("[data-admin-node-pause-confirm]").click()
      const errLine = pauseDialog.locator("[data-admin-node-error]")
      await errLine.waitFor()
      const errText = await errLine.innerText()
      assert.match(errText, /不允许这项操作/)
      assert.equal(errText.includes("not possible"), false)
      await pauseDialog.locator("[data-admin-node-pause-confirm]").click()
      await pauseDialog.waitFor({ state: "detached" })
      assert.equal(await memberAdminRow.getAttribute("data-admin-node-state"), "paused")
      // Revoke teammate's computer via two-step confirmation dialog naming owner + consequences
      await memberAdminRow.locator('[data-admin-node-revoke="node_member"]').click()
      const revokeDialog = page.locator("[data-admin-node-revoke-dialog]")
      await revokeDialog.waitFor()
      assert.match(await revokeDialog.innerText(), /王磊/)
      assert.match(await revokeDialog.innerText(), /重新配对/)
      await revokeDialog.locator("[data-admin-node-revoke-confirm]").click()
      await revokeDialog.waitFor({ state: "detached" })
      assert.equal(await memberAdminRow.getAttribute("data-admin-node-state"), "revoked")
      assert.deepEqual(adminState.acts, [{ id: "node_member", action: "pause" }, { id: "node_member", action: "revoke" }])
      // Real-time `node` SSE event triggers admin table refetch
      const beforeReads = adminState.reads
      emitSse({ type: "node", id: "node_member", user: "usr_00000000000000b1" })
      for (let i = 0; i < 40 && adminState.reads === beforeReads; i++) await page.waitForTimeout(50)
      assert.ok(adminState.reads > beforeReads, "SSE node event must refresh admin nodes table")
      assert.equal(await page.locator("[data-devices-tabs]").count(), 0, "no legacy tab bar / clients tab on Hub devices")

      await page.locator('[data-settings-cat="health"]').click()
      await page.locator('[data-settings-pane="health"] [data-monitor-overview]').waitFor()

      await page.locator('[data-settings-cat="plugins"]').click()
      await page.locator('[data-settings-pane="plugins"]').waitFor()

      await page.locator('[data-settings-cat="storage"]').click()
      await page.locator('[data-settings-pane="storage"] [data-storage-pane]').waitFor()
      await page.locator("[data-hub-data]").waitFor()
      await page.locator("[data-workspace-disk]").waitFor()
      assert.match(await page.locator("[data-workspace-disk]").innerText(), /工作目录与磁盘/)

      await page.locator('[data-settings-cat="about"]').click()
      await page.locator('[data-settings-pane="about"] [data-version-info]').waitFor()
      await page.locator("[data-hub-health] [data-health-summary-row]").click()
      await page.waitForFunction(() => location.hash === "#/settings/health")

      // Unknown category never renders blank
      await page.goto(base + "/#/settings/no-such-page")
      await page.locator('[data-settings-fallback="unknown"]').waitFor()
      assert.match(await page.locator('[data-settings-fallback="unknown"]').innerText(), /no-such-page/)
      await page.locator("[data-settings-fallback-action]").click()
      await page.waitForFunction(() => location.hash === "#/settings/general")

      // ‹ 返回 returns to #/items
      await page.locator("[data-settings-back]").click()
      await page.waitForFunction(() => location.hash === "#/items")

      // Appendix D: Bot list 无人可接时 & Bot Steve model tab are read-only + "去设置 ›" links
      await page.goto(base + "/#/bots")
      await page.locator("[data-no-executor-policy] [data-no-executor-value]").waitFor()
      assert.equal(await page.locator('[data-select="no-executor-policy"]').count(), 0, "Bot list no longer renders duplicate noExecutor select")
      assert.equal(await page.locator("[data-no-executor-settings-link]").getAttribute("href"), "#/settings/items")

      await page.goto(base + "/#/bots/steve")
      await page.locator('[data-slot=tabs-trigger]:has-text("配置")').click()
      await page.locator('[data-bot-settings-tabs] [data-seg="model"]').click()
      await page.locator("[data-steve-model-readonly]").waitFor()
      assert.equal(await page.locator('[data-select="bot-harness"]').count(), 0, "Steve model tab has no duplicate harness editor")
      // MF-1: Hub admin can view & add fallback execution surfaces on main Bot without sending primary model fields
      assert.equal(await page.locator("[data-bot-fallbacks]").count(), 1, "MF-1: main Bot keeps FallbackSurfacesEditor")
      await page.locator("[data-bot-fallback-add]").click()
      await page.locator('[data-bot-fallback-row="0"]').waitFor()
      await page.locator("[data-save-bot]").click()
      await page.waitForFunction(() => !document.querySelector("[data-save-bot]"))
      const adminPatch = botPatches.findLast((x) => x.id === "steve")?.body
      assert.ok(adminPatch, "admin PATCH /api/bots/steve sent")
      assert.equal(adminPatch.fallback_surfaces?.length, 1, "admin saves added fallback surface")
      for (const k of ["harness", "model", "reasoning_effort"]) {
        assert.equal(k in adminPatch, false, `admin Steve save omits primary model field ${k}`)
      }
      await page.locator('[data-slot=tabs-trigger]:has-text("配置")').click()
      await page.locator('[data-bot-settings-tabs] [data-seg="model"]').click()
      await page.locator("[data-steve-model-link]").click()
      await page.waitForFunction(() => location.hash === "#/settings/models")

      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 2. Non-admin desktop: 16 categories (no `hub` group, no `audit`), visiting admin-only route renders clear forbidden notice
  {
    const { ctx, page, errors, botPatches, settingsPatches, adminState } = await openPage({ owner: false, width: 1512, hash: "/#/settings" })
    try {
      await page.locator("[data-settings-sidebar]").waitFor()
      // A3 Item #2: non-Hub-admin never sees About blue update dot even when update.owner === false is present
      assert.equal(await page.locator('[data-settings-sidebar] [data-settings-update-dot]').count(), 0, "member hides About update dot when update.owner=false")
      const ids = await page.locator("[data-settings-sidebar] [data-settings-cat]").evaluateAll((els) => els.map((e) => e.getAttribute("data-settings-cat")))
      assert.equal(ids.length, 17)
      for (const hidden of ["audit", "devices", "health", "plugins", "storage"]) {
        assert.equal(ids.includes(hidden), false, `non-admin must not see ${hidden}`)
      }
      await page.locator('[data-settings-pane="general"]').waitFor()
      assert.equal((await page.locator('[data-settings-frame="general"] header, [data-settings-pane="general"]').first().innerText()).includes("首次引导"), false, "non-admin general copy omits 首次引导")
      // A3 Item #5: awayH is editable per-member per-workspace
      const memberAway = page.locator('[data-row="away"] [data-select="away"]')
      assert.equal(await memberAway.isDisabled(), false)
      assert.match(await page.locator('[data-row="away"] [data-scope-hint="user"]').innerText(), /只影响你，按工作空间保存/)
      await memberAway.click()
      await page.getByRole("option", { name: "8 小时" }).click()
      await page.waitForFunction(() => document.querySelector('[data-select="away"]')?.textContent?.includes("8 小时"))
      assert.deepEqual(settingsPatches.at(-1), { awayH: "8" })

      // A3 Item #4: member sees disabled Feishu quiet hours + owner-only reason in 我的连接 › 消息 (domain + account views)
      await page.goto(base + "/#/settings/myconn")
      const memberQuietRow = page.locator('[data-domain-section="im"] [data-row="pull-quiet"]')
      await memberQuietRow.waitFor()
      assert.equal(await memberQuietRow.locator('[data-select="settings-feishu-quiet"]').isDisabled(), true)
      assert.match(await memberQuietRow.locator('[data-pull-quiet-owner-only]').innerText(), /整个工作空间共用 · 按工作空间主人的时区 · 只有工作空间主人能改/)
      await page.locator('[data-connections-view-toggle] [data-view-opt="account"]').click()
      const memberAcctQuietRow = page.locator('[data-account-list] [data-row="pull-quiet"]')
      await memberAcctQuietRow.waitFor()
      assert.equal(await memberAcctQuietRow.locator('[data-select="settings-feishu-quiet"]').isDisabled(), true)
      assert.match(await memberAcctQuietRow.locator('[data-pull-quiet-owner-only]').innerText(), /只有工作空间主人能改/)

      // A3 Item #1: items noExecutor shows disabled + owner-only reason
      await page.goto(base + "/#/settings/items")
      assert.equal(await page.locator('[data-select="settings-no-executor"]').isDisabled(), true)
      assert.match(await page.locator('[data-no-executor-owner-only]').innerText(), /只有工作空间主人能改/)
      {
        const collectControlStates = async () =>
          page.locator("[data-setting-key]").evaluateAll((els) =>
            els.map((el) => {
              const interactive = [...el.querySelectorAll("button[data-select], button[data-seg]")]
              return {
                key: el.getAttribute("data-setting-key"),
                attrEditable: el.getAttribute("data-setting-editable"),
                allDisabled: interactive.length > 0 && interactive.every((b) => b.disabled),
                anyDisabled: interactive.some((b) => b.disabled),
                interactiveCount: interactive.length,
              }
            }),
          )
        const memberSeen = new Map()
        for (const cat of ["general", "myconn", "items"]) {
          await page.goto(`${base}/#/settings/${cat}`)
          await page.locator(`[data-settings-pane="${cat}"] [data-setting-key]`).first().waitFor()
          for (const row of await collectControlStates()) memberSeen.set(row.key, row)
        }
        const expectedSpecs = [
          ...WORKSPACE_SETTINGS_SCHEMA.general,
          ...WORKSPACE_SETTINGS_SCHEMA.myconn,
          ...WORKSPACE_SETTINGS_SCHEMA.items,
        ]
        assert.deepEqual(
          [...memberSeen.keys()].sort(),
          expectedSpecs.map((s) => s.key).sort(),
          "member DOM [data-setting-key] set matches schema categories",
        )
        for (const spec of expectedSpecs) {
          const row = memberSeen.get(spec.key)
          const expected = settingEditAccess(spec.key, { wsOwner: false })
          assert.ok(row.interactiveCount > 0, `${spec.key} has interactive control`)
          assert.equal(row.attrEditable, String(expected.editable), `${spec.key} member attrEditable`)
          assert.equal(
            expected.editable ? !row.anyDisabled : row.allDisabled,
            true,
            `${spec.key} member disabled state matches schema editor`,
          )
        }
      }

      // A3 Item #1: retention clear memories shows disabled button + owner-only reason
      await page.goto(base + "/#/settings/retention")
      assert.equal(await page.locator('[data-danger="clear-mem"] [data-danger-open-btn]').count(), 1)
      assert.equal(await page.locator('[data-danger="clear-mem"] [data-danger-open-btn]').isDisabled(), true)
      assert.match(await page.locator('[data-clear-mem-owner-only]').innerText(), /只有工作空间主人能清除/)

      // A3 Item #1: about check button disabled + Hub admin reason
      await page.goto(base + "/#/settings/about")
      assert.equal(await page.locator('[data-upgrade-check]').isDisabled(), true)
      assert.match(await page.locator('[data-upgrade-check-owner-only]').innerText(), /只有 Hub 管理员能检查更新和升级/)
      await page.goto(base + "/#/settings/devices")
      await page.locator('[data-settings-fallback="forbidden"]').waitFor()
      assert.equal(adminState.reads, 0, "non-admin must not issue GET /api/admin/nodes")
      await page.goto(base + "/#/settings/audit")
      await page.locator('[data-settings-fallback="forbidden"]').waitFor()
      // MF-1: non-admin sees main Bot fallback surfaces read-only and saveAll omits all 4 model fields (no 403)
      await page.goto(base + "/#/bots/steve")
      await page.locator('[data-slot=tabs-trigger]:has-text("配置")').click()
      await page.locator('[data-bot-settings-tabs] [data-seg="model"]').click()
      await page.locator("[data-bot-fallbacks]").waitFor()
      await page.locator("[data-main-model-owner-only]").waitFor()
      assert.equal(await page.locator("[data-bot-fallback-add]").count(), 0, "non-admin cannot add main Bot fallback surfaces")
      await page.locator("[data-save-bot]").click()
      await page.waitForFunction(() => !document.querySelector("[data-save-bot]"))
      const memberPatch = botPatches.findLast((x) => x.id === "steve")?.body
      assert.ok(memberPatch, "member PATCH /api/bots/steve sent")
      for (const k of ["harness", "model", "reasoning_effort", "fallback_surfaces"]) {
        assert.equal(k in memberPatch, false, `non-admin Steve save must omit ${k} to avoid 403`)
      }
      // A3 Item #1: unified #/settings/vault shows disabled rotate & recover buttons + workspace-owner reasons when not workspace owner
      await page.goto(base + "/#/settings/vault")
      await page.locator('[data-settings-pane="vault"] [data-vault-unified]').waitFor()
      const recoverOwnerOnly = page.locator("[data-vault-recover-owner-only]")
      await recoverOwnerOnly.waitFor()
      assert.equal(await recoverOwnerOnly.getAttribute("role"), "listitem")
      assert.match(await recoverOwnerOnly.innerText(), /只有工作空间主人能轮换或恢复主密钥/)
      const rotateOwnerOnly = page.locator("[data-vault-rotate-owner-only]")
      await rotateOwnerOnly.waitFor()
      assert.match(await rotateOwnerOnly.innerText(), /只有工作空间主人能轮换或恢复主密钥/)
      assert.equal(await page.locator("[data-rotate]").count(), 1)
      assert.equal(await page.locator("[data-rotate]").isDisabled(), true, "non-owner sees disabled rotate button on unified vault page")
      assert.equal(await page.locator("[data-recover]").count(), 1)
      assert.equal(await page.locator("[data-recover]").isDisabled(), true, "non-owner sees disabled recover button on unified vault page")
      assert.equal(await page.locator("[data-recover-code]").count(), 0, "non-owner sees no recover input on unified vault page")
      // Initialized PasskeysSection stays ungated for personal passkeys on #/settings/mydevices
      await page.goto(base + "/#/settings/mydevices")
      await page.locator("[data-passkeys-section]").waitFor()
      const memberPasskey = page.locator('[data-passkeys-section] [data-passkey="MacBook Pro Touch ID"]')
      await memberPasskey.waitFor()
      assert.equal(await memberPasskey.locator("button").isDisabled(), false, "member can delete own passkey")
      assert.equal(await page.locator("[data-passkeys-section] [data-vault-owner-only]").count(), 0)
      // B3 + A2: non-admin member can toggle device-local reduceMotion on #/settings/look with 0 PATCH /api/settings,
      // and sees read-only workspace stats timezone + gated catalog/rebuild controls inside #/settings/models.
      await page.goto(base + "/#/settings/look")
      await page.locator('[data-settings-pane="look"] [data-switch="reduce-motion"]').waitFor()
      assert.equal(await page.locator("[data-reduce-motion-owner-only]").count(), 0)
      assert.equal(await page.locator('[data-settings-pane="look"] [data-ask-steve]').count(), 0)
      const beforeMotionPatches = settingsPatches.length
      await page.locator('[data-settings-pane="look"] [data-switch="reduce-motion"]').click()
      await page.waitForFunction(() => !document.documentElement.classList.contains("reduce-motion"))
      assert.deepEqual(JSON.parse(await page.evaluate(() => localStorage.getItem("steve-look"))), { reduceMotion: false })
      await page.locator('[data-settings-pane="look"] [data-switch="reduce-motion"]').click()
      await page.waitForFunction(() => document.documentElement.classList.contains("reduce-motion"))
      assert.deepEqual(JSON.parse(await page.evaluate(() => localStorage.getItem("steve-look"))), { reduceMotion: true })
      assert.equal(settingsPatches.length, beforeMotionPatches, "device-local reduceMotion never sends PATCH /api/settings")
      if (shots) await page.screenshot({ path: `${shots}/settings-look-member-desktop.png`, fullPage: true, animations: "disabled" })

      await page.goto(base + "/#/settings/models")
      const steveControl = page.locator('[data-steve-model-control="settings"]')
      await steveControl.waitFor()
      assert.equal(await steveControl.count(), 1, "non-Hub-admin sees disabled configure button")
      assert.equal(await steveControl.isDisabled(), true)
      assert.match((await steveControl.getAttribute("title")) ?? "", /只有 Hub 管理员能改/)
      await steveControl.click({ force: true })
      assert.equal(await page.locator('[data-steve-model-sheet]').count(), 0, "clicking disabled configure button never opens sheet")
      assert.match(await page.locator('[data-models-default] [data-scope-hint="hub"]').innerText(), /所有工作空间共用 · 只有 Hub 管理员能改/)
      await page.locator('[data-settings-pane="models"] [data-stats-tz-readonly="Asia/Shanghai"]').waitFor()
      assert.equal(await page.locator('[data-settings-pane="models"] [data-stats-tz-select]').count(), 0)
      assert.match(await page.locator('[data-settings-pane="models"] [data-stats-tz] [data-scope-hint="owner"]').first().innerText(), /只有工作空间主人能改/)
      assert.equal((await page.locator('[data-settings-pane="models"] [data-stats-tz]').innerText()).includes("工作空间所有者"), false)
      assert.equal(await page.locator('[data-settings-pane="models"] [data-catalog-sync]').count(), 1)
      assert.equal(await page.locator('[data-settings-pane="models"] [data-catalog-sync]').isDisabled(), true)
      assert.match(await page.locator('[data-settings-pane="models"] [data-catalog-sync-owner-only]').innerText(), /只有 Hub 管理员能手动同步/)
      assert.equal(await page.locator('[data-settings-pane="models"] [data-stats-rebuild]').count(), 1)
      assert.equal(await page.locator('[data-settings-pane="models"] [data-stats-rebuild]').isDisabled(), true)
      assert.match(await page.locator('[data-settings-pane="models"] [data-stats-rebuild-owner-only]').innerText(), /只有工作空间主人能用/)
      if (shots) {
        await page.locator('[data-settings-pane="models"] [data-stats-tz]').scrollIntoViewIfNeeded()
        await page.screenshot({ path: `${shots}/settings-models-tz-member-desktop.png`, fullPage: true, animations: "disabled" })
      }

      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 2b. Uninitialized vault on #/settings/mydevices: non-owner gets read-only owner-only hint (no click / no 去启用 / no chevron); workspace owner keeps 去启用 link
  {
    const { ctx, page, errors } = await openPage({ owner: false, width: 1512, hash: "/#/settings/mydevices", vaultInitialized: false })
    try {
      await page.locator("[data-passkeys-section]").waitFor()
      const ownerOnlyRow = page.locator("[data-passkeys-section] [data-vault-owner-only]")
      await ownerOnlyRow.waitFor()
      assert.equal(await ownerOnlyRow.getAttribute("role"), "listitem")
      assert.equal(await ownerOnlyRow.getAttribute("tabindex"), null, "owner-only hint row must not be focusable/clickable")
      const rowText = await ownerOnlyRow.innerText()
      assert.match(rowText, /保险箱还没有启用/)
      assert.match(rowText, /请联系工作空间主人启用保险箱/)
      assert.equal(rowText.includes("去启用"), false, "non-owner must not see 去启用 on #/settings/mydevices")
      assert.equal(await ownerOnlyRow.locator("svg").count(), 1, "only tile icon rendered, no chevron")
      await ownerOnlyRow.click()
      assert.equal(await page.evaluate(() => location.hash), "#/settings/mydevices", "clicking owner-only hint does not navigate")
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }
  {
    const { ctx, page, errors, vaultInitCalls } = await openPage({ owner: true, wsRole: "member", width: 1512, hash: "/#/settings/vault", vaultInitialized: false })
    try {
      const enableCard = page.locator("[data-enable-vault]")
      await enableCard.waitFor()
      const initBtn = enableCard.locator("[data-vault-init]")
      await initBtn.waitFor()
      assert.equal(await initBtn.isDisabled(), true, "non-workspace-owner sees disabled EnableVault button even when Hub admin")
      assert.match((await initBtn.getAttribute("title")) ?? "", /工作空间主人/)
      assert.match(await enableCard.locator("[data-vault-owner-only]").innerText(), /只有工作空间主人能启用保险箱/)
      await initBtn.click({ force: true })
      assert.deepEqual(vaultInitCalls, [], "disabled EnableVault never posts /api/vault/init")
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }
  {
    const { ctx, page, errors } = await openPage({ owner: false, wsRole: "owner", width: 1512, hash: "/#/settings/vault", vaultInitialized: false })
    try {
      const enableCard = page.locator("[data-enable-vault]")
      await enableCard.waitFor()
      const initBtn = enableCard.locator("[data-vault-init]")
      await initBtn.waitFor()
      assert.equal(await initBtn.isDisabled(), false, "workspace owner sees enabled EnableVault button even when not Hub admin")
      assert.equal(await enableCard.locator("[data-vault-owner-only]").count(), 0)
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }
  {
    const { ctx, page, errors } = await openPage({ owner: true, width: 1512, hash: "/#/settings/mydevices", vaultInitialized: false })
    try {
      const section = page.locator("[data-passkeys-section]")
      await section.waitFor()
      assert.equal(await section.locator("[data-vault-owner-only]").count(), 0)
      const enableRow = section.locator('[role="button"], [role="listitem"]').filter({ hasText: "去启用" }).first()
      await enableRow.waitFor()
      await enableRow.click()
      await page.waitForFunction(() => location.hash === "#/settings/vault")
      await page.locator("[data-vault-init]").waitFor()
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 2c. Cross-role split: workspace owner who is NOT Hub admin vs Hub admin who is NOT workspace owner
  {
    const { ctx, page, errors } = await openPage({ owner: false, wsRole: "owner", width: 1512, hash: "/#/settings/myconn" })
    try {
      await page.locator('[data-settings-sidebar]').waitFor()
      assert.equal(await page.locator('[data-settings-sidebar] [data-settings-update-dot]').count(), 0)
      assert.equal(await page.locator('[data-select="settings-feishu-quiet"]').isDisabled(), false, "workspace owner edits Feishu quiet hours")
      await page.goto(base + "/#/settings/items")
      assert.equal(await page.locator('[data-select="settings-no-executor"]').isDisabled(), false, "workspace owner edits noExecutor")
      await page.goto(base + "/#/settings/models")
      await page.locator('[data-settings-pane="models"] [data-stats-rebuild]').waitFor()
      assert.equal(await page.locator('[data-steve-model-control="settings"]').isDisabled(), true, "non-Hub-admin workspace owner cannot configure Steve model")
      assert.equal(await page.locator('[data-catalog-sync]').isDisabled(), true, "non-Hub-admin workspace owner cannot sync catalog")
      assert.equal(await page.locator('[data-stats-rebuild]').isDisabled(), false, "workspace owner can rebuild stats")
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }
  {
    const { ctx, page, errors } = await openPage({ owner: true, wsRole: "member", width: 1512, hash: "/#/settings/myconn" })
    try {
      await page.locator('[data-settings-sidebar]').waitFor()
      assert.equal(await page.locator('[data-settings-sidebar] [data-settings-update-dot]').count(), 1)
      assert.equal(await page.locator('[data-select="settings-feishu-quiet"]').isDisabled(), true, "Hub admin member cannot edit Feishu quiet hours")
      await page.goto(base + "/#/settings/items")
      assert.equal(await page.locator('[data-select="settings-no-executor"]').isDisabled(), true, "Hub admin member cannot edit noExecutor")
      await page.goto(base + "/#/settings/models")
      await page.locator('[data-settings-pane="models"] [data-stats-rebuild]').waitFor()
      assert.equal(await page.locator('[data-steve-model-control="settings"]').isDisabled(), false, "Hub admin can configure Steve model")
      assert.equal(await page.locator('[data-catalog-sync]').isDisabled(), false, "Hub admin can sync catalog")
      assert.equal(await page.locator('[data-stats-rebuild]').isDisabled(), true, "Hub admin member cannot rebuild stats")
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 2d. Empty personal connections still expose Feishu quiet hours standalone section in 我的连接 (and omit view toggle when 0 connections)
  {
    const { ctx, page, errors } = await openPage({ owner: true, wsRole: "owner", includePersonalConns: false, width: 1512, hash: "/#/settings/myconn" })
    try {
      await page.locator('[data-settings-pane="myconn"] [data-feishu-quiet-section] [data-row="pull-quiet"]').waitFor()
      assert.equal(await page.locator('[data-select="settings-feishu-quiet"]').isDisabled(), false)
      assert.equal(await page.locator('[data-connections-view-toggle]').count(), 0)
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 2e. Must-fix #5a: DevicesHub strictly gates the upgrade indicator on update.owner === true
  {
    const { ctx, page, errors } = await openPage({ owner: true, updateOwner: true, width: 1512, hash: "/#/settings/devices" })
    try {
      await page.locator("[data-hub-management]").waitFor()
      await page.locator("[data-hub-update]").waitFor()
      assert.match(await page.locator("[data-hub-update]").innerText(), /0\.4\.13/)
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }
  {
    const { ctx, page, errors } = await openPage({ owner: true, updateOwner: false, width: 1512, hash: "/#/settings/devices" })
    try {
      await page.locator("[data-hub-version]").waitFor()
      assert.equal(await page.locator("[data-hub-update]").count(), 0, "DevicesHub hides update indicator when update.owner=false")
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 3. Mobile 390px (light & dark): 3-group settings list, < 我的 back link, general hides keyboard shortcuts, 我的 › 权限 -> #/settings/permissions
  for (const scheme of ["light", "dark"]) {
    const { ctx, page, errors } = await openPage({ owner: true, width: 390, height: 844, scheme, hash: "/#/more" })
    try {
      await page.locator('[data-more-nav="settings/permissions"]').waitFor()
      if (scheme === "light") {
        const mineDot = page.locator("[data-mine] [data-mine-update-dot]")
        await page.goto(base + "/#/items")
        await mineDot.waitFor()
        assert.equal(await mineDot.evaluate((el) => el.classList.contains("bg-blue")), true, "mobile MineButton dot is blue")
        assert.equal(await mineDot.evaluate((el) => el.classList.contains("bg-attention")), false, "mobile MineButton dot is not orange")
        await page.goto(base + "/#/more")
      }
      await page.locator('[data-more-nav="settings/permissions"]').click()
      await page.waitForFunction(() => location.hash === "#/settings/permissions")
      await page.locator('[data-settings-pane="permissions"] [data-permission-policy]').waitFor()
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `permissions overflow 390 ${scheme}`)

      await page.goto(base + "/#/settings")
      await page.locator("[data-settings-mobile-index]").waitFor()
      const mobileAboutRow = page.locator('[data-settings-mobile-index] [data-settings-cat="about"]')
      assert.equal(await mobileAboutRow.locator("[data-settings-update-dot]").evaluate((el) => el.classList.contains("bg-blue")), true)
      assert.equal(await mobileAboutRow.locator("[data-settings-update-dot]").evaluate((el) => el.classList.contains("bg-attention")), false)
      assert.match(await mobileAboutRow.innerText(), /新版本 0\.4\.13 可升级/)
      assert.equal(await page.locator("[data-back]").getAttribute("href"), "#/more")
      const groupIds = await page.locator("[data-settings-mobile-index] [data-settings-group]").evaluateAll((els) => els.map((e) => e.getAttribute("data-settings-group")))
      assert.deepEqual(groupIds, ["mine", "workspace", "hub", "end"])
      const generalRowText = await page.locator('[data-settings-mobile-index] [data-settings-cat="general"]').innerText()
      assert.doesNotMatch(generalRowText, /快捷键/, "mobile general summary omits keyboard shortcuts")
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `settings index overflow 390 ${scheme}`)

      await page.locator('[data-settings-mobile-index] [data-settings-cat="general"]').click()
      await page.locator('[data-settings-pane="general"]').waitFor()
      assert.equal(await page.locator("[data-general-shortcuts]").isVisible(), false, "mobile general pane hides keyboard shortcuts")
      assert.equal(await page.locator('[data-select="home"]').count(), 0)
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `general overflow 390 ${scheme}`)

      if (scheme === "light") {
        await page.goto(base + "/#/settings/look")
        await page.locator('[data-settings-pane="look"] [data-switch="reduce-motion"]').waitFor()
        assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "look overflow 390 light")
        if (shots) await page.screenshot({ path: `${shots}/settings-look-mobile.png`, fullPage: true, animations: "disabled" })

        await page.goto(base + "/#/settings/models")
        await page.locator('[data-settings-pane="models"] [data-stats-tz]').waitFor()
        assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "models/stats overflow 390 light")
        // Must-fix #2: primary model card at 390px stacks action below wide text column instead of squishing text to ~150px
        const ownerCardLayout = await page.locator('[data-models-default]').evaluate((el) => {
          const hint = el.querySelector('[data-scope-hint="hub"]')
          const btn = el.querySelector('[data-steve-model-control="settings"]')
          const textCol = hint?.parentElement
          if (!hint || !btn || !textCol) return null
          return {
            textWidth: textCol.getBoundingClientRect().width,
            hintBottom: hint.getBoundingClientRect().bottom,
            btnTop: btn.getBoundingClientRect().top,
          }
        })
        assert.ok(ownerCardLayout && ownerCardLayout.textWidth >= 220, `owner 390 model card textWidth >= 220 (got ${ownerCardLayout?.textWidth})`)
        assert.ok(ownerCardLayout && ownerCardLayout.btnTop >= ownerCardLayout.hintBottom - 1, "owner 390 configure button wraps cleanly onto its own row")
        if (shots) {
          await page.locator('[data-settings-pane="models"] [data-stats-tz]').scrollIntoViewIfNeeded()
          await page.screenshot({ path: `${shots}/settings-models-tz-mobile.png`, fullPage: true, animations: "disabled" })
        }
      }

      await page.goto(base + "/#/settings/devices")
      await page.locator('[data-settings-pane="devices"] [data-admin-node-mobile="node_member"]').waitFor()
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `hub devices admin list overflow 390 ${scheme}`)

      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  // 3b. Mobile 390px non-Hub-admin hides update dot & version subtitle everywhere
  {
    const { ctx, page, errors } = await openPage({ owner: false, wsRole: "member", width: 390, height: 844, scheme: "light", hash: "/#/items" })
    try {
      await page.locator("[data-mine]").waitFor()
      assert.equal(await page.locator("[data-mine] [data-mine-update-dot]").count(), 0)
      await page.goto(base + "/#/settings")
      await page.locator("[data-settings-mobile-index]").waitFor()
      const mobileAbout = page.locator('[data-settings-mobile-index] [data-settings-cat="about"]')
      assert.equal(await mobileAbout.locator("[data-settings-update-dot]").count(), 0)
      const aboutText = await mobileAbout.innerText()
      assert.equal(aboutText.includes("0.4.13"), false)
      assert.match(aboutText, /版本、检查与升级/)
      // Must-fix #2: member 390px primary model card wraps configure button cleanly below wide text column
      await page.goto(base + "/#/settings/models")
      await page.locator('[data-models-default] [data-steve-model-control="settings"]').waitFor()
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "models member overflow 390 light")
      const memberCardLayout = await page.locator('[data-models-default]').evaluate((el) => {
        const hint = el.querySelector('[data-scope-hint="hub"]')
        const btn = el.querySelector('[data-steve-model-control="settings"]')
        const textCol = hint?.parentElement
        if (!hint || !btn || !textCol) return null
        return {
          textWidth: textCol.getBoundingClientRect().width,
          hintBottom: hint.getBoundingClientRect().bottom,
          btnTop: btn.getBoundingClientRect().top,
        }
      })
      assert.ok(memberCardLayout && memberCardLayout.textWidth >= 220, `member 390 model card textWidth >= 220 (got ${memberCardLayout?.textWidth})`)
      assert.ok(memberCardLayout && memberCardLayout.btnTop >= memberCardLayout.hintBottom - 1, "member 390 configure button wraps cleanly onto its own row")
      assert.deepEqual(errors, [])
    } finally {
      await ctx.close()
    }
  }

  console.log("settings-ia browser smoke: ok")
} finally {
  sseServer.close()
  await browser.close()
}
