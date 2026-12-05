import assert from "node:assert/strict"
import { test } from "node:test"
import i18n from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"
import { safeCiHttpUrl } from "../src/thread/ci-failure-proposal-model.ts"

const inLang = async (lang, fn) => {
  const prev = i18n.language
  await i18n.changeLanguage(lang)
  try {
    return await fn()
  } finally {
    await i18n.changeLanguage(prev)
  }
}

test("decisionText formats bot_notice_proposal for single and folded counts in zh-CN and en", async () => {
  const basePrompt = {
    code: "bot_notice_proposal",
    space_id: "spc_1",
    space_name: "告警机器人",
    sender_id: "bot_1",
    sender_name: "告警机器人",
    kind_key: "bot_notice:k",
    link_pattern: "ops.example.com/alerts/{id}",
    bot_notices: "auto",
    total_count: 1,
    first_at: 1_700_000_000_000,
    last_at: 1_700_000_000_000,
    recent: [
      {
        message_id: "cm_1",
        summary: "Disk high on node-1",
        url: "https://ops.example.com/alerts/1",
        at: 1_700_000_000_000,
      },
    ],
  }

  const zhSingle = decisionText({ kind: "template", template: basePrompt })
  assert.ok(zhSingle.includes("告警机器人"), zhSingle)
  assert.ok(!zhSingle.includes("共 1 条"), zhSingle)

  const enSingle = await inLang("en", () => decisionText({ kind: "template", template: basePrompt }))
  assert.ok(enSingle.includes("Bot notice from"), enSingle)

  const foldedPrompt = { ...basePrompt, total_count: 7 }
  const zhFolded = decisionText({ kind: "template", template: foldedPrompt })
  assert.ok(zhFolded.includes("共 7 条"), zhFolded)

  const enFolded = await inLang("en", () => decisionText({ kind: "template", template: foldedPrompt }))
  assert.ok(enFolded.includes("7 similar bot notices"), enFolded)
})

test("safeCiHttpUrl rejects non-http protocols for bot notice links", () => {
  assert.equal(safeCiHttpUrl("https://ops.example.com/alerts/1"), "https://ops.example.com/alerts/1")
  assert.equal(safeCiHttpUrl("javascript:alert(1)"), null)
  assert.equal(safeCiHttpUrl("data:text/html,hi"), null)
})
