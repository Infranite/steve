import assert from "node:assert/strict"
import { test } from "node:test"
import { isAttachmentPlaceholder, isRenderedMedia } from "../src/channels/attachment-placeholder.ts"
import { answersOf, canStopHandling, conversationPreview, deriveOlderPagingState, handlingDetail, handlingTone, handlingWorthSaying, hasSkipBasis, hasSkipDetails, IM_RUN_GAP_MS, imAuthor, imMine, imTimeline, isInterceptionSkip, isSystemNoticeRecord, mergeLiveRecordReload, mergeNewerRecords, mergeOlderRecords, outStatusText, pendingStatusLabel, pendingUndoSeconds, RECORD_REMOTE_AUTO_EMPTY_MAX, RECORD_SCROLL_TOP_LOAD_PX, shouldAutoLoadOlder, shouldStayPinnedBottom, shownUpTo, skipConnectionHref, skipReasonLabel, UNDO_TICK_MS, unsupportedCategoryLabel, workingHandlingLabel } from "../src/thread/channel-record.ts"

const rec = (id, created, direction = "in", turn = null, handling) => ({ id, created, direction, turn, handling })
const msg = (id, created) => ({ id, created })

test("how far you have read is the newest message shown", () => {
  assert.equal(shownUpTo([msg("a", 5), { id: "b" }], [rec("c", 9)]), 9)
  assert.equal(shownUpTo([], []), 0)
})

test("a failure says why; a skip what it was recorded with; an answer nothing more", () => {
  const h = (state, more = {}) => ({ state, label: "", reason: "", error: null, ...more })
  assert.equal(handlingDetail(h("failed", { error: "飞书暂时不可用", reason: "规则" })), "飞书暂时不可用")
  assert.equal(handlingDetail(h("failed", { reason: "起草器：超时" })), "超时")
  assert.equal(handlingDetail(h("skipped", { label: "不需要回复", reason: "起草器：只是寒暄" })), "不需要回复 · 只是寒暄")
  assert.equal(handlingDetail(h("answered", { label: "已回复" })), "")
})


test("blocked and unconfirmed sends keep their persisted reason", () => {
  const h = { label: "generated", reason: "", error: "target_forbidden" }
  assert.equal(handlingDetail({ ...h, state: "blocked" }), "target_forbidden")
  assert.equal(handlingDetail({ ...h, state: "unknown" }), "target_forbidden")
})

/* ── the IM layout of a channel conversation (#706) ── */
const ME = "ct_me"
const DAY = Date.UTC(2026, 10, 20, 2)
const im = (id, created, sender, extra = {}) => ({ id, created, direction: "in", on_behalf: "none", persona_id: null, text: "hi", attachments: [], purged: null, sender: { name: sender, party_id: sender === "me" ? ME : "ct_" + sender }, ...extra })

test("yours on the right: what you wrote and what Steve sent as you; a bot's message is someone else's", () => {
  assert.equal(imMine(im("a", DAY, "me"), ME), true)
  assert.equal(imMine(im("b", DAY, "ann"), ME), false)
  assert.equal(imMine({ direction: "out", on_behalf: "proxy", sender: { name: "李", party_id: null } }, ME), true)
  assert.equal(imMine({ direction: "out", on_behalf: "persona", sender: { name: "值班助手", party_id: null } }, ME), false)
  assert.equal(imMine(im("c", DAY, "me"), null), false, "without knowing who you are nothing is yours")
})

test("imAuthor and imTimeline classify live, persona, proxy, and incoming records per Hub semantics", () => {
  const live = { id: "r_live", created: DAY, direction: "out", on_behalf: "none", persona_id: null, text: "live", attachments: [], purged: null, sender: { name: "值班小运", party_id: null } }
  const persona = { id: "r_persona", created: DAY + 60_000, direction: "out", on_behalf: "persona", persona_id: "per_0123456789abcdef", text: "drafted", attachments: [], purged: null, sender: { name: "值班小运", party_id: null } }
  const proxy = { id: "r_proxy", created: DAY + 120_000, direction: "out", on_behalf: "proxy", persona_id: null, status: "sent", text: "proxied", attachments: [], purged: null, sender: { name: "你", party_id: null } }
  const incomingOther = im("r_in_other", DAY + 180_000, "ann")
  const incomingMe = im("r_in_me", DAY + 240_000, "me")

  assert.equal(imAuthor(live, ME), "steve")
  assert.equal(imAuthor(persona, ME), "steve")
  assert.equal(imAuthor(proxy, ME), "me")
  assert.equal(imAuthor(incomingOther, ME), "other")
  assert.equal(imAuthor(incomingMe, ME), "me")

  const items = imTimeline([live, persona, proxy, incomingOther, incomingMe], ME).filter((x) => x.k === "msg")
  assert.deepEqual(
    items.map((x) => ({ id: x.r.id, author: x.author, mine: x.mine, head: x.head, asYou: x.asYou })),
    [
      { id: "r_live", author: "steve", mine: false, head: true, asYou: false },
      { id: "r_persona", author: "steve", mine: false, head: false, asYou: false },
      { id: "r_proxy", author: "me", mine: true, head: true, asYou: true },
      { id: "r_in_other", author: "other", mine: false, head: true, asYou: false },
      { id: "r_in_me", author: "me", mine: true, head: true, asYou: false },
    ],
  )
})

test("a run of one sender has one head; a new sender, a pause or a new day starts another", () => {
  const items = imTimeline([
    im("1", DAY, "ann"), im("2", DAY + 60_000, "ann"), im("3", DAY + 120_000, "me"),
    im("4", DAY + 120_000 + IM_RUN_GAP_MS + 1, "me"), im("5", DAY + 86_400_000, "me"),
  ], ME)
  assert.deepEqual(items.map((x) => x.k === "msg" ? `${x.r.id}:${x.mine ? "me" : "them"}:${x.head ? "head" : "-"}` : x.k),
    ["day", "1:them:head", "2:them:-", "3:me:head", "4:me:head", "day", "5:me:head"])
})

test("messages whose text is gone fold into one line, between the runs around them", () => {
  const gone = (id, at, who) => im(id, at, who, { text: null, purged: DAY })
  const items = imTimeline([im("1", DAY, "ann"), gone("2", DAY + 1, "ann"), gone("3", DAY + 2, "me"), gone("4", DAY + 3, "bob"), im("5", DAY + 4, "ann")], ME)
  assert.deepEqual(items.map((x) => x.k === "purged" ? `purged:${x.count}` : x.k === "msg" ? `${x.r.id}:${x.head ? "head" : "-"}` : x.k), ["day", "1:head", "purged:3", "5:head"])
  // an attachment without text is a message, not a gap
  assert.equal(imTimeline([im("6", DAY, "ann", { text: null, attachments: [{ type: "image" }] })], ME)[1].k, "msg")
})

test("only what changes something for you is said under a message", () => {
  for (const s of ["drafted", "blocked", "unknown", "local", "waiting", "item", "working", "failed"]) assert.equal(handlingWorthSaying(s), true, s)
  for (const s of ["answered", "recorded", "skipped", "decided", "recalled", "none", undefined]) assert.equal(handlingWorthSaying(s), false, String(s))
  // you called Steve and it let the message pass: on your own message that is news, on someone else's it is not
  assert.equal(handlingWorthSaying("skipped", true), true)
  for (const s of ["answered", "recorded", "decided", "none", undefined]) assert.equal(handlingWorthSaying(s, true), false, String(s))
})

test("a proxy reply is marked as sent as you only after it was actually sent (#717 #9)", () => {
  const items = imTimeline([
    im("d1", DAY, "me", { direction: "out", on_behalf: "proxy", status: "draft", out: { status: "draft", decision: "dc1", error: null } }),
    im("b1", DAY + 1000, "me", { direction: "out", on_behalf: "proxy", status: "sent", out: { status: "blocked", decision: "dc2", error: "refused" } }),
    im("f1", DAY + 2000, "me", { direction: "out", on_behalf: "proxy", status: "failed", out: { status: "failed", decision: "dc3", error: "err" } }),
    im("s1", DAY + 3000, "me", { direction: "out", on_behalf: "proxy", status: "sent", out: { status: "sent", decision: null, error: null } }),
    im("s2", DAY + 4000, "me", { direction: "out", on_behalf: "proxy", status: "sent" }),
  ], ME)
  const asYou = Object.fromEntries(items.filter((x) => x.k === "msg").map((x) => [x.r.id, x.asYou]))
  assert.deepEqual(asYou, { d1: false, b1: false, f1: false, s1: true, s2: true })
})

test("skip reason omits internal drafter prefix and avoids repeating identical text (#717 minor)", () => {
  const h = (state, more = {}) => ({ state, label: "", reason: "", error: null, ...more })
  assert.equal(handlingDetail(h("skipped", { label: "不需要回复：没有明确的请求", reason: "起草器：没有明确的请求" })), "不需要回复：没有明确的请求")
  assert.equal(handlingDetail(h("skipped", { label: "不需要回复", reason: "起草器：只是寒暄" })), "不需要回复 · 只是寒暄")
})

test("only allowlisted attachment placeholders paired with a rendered attachment are hidden (#717 #3)", () => {
  const img = [{ type: "image" }]
  const file = [{ type: "file", kind: "file" }]
  const audio = [{ type: "file", kind: "audio" }]
  const video = [{ type: "file", kind: "video" }]
  const sticker = [{ type: "file", kind: "sticker" }]
  assert.equal(isAttachmentPlaceholder("[image]", img), true)
  assert.equal(isAttachmentPlaceholder("[图片]", img), true)
  assert.equal(isAttachmentPlaceholder("[file]", file), true)
  assert.equal(isAttachmentPlaceholder("[文件]", file), true)
  assert.equal(isAttachmentPlaceholder("[audio]", audio), true)
  assert.equal(isAttachmentPlaceholder("[语音]", audio), true)
  assert.equal(isAttachmentPlaceholder("[video]", video), true)
  assert.equal(isAttachmentPlaceholder("[视频]", video), true)
  assert.equal(isAttachmentPlaceholder("[表情包]", sticker), true)
  // unrendered plugin media types or non-placeholder words must stay visible
  assert.equal(isRenderedMedia({ type: "video" }), false)
  assert.equal(isAttachmentPlaceholder("[video]", []), false)
  assert.equal(isAttachmentPlaceholder("[语音]", []), false)
  assert.equal(isAttachmentPlaceholder("[OK]", img), false)
  assert.equal(isAttachmentPlaceholder("[TODO]", file), false)
  assert.equal(isAttachmentPlaceholder("[image]", file), false)
  assert.equal(isAttachmentPlaceholder("[file]", img), false)
})

test("answersOf attributes interleaved turns by origin instead of adjacent position (#717 #7)", () => {
  const msgs = [
    { id: "t1", k: "me" },
    { id: "t2", k: "me" },
    { id: "a1", k: "steve", origin: "t1", steps: { tools: [] } },
    { id: "a2", k: "steve", origin: "t2", steps: { tools: [] } },
  ]
  const recs = [rec("r1", 10, "in", "t1"), rec("r2", 20, "in", "t2")]
  const map = answersOf(msgs, recs)
  assert.equal(map.get("r1")?.id, "a1")
  assert.equal(map.get("r2")?.id, "a2")

  // when the first answer arrived while the second question is still unanswered, r2 must not show a1
  const partial = answersOf(msgs.slice(0, 3), recs)
  assert.equal(partial.get("r1")?.id, "a1")
  assert.equal(partial.has("r2"), false)

  // rerun replaces earlier answer for the same origin
  const rerun = answersOf([...msgs, { id: "a1_retry", k: "steve", origin: "t1", steps: { tools: [] } }], recs)
  assert.equal(rerun.get("r1")?.id, "a1_retry")
})

test("outStatusText avoids duplicating the failure label when detail already contains it (#717 #8)", () => {
  assert.equal(outStatusText("没有发出去", "发到「运维群」的消息没有发出去：飞书暂时不可用"), "发到「运维群」的消息没有发出去：飞书暂时不可用")
  assert.equal(outStatusText("没有发出去", "飞书暂时不可用"), "没有发出去 · 飞书暂时不可用")
  assert.equal(outStatusText("没有发出去", null), "没有发出去")
})

test("typed skip details render localized interception headlines without leaking stale labels", () => {
  const disclosureSkip = {
    code: "disclosure_nothing_left",
    stage: "disclosure",
    audience_summary: "「测试群」的 0 位成员",
    audience_member_count: 0,
    flagged_spans: [{ text: "内部代号", reason: "超出受众可见范围" }],
    draft_text: "包含内部代号的草稿",
    actions: ["draft_for_approval", "inspect_space"],
    source_message_id: "cm_1",
  }
  assert.equal(isInterceptionSkip(disclosureSkip), true)
  assert.equal(hasSkipDetails(disclosureSkip), true)
  assert.equal(handlingTone("skipped", disclosureSkip), "warning")
  assert.equal(handlingWorthSaying("skipped", false, disclosureSkip), true, "interceptions always surface even on others' messages")
  assert.equal(
    handlingDetail({ state: "skipped", label: "你的指令，交给对话回答", reason: "", error: null, skip: disclosureSkip }),
    skipReasonLabel("disclosure_nothing_left"),
  )

  const writeBlocked = {
    code: "write_blocked",
    stage: "write_policy",
    summary: "当前群只读",
    actions: ["inspect_space", "view_connection"],
  }
  assert.equal(isInterceptionSkip(writeBlocked), true)
  assert.equal(handlingTone("skipped", writeBlocked), "warning")
  assert.equal(
    handlingDetail({ state: "skipped", label: "", reason: "", error: null, skip: writeBlocked }),
    `${skipReasonLabel("write_blocked")} · 当前群只读`,
  )

  const composerSkip = { code: "composer_skip", stage: "eligibility", summary: "只是寒暄" }
  assert.equal(isInterceptionSkip(composerSkip), false)
  assert.equal(handlingTone("skipped", composerSkip), "neutral")
  assert.equal(handlingWorthSaying("skipped", false, composerSkip), false, "ordinary composer skip on others stays quiet")
  assert.equal(handlingWorthSaying("skipped", true, composerSkip), true, "composer skip on owner message still shows")
  assert.equal(
    handlingDetail({ state: "skipped", label: "不需要回复", reason: "起草器：只是寒暄", error: null, skip: composerSkip }),
    "不需要回复 · 只是寒暄",
  )

  // hasSkipBasis prevents rendering an empty basis block when only actions or draft_text are present
  const actionsOnly = { code: "write_blocked", stage: "write_policy", actions: ["inspect_space", "view_connection"] }
  assert.equal(hasSkipDetails(actionsOnly), true)
  assert.equal(hasSkipBasis(actionsOnly), false)
  const draftOnly = { code: "disclosure_nothing_left", stage: "disclosure", draft_text: "草稿" }
  assert.equal(hasSkipDetails(draftOnly), true)
  assert.equal(hasSkipBasis(draftOnly), false)
  assert.equal(hasSkipBasis(disclosureSkip), true)
  assert.equal(hasSkipBasis(writeBlocked), true)

  // view_connection always navigates to a valid channels route, never #/settings/channels
  assert.equal(skipConnectionHref("con_bot"), "#/channels/acc/con_bot")
  assert.equal(skipConnectionHref("con/a b"), "#/channels/acc/con%2Fa%20b")
  assert.equal(skipConnectionHref(null), "#/channels")
  assert.equal(skipConnectionHref(""), "#/channels")
})

test("canStopHandling allows stopping active channel work but excludes checking, outbox-pending and main-thread turns", () => {
  assert.equal(canStopHandling({ state: "working" }), true)
  assert.equal(canStopHandling({ state: "working", out_status: null, main_turn: null }), true)
  assert.equal(canStopHandling({ state: "working", out_status: "checking" }), false)
  assert.equal(canStopHandling({ state: "working", out_status: "pending" }), false)
  assert.equal(canStopHandling({ state: "working", main_turn: "m_main_1" }), false)
  for (const state of ["answered", "drafted", "blocked", "unknown", "recalled", "local", "waiting", "item", "failed", "skipped", "decided", "recorded", "none"]) {
    assert.equal(canStopHandling({ state }), false, state)
  }
  assert.equal(canStopHandling(null), false)
  assert.equal(canStopHandling(undefined), false)
})

test("structured checking and pending send_at drive status and undo countdown labels", () => {
  const now = 1_700_000_000_000
  assert.equal(pendingUndoSeconds(null, now), 0)
  assert.equal(pendingUndoSeconds(undefined, now), 0)
  assert.equal(pendingUndoSeconds(Number.NaN, now), 0)
  assert.equal(pendingUndoSeconds(now, now), 0)
  assert.equal(pendingUndoSeconds(now - 500, now), 0)
  assert.equal(pendingUndoSeconds(now + 9_100, now), 10)
  assert.equal(pendingUndoSeconds(now + 10 * UNDO_TICK_MS, now), 10)

  assert.equal(pendingStatusLabel(now + 10 * UNDO_TICK_MS, now), "待发送 · 10 秒内可撤回")
  assert.equal(pendingStatusLabel(now, now), "正在发出")
  assert.equal(pendingStatusLabel(null, now), "正在发出")

  assert.equal(workingHandlingLabel({ out_status: "checking" }, now), "检查中")
  assert.equal(workingHandlingLabel({ out_status: "pending", out_send_at: now + 4_200 }, now), "待发送 · 5 秒内可撤回")
  assert.equal(workingHandlingLabel({ out_status: "pending", out_send_at: null }, now), "正在发出")
  assert.equal(workingHandlingLabel({ out_status: null }, now), "处理中")
})

test("system_notice renders as a centered system timeline entry and resets adjacent sender runs (B4)", () => {
  const sys = (id, at, text, extra = {}) => ({
    id,
    created: at,
    direction: "in",
    on_behalf: "none",
    persona_id: null,
    text,
    kind: "system_notice",
    attachments: [],
    purged: null,
    sender: { name: "", party_id: null },
    ...extra,
  })
  const items = imTimeline([
    im("m1", DAY, "ann"),
    sys("s1", DAY + 30_000, "Alice 加入了群聊"),
    im("m2", DAY + 60_000, "ann"),
    sys("s2", DAY + 90_000, null, {
      content_v2: {
        blocks: [{ type: "paragraph", inlines: [{ type: "text", text: "Bob 修改了群名称" }] }],
        plain_fallback: "Bob 修改了群名称",
        provenance: { fidelity: { kind: "full" } },
      },
    }),
    im("m3", DAY + 120_000, "", { sender: { name: "", party_id: null } }),
  ], ME)

  assert.deepEqual(
    items.map((x) => (x.k === "msg" ? `${x.r.id}:${x.head ? "head" : "-"}` : x.k === "system" ? `sys:${x.r.id}` : x.k)),
    ["day", "m1:head", "sys:s1", "m2:head", "sys:s2", "m3:head"],
  )
})

test("conversationPreview shows real sender attribution for me, steve, group peers, alert bots, and DMs", () => {
  assert.deepEqual(
    conversationPreview({ dm: false, name: "告警群", last_text: "[P1] CPU > 95%", last_author: "other", last_sender_name: "告警机器人" }),
    { sender: "告警机器人", text: "[P1] CPU > 95%" },
  )
  assert.deepEqual(
    conversationPreview({ dm: false, name: "研发群", last_text: "看下日志", last_author: "other", last_sender_name: "李雷" }),
    { sender: "李雷", text: "看下日志" },
  )
  // Unresolved sender in a group stays unprefixed instead of claiming `me`
  assert.deepEqual(
    conversationPreview({ dm: false, name: "研发群", last_text: "系统通知", last_author: "other", last_sender_name: null }),
    { sender: null, text: "系统通知" },
  )
  assert.deepEqual(
    conversationPreview({ dm: false, name: "研发群", last_text: "我来看下", last_author: "me", last_sender_name: null }),
    { sender: "我", text: "我来看下" },
  )
  assert.deepEqual(
    conversationPreview({ dm: false, name: "研发群", last_text: "已处理", last_author: "steve", last_sender_name: null }, "Steve"),
    { sender: "Steve", text: "已处理" },
  )
  assert.deepEqual(
    conversationPreview({ dm: false, name: "研发群", last_text: "巡检正常", last_author: "steve", last_sender_name: "值班小运" }, "Steve"),
    { sender: "值班小运", text: "巡检正常" },
  )
  // 1:1 DM omits redundant counterpart prefix when sender matches DM title, but keeps `我` for owner replies
  assert.deepEqual(
    conversationPreview({ dm: true, name: "李雷", last_text: "明天见", last_author: "other", last_sender_name: "李雷" }),
    { sender: null, text: "明天见" },
  )
  assert.deepEqual(
    conversationPreview({ dm: true, name: "李雷", last_text: "好的", last_author: "me", last_sender_name: null }),
    { sender: "我", text: "好的" },
  )
  // Empty preview never shows a dangling sender prefix
  assert.deepEqual(
    conversationPreview({ dm: false, name: "研发群", last_text: "   ", last_author: "me", last_sender_name: null }),
    { sender: null, text: "暂无消息摘要" },
  )
})

test("conversationPreview renders structured system notices and unsupported categories without English fallback prose", () => {
  // 1. Legacy/stored untitled system UnsupportedBlock suppresses raw "[system] Feishu system message" and "系统消息" sender prefix
  assert.deepEqual(
    conversationPreview({
      dm: false,
      name: "平台群",
      last_text: "[system] Feishu system message",
      last_preview: { kind: "unsupported", category: "system", platform_type: "system", title: null },
      last_author: "other",
      last_sender_name: "系统消息",
    }),
    { sender: null, text: "系统消息" },
  )

  // 2. Untitled SystemNotice falls back to localized label
  assert.deepEqual(
    conversationPreview({
      dm: false,
      name: "平台群",
      last_text: "[feishu_system_99] Feishu system notice (type 99)",
      last_preview: { kind: "system_notice", text: null },
      last_author: "other",
      last_sender_name: null,
    }),
    { sender: null, text: "系统消息" },
  )

  // 3. Resolved SystemNotice preserves real text cleanly without sender prefix
  assert.deepEqual(
    conversationPreview({
      dm: false,
      name: "平台群",
      last_text: "Alice 邀请 Bob 加入群聊",
      last_preview: { kind: "system_notice", text: "Alice 邀请 Bob 加入群聊" },
      last_author: "other",
      last_sender_name: null,
    }),
    { sender: null, text: "Alice 邀请 Bob 加入群聊" },
  )

  // 4. Peer financial unsupported block without title shows localized label and keeps sender name
  assert.deepEqual(
    conversationPreview({
      dm: false,
      name: "研发群",
      last_text: "[hongbao] Feishu hongbao message",
      last_preview: { kind: "unsupported", category: "financial", platform_type: "hongbao", title: null },
      last_author: "other",
      last_sender_name: "李雷",
    }),
    { sender: "李雷", text: "红包或转账" },
  )

  // 5. Unsupported block with a real title shows the title cleanly (without `[platform_type]` prefix)
  assert.deepEqual(
    conversationPreview({
      dm: false,
      name: "研发群",
      last_text: "[custom_vote] Team Lunch Poll: 3 options",
      last_preview: { kind: "unsupported", category: "app_object", platform_type: "custom_vote", title: "Team Lunch Poll" },
      last_author: "other",
      last_sender_name: "李雷",
    }),
    { sender: "李雷", text: "Team Lunch Poll" },
  )

  assert.equal(unsupportedCategoryLabel("system"), "系统消息")
  assert.equal(unsupportedCategoryLabel("card"), "卡片消息")
  assert.equal(unsupportedCategoryLabel("app_object"), "应用消息")
  assert.equal(unsupportedCategoryLabel("media"), "媒体消息")
  assert.equal(unsupportedCategoryLabel("financial"), "红包或转账")
  assert.equal(unsupportedCategoryLabel("other"), "暂不支持的消息")
})

test("isSystemNoticeRecord and imTimeline treat legacy untitled system UnsupportedBlock rows like system_notice without sender headers", () => {
  const legacyUntitledSys = im("sys_legacy", DAY + 10_000, "系统消息", {
    kind: "message",
    text: "[system] Feishu system message",
    sender: { name: "系统消息", party_id: null },
    content_v2: {
      blocks: [
        {
          type: "unsupported",
          unsupported: {
            platform_type: "system",
            category: "system",
            summary: "Feishu system message",
          },
        },
      ],
      plain_fallback: "[system] Feishu system message",
      provenance: { fidelity: { kind: "summary_only" } },
    },
  })
  assert.equal(isSystemNoticeRecord(legacyUntitledSys), true)
  // Missing `kind` defaults to message behavior when structured untitled system block is present
  assert.equal(isSystemNoticeRecord({ ...legacyUntitledSys, kind: undefined }), true)

  // Native system_notice stays true
  assert.equal(isSystemNoticeRecord({ kind: "system_notice", text: "Alice 邀请 Bob 加入群聊" }), true)

  // Titled system block, non-system unsupported block, multi-block, attachment-bearing, or foreign kinds stay normal messages
  assert.equal(
    isSystemNoticeRecord(
      im("sys_titled", DAY + 20_000, "系统消息", {
        kind: "message",
        content_v2: {
          blocks: [{ type: "unsupported", unsupported: { platform_type: "system", category: "system", title: "群规更新", summary: "Feishu system message" } }],
          plain_fallback: "[system] 群规更新",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      }),
    ),
    false,
  )
  assert.equal(
    isSystemNoticeRecord(
      im("fin_1", DAY + 20_000, "ann", {
        kind: "message",
        content_v2: {
          blocks: [{ type: "unsupported", unsupported: { platform_type: "hongbao", category: "financial" } }],
          plain_fallback: "[hongbao] Red packet",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      }),
    ),
    false,
  )
  assert.equal(
    isSystemNoticeRecord(
      im("multi_1", DAY + 20_000, "ann", {
        kind: "message",
        content_v2: {
          blocks: [
            { type: "paragraph", inlines: [{ type: "text", text: "hi" }] },
            { type: "unsupported", unsupported: { platform_type: "system", category: "system" } },
          ],
          plain_fallback: "hi",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      }),
    ),
    false,
  )
  assert.equal(
    isSystemNoticeRecord({ ...legacyUntitledSys, attachments: [{ type: "file", name: "x.txt" }] }),
    false,
  )
  assert.equal(isSystemNoticeRecord({ ...legacyUntitledSys, kind: "custom_event" }), false)

  // Timeline renders legacy untitled system row as `{ k: "system" }` and resets run grouping afterwards
  const items = imTimeline([
    im("m1", DAY + 1_000, "ann"),
    legacyUntitledSys,
    im("m2", DAY + 20_000, "ann"),
  ], ME)
  assert.deepEqual(
    items.map((x) => (x.k === "msg" ? `${x.r.id}:${x.head ? "head" : "-"}` : x.k === "system" ? `system:${x.r.id}` : x.k)),
    ["day", "m1:head", "system:sys_legacy", "m2:head"],
  )
})

test("deriveOlderPagingState drains local pages before remote and stays backwards-compatible", () => {
  // Legacy payload omitting remote_* / history_end never shows spurious remote/end markers.
  assert.deepEqual(deriveOlderPagingState({ has_more: false, next: null }), {
    next: null,
    remoteMore: false,
    remoteNext: null,
    historyEnd: false,
    remoteStatus: undefined,
  })
  // When local records remain, local `next` takes precedence even if remote_more were true.
  assert.deepEqual(
    deriveOlderPagingState({
      has_more: true,
      next: { before: 100, before_id: "cm_10" },
      remote_more: true,
      remote_next: { before_ms: 90, page_token: null },
      history_end: false,
      remote_status: "idle",
    }),
    {
      next: { before: 100, before_id: "cm_10" },
      remoteMore: false,
      remoteNext: null,
      historyEnd: false,
      remoteStatus: "idle",
    },
  )
  // Remote tail exposes structured cursor, and exhausted sets historyEnd=true.
  assert.deepEqual(
    deriveOlderPagingState({
      has_more: false,
      next: null,
      remote_more: true,
      remote_next: { before_ms: 500, page_token: "tok_2" },
      history_end: false,
      remote_status: "fetched",
    }),
    {
      next: null,
      remoteMore: true,
      remoteNext: { before_ms: 500, page_token: "tok_2" },
      historyEnd: false,
      remoteStatus: "fetched",
    },
  )
  assert.deepEqual(
    deriveOlderPagingState({
      has_more: false,
      next: null,
      remote_more: false,
      remote_next: null,
      history_end: true,
      remote_status: "exhausted",
    }),
    {
      next: null,
      remoteMore: false,
      remoteNext: null,
      historyEnd: true,
      remoteStatus: "exhausted",
    },
  )
})

test("mergeOlderRecords and mergeLiveRecordReload preserve older pages and cap memory", () => {
  const mk = (id, created, text = "hi") => im(id, DAY + created, "ann", { text })
  const older = mergeOlderRecords([mk("m3", 30), mk("m4", 40)], [mk("m1", 10), mk("m3", 30, "dup"), mk("m2", 20)])
  assert.equal(older.addedCount, 2)
  assert.deepEqual(older.records.map((r) => r.id), ["m1", "m2", "m3", "m4"])

  // Live reload delivers newest slice [m3_updated, m4, m5] while preserving older [m1, m2] and historyEnd.
  const prevState = {
    records: older.records,
    next: null,
    remoteMore: false,
    remoteNext: null,
    historyEnd: true,
    remoteStatus: "exhausted",
  }
  const afterLive = mergeLiveRecordReload(prevState, {
    records: [mk("m3", 30, "updated"), mk("m4", 40), mk("m5", 50)],
    has_more: true,
    next: { before: DAY + 30, before_id: "m3" },
  })
  assert.deepEqual(afterLive.records.map((r) => r.id), ["m1", "m2", "m3", "m4", "m5"])
  assert.equal(afterLive.records[2].text, "updated")
  assert.equal(afterLive.historyEnd, true, "live reload must preserve previously loaded older-history end state")
  assert.equal(afterLive.next, null)

  // Trimming at bottom (keepOldest=false) resets `next` safely to the oldest kept record instead of claiming historyEnd.
  const trimmed = mergeLiveRecordReload(
    { ...prevState, records: [mk("m1", 10), mk("m2", 20), mk("m3", 30)] },
    { records: [mk("m3", 30), mk("m4", 40)], has_more: true, next: { before: DAY + 30, before_id: "m3" } },
    3,
    false,
  )
  assert.deepEqual(trimmed.records.map((r) => r.id), ["m2", "m3", "m4"])
  assert.equal(trimmed.historyEnd, false)
  assert.deepEqual(trimmed.next, { before: DAY + 20, before_id: "m2" })
  assert.equal(trimmed.newer, null)

  // Trimming while reading older (keepOldest=true) preserves the visible top window and exposes `newer` (OP-3).
  const trimmedReadingOlder = mergeLiveRecordReload(
    { ...prevState, records: [mk("m1", 10), mk("m2", 20), mk("m3", 30)] },
    { records: [mk("m3", 30), mk("m4", 40)], has_more: true, next: { before: DAY + 30, before_id: "m3" } },
    3,
    true,
  )
  assert.deepEqual(trimmedReadingOlder.records.map((r) => r.id), ["m1", "m2", "m3"])
  assert.equal(trimmedReadingOlder.historyEnd, true)
  assert.deepEqual(trimmedReadingOlder.newer, { after: DAY + 30, after_id: "m3" })

  // Non-overlapping live reload never stitches a silent gap (OP-4).
  const gapAtBottom = mergeLiveRecordReload(
    { ...prevState, records: [mk("m1", 10), mk("m2", 20)] },
    { records: [mk("m5", 50), mk("m6", 60)], has_more: true, next: { before: DAY + 50, before_id: "m5" } },
    10,
    false,
  )
  assert.deepEqual(gapAtBottom.records.map((r) => r.id), ["m5", "m6"])
  assert.equal(gapAtBottom.historyEnd, false)
  assert.deepEqual(gapAtBottom.next, { before: DAY + 50, before_id: "m5" })
  assert.equal(gapAtBottom.newer, null)

  const gapReadingOlder = mergeLiveRecordReload(
    { ...prevState, records: [mk("m1", 10), mk("m2", 20)] },
    { records: [mk("m5", 50), mk("m6", 60)], has_more: true, next: { before: DAY + 50, before_id: "m5" } },
    10,
    true,
  )
  assert.deepEqual(gapReadingOlder.records.map((r) => r.id), ["m1", "m2"])
  assert.equal(gapReadingOlder.historyEnd, true)
  assert.deepEqual(gapReadingOlder.newer, { after: DAY + 20, after_id: "m2" })

  // mergeOlderRecords trims newest tail on cap and exposes trimmedNewer; mergeNewerRecords trims oldest head (OP-3).
  const olderCapped = mergeOlderRecords([mk("m3", 30), mk("m4", 40)], [mk("m1", 10), mk("m2", 20)], 3)
  assert.deepEqual(olderCapped.records.map((r) => r.id), ["m1", "m2", "m3"])
  assert.deepEqual(olderCapped.trimmedNewer, { after: DAY + 30, after_id: "m3" })

  const newerCapped = mergeNewerRecords([mk("m1", 10), mk("m2", 20)], [mk("m3", 30), mk("m4", 40)], 3)
  assert.deepEqual(newerCapped.records.map((r) => r.id), ["m2", "m3", "m4"])
  assert.deepEqual(newerCapped.trimmedOlder, { before: DAY + 20, before_id: "m2" })
})

test("shouldAutoLoadOlder gates scroll auto-paging cleanly", () => {
  const base = {
    scrollTop: RECORD_SCROLL_TOP_LOAD_PX,
    scrollHeight: 2000,
    clientHeight: 800,
    stuckAtBottom: false,
    scrolledUp: true,
    hasNext: false,
    hasRemote: true,
    loadingOlder: false,
    olderError: "",
    emptyAutoAttempts: 0,
  }
  assert.equal(shouldAutoLoadOlder(base), true)
  assert.equal(shouldAutoLoadOlder({ ...base, scrolledUp: false }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, scrollTop: RECORD_SCROLL_TOP_LOAD_PX + 1 }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, stuckAtBottom: true }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, scrollHeight: 800, clientHeight: 800 }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, loadingOlder: true }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, olderError: "failed" }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, emptyAutoAttempts: RECORD_REMOTE_AUTO_EMPTY_MAX }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, hasNext: true, emptyAutoAttempts: RECORD_REMOTE_AUTO_EMPTY_MAX }), false)
  assert.equal(shouldAutoLoadOlder({ ...base, hasNext: true, emptyAutoAttempts: 0 }), true)
  assert.equal(shouldAutoLoadOlder({ ...base, hasNext: false, hasRemote: false }), false)
})

test("shouldStayPinnedBottom unpins upward scroll before async scroll event without unpinning content shrink", () => {
  const base = { stuck: true, scrollTop: 1250, lastTop: 1250, scrollHeight: 1754, clientHeight: 504, stickPx: 80 }
  assert.equal(shouldStayPinnedBottom(base), true)
  assert.equal(shouldStayPinnedBottom({ ...base, stuck: false }), false)
  // User jumped/scrolled to top before browser dispatched async `scroll` event -> unpin immediately
  assert.equal(shouldStayPinnedBottom({ ...base, scrollTop: 0 }), false)
  // Content grew while pinned at bottom -> stay pinned so observer keeps bottom in view
  assert.equal(shouldStayPinnedBottom({ ...base, scrollHeight: 1900 }), true)
  // Content shrank causing browser to clamp scrollTop downward while still at bottom (dist < stickPx) -> stay pinned
  assert.equal(shouldStayPinnedBottom({ ...base, scrollTop: 696, scrollHeight: 1200 }), true)
  // Sub-pixel jitter within 1px -> stay pinned
  assert.equal(shouldStayPinnedBottom({ ...base, scrollTop: 1249.5, scrollHeight: 1900 }), true)
})
