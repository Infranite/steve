import assert from "node:assert/strict"
import { test } from "node:test"
import * as ui from "../src/i18n/index.ts"
import { formatMergeProposalReason, parseMergeProposalReason } from "../src/people/merge-reason.ts"

await ui.languageReady

const inLang = async (lang, fn) => {
  const prev = ui.lang()
  await ui.default.changeLanguage(lang)
  try {
    return fn()
  } finally {
    await ui.default.changeLanguage(prev)
  }
}

test("formatMergeProposalReason localizes typed details and JSON drafts in zh-CN and en", async () => {
  const selfDetail = { code: "verified_self_handle", handle: "user@example.com" }
  const selfJson = JSON.stringify(selfDetail)
  assert.deepEqual(parseMergeProposalReason(selfJson), selfDetail)

  const zhSelf = await inLang("zh-CN", () => formatMergeProposalReason("", selfDetail))
  const enSelf = await inLang("en", () => formatMergeProposalReason("", selfDetail))
  assert.ok(zhSelf.includes("user@example.com"), zhSelf)
  assert.ok(!zhSelf.includes("{"), `must not leak raw JSON: ${zhSelf}`)
  assert.ok(enSelf.includes("user@example.com"), enSelf)
  assert.ok(!enSelf.includes("verified_self_handle"), enSelf)
  assert.equal(await inLang("zh-CN", () => formatMergeProposalReason(selfJson)), zhSelf)
  assert.equal(await inLang("en", () => formatMergeProposalReason(selfJson)), enSelf)

  const extDetail = { code: "external_handle_match", name: "Alex" }
  const extJson = JSON.stringify(extDetail)
  assert.deepEqual(parseMergeProposalReason(extJson), extDetail)

  const zhExt = await inLang("zh-CN", () => formatMergeProposalReason(extJson))
  const enExt = await inLang("en", () => formatMergeProposalReason(extJson))
  assert.ok(zhExt.includes("Alex"), zhExt)
  assert.ok(!zhExt.includes("{"), zhExt)
  assert.ok(enExt.includes("Alex"), enExt)
  assert.ok(!enExt.includes("external_handle_match"), enExt)
})

test("formatMergeProposalReason falls back safely on legacy plain text, unknown JSON, and empty values", () => {
  assert.equal(formatMergeProposalReason("legacy plain reason"), "legacy plain reason")
  assert.equal(parseMergeProposalReason("legacy plain reason"), undefined)
  assert.equal(parseMergeProposalReason("{not json"), undefined)
  assert.equal(parseMergeProposalReason('{"code":"unknown"}'), undefined)
  assert.equal(formatMergeProposalReason(""), "")
  assert.equal(formatMergeProposalReason(undefined), "")
  assert.equal(formatMergeProposalReason(null), "")
})
