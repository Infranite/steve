import assert from "node:assert/strict"
import { test } from "node:test"
import * as ui from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"
import { isAmbiguousNamesakeExpired } from "../src/decision-options.ts"
import { formatMergePartyDetails, formatMergeProposalReason } from "../src/people/merge-reason.ts"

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

test("formatMergeProposalReason renders all 5 typed variants identically in zh-CN and en", async () => {
  const cases = [
    {
      reason: { code: "verified_self_handle", handle: "user@example.com" },
      zh: "连接验证的本人账号标识（user@example.com）与该联系人相同，需确认是否为同一人",
      en: "Verified account identifier (user@example.com) matches this contact; confirm whether it is the same person",
    },
    {
      reason: { code: "external_handle_match", name: "Alex" },
      zh: "外部账号与「Alex」存在相同标识，需确认是否为同一人",
      en: "External account shares an identifier with Alex; confirm whether it is the same person",
    },
    {
      reason: {
        code: "same_name_same_org",
        display_name: "sarah",
        org_name: "Acme",
        contact_name: "Sarah Chen",
      },
      zh: "sarah 的邮箱域名属于 Acme，和 Sarah Chen 同名同组织",
      en: "sarah's email domain belongs to Acme, matching Sarah Chen's name and organization",
    },
    {
      reason: {
        code: "signature_same_org",
        display_name: "Sarah Chen",
        signature_org: "Acme",
        contact_name: "Sarah Chen",
      },
      zh: "邮件签名写着 Sarah Chen · Acme，和 Sarah Chen 同名同组织",
      en: "Email signature lists Sarah Chen · Acme, matching Sarah Chen's name and organization",
    },
    {
      reason: { code: "me_email", email: "me@acme.io", me_name: "Morgan" },
      zh: "邮箱 me@acme.io 是「Morgan」用过的邮箱",
      en: "Email me@acme.io was previously used by Morgan",
    },
  ]

  for (const c of cases) {
    assert.equal(await inLang("zh-CN", () => formatMergeProposalReason(c.reason)), c.zh)
    assert.equal(await inLang("en", () => formatMergeProposalReason(c.reason)), c.en)
  }
})

test("formatMergePartyDetails formats org/dept/title, dedupes email vs handle, and hides opaque handles", () => {
  assert.deepEqual(
    formatMergePartyDetails({
      party_id: "ct_1",
      name: "Sarah Chen",
      org: "Acme",
      dept: "平台研发",
      title: "产品经理",
      email: "sarah@acme.com",
      handle: "sarah@acme.com",
      system_name: "邮件",
    }),
    {
      orgLine: "Acme · 平台研发 · 产品经理",
      email: "sarah@acme.com",
      handle: null,
      opaqueSystem: null,
    },
  )

  assert.deepEqual(
    formatMergePartyDetails({
      party_id: "ct_2",
      name: "林小北",
      org: "Acme",
      title: "架构师",
      email: "lin@acme.com",
      handle: "@linbei",
      system_name: "GitHub",
    }),
    {
      orgLine: "Acme · 架构师",
      email: "lin@acme.com",
      handle: "@linbei",
      opaqueSystem: null,
    },
  )

  assert.deepEqual(
    formatMergePartyDetails({
      party_id: "ct_3",
      name: "",
      handle_opaque: true,
      system_name: "飞书",
    }),
    {
      orgLine: "",
      email: null,
      handle: null,
      opaqueSystem: "飞书",
    },
  )
})

test("decisionText localizes party_merge prompt in zh-CN and en", async () => {
  const said = {
    kind: "key",
    template: {
      code: "party_merge",
      handle: "sarah.c.design@gmail.com",
      into_name: "Sarah Chen",
      reason: {
        code: "signature_same_org",
        display_name: "Sarah Chen",
        signature_org: "Acme",
        contact_name: "Sarah Chen",
      },
      from: {
        party_id: "ct_from",
        name: "Sarah Chen",
        email: "sarah.c.design@gmail.com",
      },
      into: {
        party_id: "ct_into",
        name: "Sarah Chen",
        org: "Acme",
        title: "产品经理",
        email: "sarah@acme.com",
      },
    },
  }
  assert.equal(
    await inLang("zh-CN", () => decisionText(said)),
    "sarah.c.design@gmail.com 可能是 Sarah Chen",
  )
  assert.equal(
    await inLang("en", () => decisionText(said)),
    "sarah.c.design@gmail.com may be Sarah Chen",
  )
})

test("isAmbiguousNamesakeExpired detects expired ambiguous_namesake results only", () => {
  assert.equal(
    isAmbiguousNamesakeExpired({
      status: "expired",
      result: { expired: true, reason: "ambiguous_namesake" },
    }),
    true,
  )
  assert.equal(
    isAmbiguousNamesakeExpired({
      status: "expired",
      result: { dropped: true },
    }),
    false,
  )
  assert.equal(
    isAmbiguousNamesakeExpired({
      status: "decided",
      result: { reason: "ambiguous_namesake" },
    }),
    false,
  )
  assert.equal(isAmbiguousNamesakeExpired({ status: "expired", result: "ambiguous_namesake" }), false)
  assert.equal(isAmbiguousNamesakeExpired(null), false)
})
