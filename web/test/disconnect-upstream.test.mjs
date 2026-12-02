import assert from "node:assert/strict"
import { test } from "node:test"

const m = await import("../src/integrations/disconnect-upstream.ts")
const i18n = await import("../src/i18n/index.ts")

test("summarizePreDisconnect hides section when usage carries no upstream_credential metadata", () => {
  const leaving = [{ id: "c1", label: "Feishu Bot" }]
  assert.equal(m.summarizePreDisconnect(leaving, [{ flows: [], spaces: 0, sources: [] }]), null)
  assert.equal(m.summarizePreDisconnect(leaving, [undefined]), null)
})

test("summarizePreDisconnect distinguishes auto-revoke vs manual revocation with copyable hint in zh-CN and en", async () => {
  const leaving = [
    { id: "c1", label: "OAuth" },
    { id: "c2", label: "Example Gateway" },
    { id: "c3", label: "Custom Plugin" },
  ]
  const usages = [
    { flows: [], spaces: 0, sources: [], upstream_credential: { supports_revoke: true } },
    {
      flows: [],
      spaces: 0,
      sources: [],
      upstream_credential: { supports_revoke: false, manual_hint: "  example-gateway cred revoke <id>  " },
    },
    { flows: [], spaces: 0, sources: [], upstream_credential: { supports_revoke: false } },
  ]

  const zh = m.summarizePreDisconnect(leaving, usages)
  assert.equal(zh.length, 3)
  assert.equal(zh[0].supportsRevoke, true)
  assert.match(zh[0].note, /尝试通知上游撤销/)
  assert.equal(zh[1].supportsRevoke, false)
  assert.equal(zh[1].manualHint, "example-gateway cred revoke <id>")
  assert.equal(zh[1].copyText, "example-gateway cred revoke <id>")
  assert.match(zh[1].note, /不会自动撤销/)
  assert.equal(zh[2].supportsRevoke, false)
  assert.equal(zh[2].manualHint, undefined)
  assert.match(zh[2].copyText, /Custom Plugin/)

  await i18n.default.changeLanguage("en")
  try {
    const en = m.summarizePreDisconnect(leaving, usages)
    assert.match(en[0].note, /revoke the upstream credential/i)
    assert.equal(en[1].copyText, "example-gateway cred revoke <id>")
    assert.match(en[1].note, /does not revoke upstream/i)
    assert.match(en[2].copyText, /Custom Plugin/)
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
})

test("summarizePostDisconnect handles skipped, revoked, unsupported, failed, mixed and omitted outcomes", async () => {
  // Omitted upstream_revoke (e.g. legacy mock): closes immediately with standard toast
  const omitted = m.summarizePostDisconnect([{ id: "c1", label: "A" }], false)
  assert.equal(omitted.needsFollowUp, false)
  assert.equal(omitted.toast, "已断开")
  assert.deepEqual(omitted.items, [])

  // Skipped (default disconnect without upstream revoke opt-in): closes immediately with standard toast
  const skipped = m.summarizePostDisconnect(
    [{ id: "c1", label: "Plugin", upstreamRevoke: { status: "skipped", manual_hint: "example-gateway cred revoke <id>" } }],
    false,
  )
  assert.equal(skipped.needsFollowUp, false)
  assert.equal(skipped.toast, "已断开")
  assert.deepEqual(skipped.items, [])
  const skippedCleaned = m.summarizePostDisconnect(
    [{ id: "c1", label: "Plugin", upstreamRevoke: { status: "skipped" } }],
    true,
  )
  assert.equal(skippedCleaned.needsFollowUp, false)
  assert.equal(skippedCleaned.toast, "已断开，并清理了记录")

  // Revoked: closes immediately with explicit revoked confirmation
  const revoked = m.summarizePostDisconnect(
    [{ id: "c1", label: "OAuth", upstreamRevoke: { status: "revoked" } }],
    true,
  )
  assert.equal(revoked.needsFollowUp, false)
  assert.match(revoked.toast, /上游凭据已撤销/)

  // Unsupported with manual_hint: holds follow-up view open with copyable command
  const unsup = m.summarizePostDisconnect(
    [
      {
        id: "c2",
        label: "Example Plugin",
        upstreamRevoke: { status: "unsupported", manual_hint: "example-gateway cred revoke <id>" },
      },
    ],
    false,
  )
  assert.equal(unsup.needsFollowUp, true)
  assert.match(unsup.toast, /未自动撤销/)
  assert.equal(unsup.items[0].status, "unsupported")
  assert.equal(unsup.items[0].copyText, "example-gateway cred revoke <id>")

  // Failed with error and no manual_hint: holds follow-up view open with error and fallback copy text
  const failed = m.summarizePostDisconnect(
    [
      {
        id: "c3",
        label: "Gateway",
        upstreamRevoke: { status: "failed", error: "connection refused" },
      },
    ],
    false,
  )
  assert.equal(failed.needsFollowUp, true)
  assert.match(failed.toast, /未能撤销上游凭据/)
  assert.equal(failed.items[0].status, "failed")
  assert.equal(failed.items[0].error, "connection refused")
  assert.match(failed.items[0].copyText, /Gateway/)

  await i18n.default.changeLanguage("en")
  try {
    const enFailed = m.summarizePostDisconnect(
      [
        { id: "c1", label: "OAuth", upstreamRevoke: { status: "revoked" } },
        { id: "c3", label: "Gateway", upstreamRevoke: { status: "failed", error: "upstream 503" } },
      ],
      false,
    )
    assert.equal(enFailed.needsFollowUp, true)
    assert.match(enFailed.toast, /could not be revoked/i)
    assert.equal(enFailed.items.length, 2)
    assert.equal(enFailed.items[0].status, "revoked")
    assert.equal(enFailed.items[1].status, "failed")
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
})
