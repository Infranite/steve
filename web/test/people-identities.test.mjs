import assert from "node:assert/strict"
import { test } from "node:test"
import {
  accountRowDisplay,
  classifyHandleKind,
  groupPersonIdentities,
  isOpaqueAccount,
  looksLikeOpaqueHandle,
  matchesRawHandle,
  proposalFromDisplay,
  readableAccountText,
} from "../src/people/identities.ts"

test("looksLikeOpaqueHandle detects provider and ext_ws machine identifiers without false positives", () => {
  for (const raw of [
    "",
    "on_57d81faa093cd4bd01372f0f4cb0c665",
    "ou_082e2586aa11",
    "cli_9a30915c503cd108",
    "lark-1:id:7308551234",
    "lark-conn-1:id:7308551234",
    "acme.prod:stable:u_7",
    "union:on_57d81faa093cd4bd",
    "tenant:1:uid:7308551234",
    "app:cli_a5f8b3c2:open:ou_082e2586aa11",
  ]) {
    assert.equal(looksLikeOpaqueHandle(raw), true, raw)
  }
  for (const readable of [
    "张明",
    "Morgan Smith",
    "lin.yuan@acme.example",
    "@linyuan",
    "+8613800138000",
    "•••• 4821",
    "ou_bob",
  ]) {
    assert.equal(looksLikeOpaqueHandle(readable), false, readable)
  }
})

test("groupPersonIdentities merges multiple Feishu plugin and native accounts into one readable row", () => {
  const accounts = [
    {
      id: "acc_native",
      system: { id: "feishu", name: "飞书", kind: "comm" },
      kind: "personal",
      handle: "on_57d81faa093cd4bd01372f0f4cb0c665",
      handle_opaque: true,
      handles: [
        { handle: "on_57d81faa093cd4bd01372f0f4cb0c665", opaque: true, connection_id: null },
        { handle: "ou_082e2586aa11", opaque: true, connection_id: "con_bot" },
      ],
      display_name: "on_57d81faa093cd4bd01372f0f4cb0c665",
      label: "张明",
      verified: true,
      source: "sync",
      source_label: "飞书通讯录",
      connection: null,
    },
    {
      id: "acc_openlark",
      system: { id: "feishu", name: "飞书", kind: "comm" },
      kind: "personal",
      handle: "lark-1:id:7308551234",
      handle_opaque: true,
      handles: [{ handle: "lark-1:id:7308551234", opaque: true, connection_id: null }],
      display_name: "张明",
      label: "张明",
      verified: true,
      source: "connect",
      source_label: "你接入",
      connection: {
        id: "con_openlark",
        status: "ok",
        caps: ["msg.receive", "msg.send_as_user"],
        last_sync: 100,
        adapter: "ext_ws",
        identity: "self",
        plugin_id: "openlark",
        tenant_name: "星火科技",
      },
    },
    {
      id: "acc_connector",
      system: { id: "feishu", name: "飞书", kind: "comm" },
      kind: "personal",
      handle: "lark-conn-1:id:7308551234",
      handle_opaque: true,
      handles: [{ handle: "lark-conn-1:id:7308551234", opaque: true, connection_id: null }],
      display_name: "张明",
      label: "张明",
      verified: true,
      source: "connect",
      source_label: "你接入",
      connection: {
        id: "con_connector",
        status: "ok",
        caps: ["cal.read"],
        last_sync: 100,
        adapter: "ext_ws",
        identity: "self",
        plugin_id: "openlark-connector",
        tenant_name: null,
      },
    },
    {
      id: "acc_mail_1",
      system: { id: "mail", name: "邮件", kind: "comm" },
      kind: "work_email",
      handle: "lin.yuan@acme.example",
      handle_opaque: false,
      display_name: "lin.yuan@acme.example",
      label: "lin.yuan@acme.example",
      verified: true,
      source: "me",
      source_label: "你填的",
      connection: null,
    },
    {
      id: "acc_mail_2",
      system: { id: "mail", name: "邮件", kind: "comm" },
      kind: "personal",
      handle: "work@acme.example",
      handle_opaque: false,
      display_name: "work@acme.example",
      label: "work@acme.example",
      verified: true,
      source: "me",
      source_label: "你填的",
      connection: null,
    },
  ]

  const grouped = groupPersonIdentities(accounts, "张明")
  assert.equal(grouped.length, 3, "three Feishu accounts merge into one row while distinct emails remain separate")

  const feishu = grouped[0]
  assert.equal(feishu.system.id, "feishu")
  assert.equal(feishu.opaque, true)
  assert.equal(feishu.primaryText, "张明 · 星火科技")
  assert.ok(feishu.primaryText.length <= 30)
  assert.equal(feishu.statusCode, "self_ok")
  assert.equal(feishu.primaryAccountId, "acc_openlark", "connected account takes precedence")
  assert.deepEqual(
    feishu.handles.map((h) => [h.handle, h.kind, h.sourceKind, h.pluginId]),
    [
      ["lark-1:id:7308551234", "service", "hosted", "openlark"],
      ["lark-conn-1:id:7308551234", "service", "hosted", "openlark-connector"],
      ["on_57d81faa093cd4bd01372f0f4cb0c665", "union", "bot_sync", null],
      ["ou_082e2586aa11", "open", "bot_sync", null],
    ],
  )

  assert.equal(grouped[1].opaque, false)
  assert.equal(grouped[1].primaryText, "lin.yuan@acme.example")
  assert.equal(grouped[2].opaque, false)
  assert.equal(grouped[2].primaryText, "work@acme.example")
})

test("groupPersonIdentities surfaces disconnected history, degraded status, and nameless opaque fallbacks", () => {
  const disconnected = groupPersonIdentities([
    {
      id: "acc_old",
      system: { id: "feishu", name: "飞书", kind: "comm" },
      handle: "lark-1:id:7308551234",
      handle_opaque: true,
      display_name: "lark-1:id:7308551234",
      source: "connect",
      source_label: "你接入",
      connection: null,
    },
  ], "lark-1:id:7308551234")
  assert.equal(disconnected[0].statusCode, "disconnected")
  assert.equal(disconnected[0].primaryText, "", "never leaks raw opaque ID when both account and party are nameless")

  const degraded = groupPersonIdentities([
    {
      id: "acc_ok",
      system: { id: "feishu", name: "飞书", kind: "comm" },
      handle: "lark-1:id:1",
      handle_opaque: true,
      display_name: "张明",
      connection: { id: "c1", status: "ok", adapter: "ext_ws", identity: "self" },
    },
    {
      id: "acc_err",
      system: { id: "feishu", name: "飞书", kind: "comm" },
      handle: "lark-conn-1:id:1",
      handle_opaque: true,
      display_name: "张明",
      connection: { id: "c2", status: "reauth", adapter: "ext_ws", identity: "self" },
    },
  ], "张明")
  assert.equal(degraded[0].statusCode, "self_reauth", "degraded status overrides ok across merged connections")
})

test("isOpaqueAccount, classifyHandleKind, and readableAccountText handle bank cards and minimal fixtures", () => {
  assert.equal(isOpaqueAccount({ id: "m1", system: { id: "mail", name: "Email" }, handle: "a@b.test" }), false)
  assert.equal(isOpaqueAccount({ id: "f1", system: { id: "feishu", name: "飞书" }, handle: "on_abcdef123456" }), true)
  assert.equal(classifyHandleKind("tenant:1:uid:999"), "tenant")
  assert.equal(classifyHandleKind("app:cli_123456:open:ou_123456"), "open")
  assert.equal(classifyHandleKind("cli_9a30915c503cd108"), "app")
  assert.equal(
    readableAccountText({
      id: "card1",
      system: { id: "bank", name: "银行卡" },
      kind: "bank_card",
      handle: "•••• 4821",
      display_name: "招商银行信用卡",
    }),
    "招商银行信用卡 · •••• 4821",
  )
})

test("matchesRawHandle and looksLikeOpaqueHandle match Rust enrich rules and block raw tails and secondary handles", () => {
  // Exact alignment with Rust enrich::is_qualified_platform_id
  assert.equal(looksLikeOpaqueHandle("tenant::uid:123"), false)
  assert.equal(looksLikeOpaqueHandle("app::open:ou_123456"), false)
  assert.equal(looksLikeOpaqueHandle("tenant:t1:uid:123"), true)
  assert.equal(looksLikeOpaqueHandle("app:cli_123456:open:ou_123456"), true)

  assert.equal(matchesRawHandle("7308551234", ["lark-1:id:7308551234"]), true)
  assert.equal(matchesRawHandle("u0123abcd", ["U0123ABCD"]), true)
  assert.equal(matchesRawHandle("cli_b81", ["on_57d81faa093cd4bd", "cli_b81"]), true)
  assert.equal(matchesRawHandle("张明", ["lark-1:id:7308551234"]), false)

  // readableAccountText must never leak :value tail, raw non-prefixed ID, or secondary handle
  assert.equal(
    readableAccountText(
      {
        id: "acc_tail",
        system: { id: "feishu", name: "飞书" },
        handle: "lark-1:id:7308551234",
        handle_opaque: true,
        display_name: "7308551234",
        label: "7308551234",
      },
      "7308551234",
    ),
    "",
  )
  assert.equal(
    readableAccountText(
      {
        id: "acc_short",
        system: { id: "feishu", name: "飞书" },
        handle: "on_57d81faa093cd4bd",
        handle_opaque: true,
        handles: [
          { handle: "on_57d81faa093cd4bd", opaque: true },
          { handle: "cli_b81", opaque: true },
        ],
        display_name: "cli_b81",
      },
      "cli_b81",
    ),
    "",
  )

  // Cross-account fallback party name ("U0123ABCD") must not leak into sibling opaque platform row
  const grouped = groupPersonIdentities(
    [
      {
        id: "acc_slack",
        system: { id: "slack", name: "Slack" },
        handle: "U0123ABCD",
        handle_opaque: true,
        display_name: "",
      },
      {
        id: "acc_feishu",
        system: { id: "feishu", name: "飞书" },
        handle: "lark-1:id:7308551234",
        handle_opaque: true,
        display_name: "7308551234",
      },
    ],
    "U0123ABCD",
  )
  assert.equal(grouped[0].primaryText, "")
  assert.equal(grouped[1].primaryText, "")
})

test("accountRowDisplay preserves user-edited display_name on non-opaque accounts and avoids bank card duplicate subtitles", () => {
  assert.deepEqual(
    accountRowDisplay(
      {
        id: "aws1",
        system: { id: "aws", name: "AWS" },
        handle: "123456789012",
        handle_opaque: false,
        display_name: "AWS 主账号",
        label: "AWS 主账号",
      },
      "张明",
    ),
    { title: "AWS 主账号", subtitleHandle: "123456789012" },
  )

  assert.deepEqual(
    accountRowDisplay(
      {
        id: "card1",
        system: { id: "bank", name: "银行卡" },
        kind: "bank_card",
        handle: "•••• 4821",
        handle_opaque: false,
        display_name: "招商银行信用卡",
      },
      "张明",
    ),
    { title: "招商银行信用卡", subtitleHandle: "•••• 4821" },
  )

  assert.deepEqual(
    accountRowDisplay({
      id: "card2",
      system: { id: "bank", name: "银行卡" },
      kind: "bank_card",
      handle: "•••• 4821",
      handle_opaque: false,
      display_name: "招商银行 · •••• 4821",
    }),
    { title: "招商银行 · •••• 4821", subtitleHandle: null },
  )

  assert.deepEqual(
    accountRowDisplay({
      id: "mail1",
      system: { id: "mail", name: "邮件" },
      handle: "lin.yuan@acme.example",
      handle_opaque: false,
      display_name: "lin.yuan@acme.example",
    }),
    { title: "lin.yuan@acme.example", subtitleHandle: null },
  )

  assert.deepEqual(
    accountRowDisplay(
      {
        id: "lark1",
        system: { id: "feishu", name: "飞书" },
        handle: "lark-1:id:7308551234",
        handle_opaque: true,
        display_name: "7308551234",
      },
      "7308551234",
    ),
    { title: "", subtitleHandle: null },
  )
})

test("proposalFromDisplay never leaks opaque tails, raw Slack IDs, or short handles", () => {
  assert.deepEqual(
    proposalFromDisplay({
      from: { name: "7308551234" },
      account: { handle: "lark-1:id:7308551234", opaque: true, system_name: "飞书" },
    }),
    { text: "", mono: false, nameless: true },
  )
  assert.deepEqual(
    proposalFromDisplay({
      from: { name: "U0123ABCD" },
      account: { handle: "U0123ABCD", opaque: true, system_name: "Slack" },
    }),
    { text: "", mono: false, nameless: true },
  )
  assert.deepEqual(
    proposalFromDisplay({
      from: { name: "cli_b81" },
      from_nameless: true,
      from_label: "未知飞书用户",
      account: { handle: "on_57d81faa093cd4bd", opaque: true, system_name: "飞书" },
    }),
    { text: "未知飞书用户", mono: false, nameless: true },
  )
  assert.deepEqual(
    proposalFromDisplay({
      from: { name: "alice@acme.example" },
      from_nameless: true,
      from_label: "未知邮件用户",
      account: { handle: "alice@acme.example", opaque: false, system_name: "邮件" },
    }),
    { text: "alice@acme.example", mono: true, nameless: true },
  )
})
