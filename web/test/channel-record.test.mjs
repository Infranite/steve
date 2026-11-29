import assert from "node:assert/strict"
import { test } from "node:test"
import { handlingDetail, handlingWorthSaying, IM_RUN_GAP_MS, imMine, imTimeline, shownUpTo } from "../src/thread/channel-record.ts"

const rec = (id, created, direction = "in", turn = null, handling) => ({ id, created, direction, turn, handling })
const msg = (id, created) => ({ id, created })

test("how far you have read is the newest message shown", () => {
  assert.equal(shownUpTo([msg("a", 5), { id: "b" }], [rec("c", 9)]), 9)
  assert.equal(shownUpTo([], []), 0)
})

test("a failure says why; a skip what it was recorded with; an answer nothing more", () => {
  const h = (state, more = {}) => ({ state, label: "", reason: "", error: null, ...more })
  assert.equal(handlingDetail(h("failed", { error: "飞书暂时不可用", reason: "规则" })), "飞书暂时不可用")
  assert.equal(handlingDetail(h("failed", { reason: "起草器：超时" })), "起草器：超时")
  assert.equal(handlingDetail(h("skipped", { label: "不需要回复", reason: "起草器：只是寒暄" })), "不需要回复 · 起草器：只是寒暄")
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
