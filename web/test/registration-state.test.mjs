import assert from "node:assert/strict"
import { test } from "node:test"
import {
  registrationPending,
  registrationLabel,
  registrationGuidance,
  officialConfirmationUrl,
  remainingSeconds,
} from "../src/integrations/registration-state.ts"

test("saved credentials with failed verification stay retryable rather than polling forever", () => {
  const saved = { state: "credentials_saved", expires_at: 0 }
  assert.equal(registrationPending(saved), true)
  assert.equal(registrationPending({ ...saved, error: "检查失败" }), false)
  assert.equal(registrationPending({ ...saved, error_kind: "verify_network" }), false)
  assert.match(registrationLabel({ ...saved, error: "检查失败" }), /凭据已保存/)
  assert.match(registrationLabel({ ...saved, error_kind: "verify_network" }), /凭据已保存/)
  for (const state of ["succeeded", "denied", "expired", "failed", "cancelled"]) assert.equal(registrationPending({ state, expires_at: 0 }), false)
})

test("registrationGuidance renders actionable copy for every verify error_kind and brand", () => {
  const verifyKinds = [
    "verify_token_rejected",
    "verify_token_network",
    "verify_bot_unavailable",
    "verify_not_self_built",
    "verify_brand_mismatch",
    "verify_network",
    "verify_timeout",
    "verify_rate_limited",
    "verify_upsert_rejected",
    "verify_missing_credentials",
    "verify_vault_unavailable",
    "verify_failed",
  ]
  for (const kind of verifyKinds) {
    const gFeishu = registrationGuidance({ brand: "feishu", state: "credentials_saved", error_kind: kind, expires_at: 0 })
    assert.ok(gFeishu?.summary, kind)
    assert.ok(gFeishu?.hint, kind)
    assert.equal(gFeishu?.codeNote, undefined, kind)

    const gLark = registrationGuidance({ brand: "lark", state: "credentials_saved", error_kind: kind, expires_at: 0 })
    assert.ok(gLark?.summary, kind)
    assert.ok(gLark?.hint, kind)
  }

  const vaultDown = registrationGuidance({ brand: "feishu", state: "credentials_saved", error_kind: "verify_vault_unavailable", expires_at: 0 })
  assert.match(vaultDown?.summary ?? "", /保险箱/)
  assert.match(vaultDown?.hint ?? "", /请勿取消/)
  assert.match(vaultDown?.hint ?? "", /重试连接检查/)

  const missingCreds = registrationGuidance({ brand: "feishu", state: "credentials_saved", error_kind: "verify_missing_credentials", expires_at: 0 })
  assert.match(missingCreds?.hint ?? "", /使用已有应用/)
  assert.doesNotMatch(missingCreds?.hint ?? "", /关联已有应用/)

  const withCode = registrationGuidance({
    brand: "feishu",
    state: "credentials_saved",
    error_kind: "verify_bot_unavailable",
    feishu_code: 99991672,
    expires_at: 0,
  })
  assert.match(withCode?.summary ?? "", /机器人能力/)
  assert.match(withCode?.hint ?? "", /开启机器人能力/)
  assert.match(withCode?.codeNote ?? "", /99991672/)

  const withScene = registrationGuidance({
    brand: "lark",
    state: "credentials_saved",
    error_kind: "verify_not_self_built",
    scene_type: 1,
    expires_at: 0,
  })
  assert.match(withScene?.hint ?? "", /Lark/)
  assert.match(withScene?.codeNote ?? "", /1/)

  const fallback = registrationGuidance({ state: "credentials_saved", error: "检查失败", expires_at: 0 })
  assert.deepEqual(fallback, { summary: "检查失败" })

  const unknownKind = registrationGuidance({
    state: "failed",
    error_kind: "provider",
    error: "飞书没有完成这次创建，请重新开始",
    expires_at: 0,
  })
  assert.deepEqual(unknownKind, { summary: "飞书没有完成这次创建，请重新开始" })

  assert.equal(registrationGuidance({ state: "pending", expires_at: 0 }), null)
})

test("confirmation links allow only official HTTPS hosts, with no credentials or alternate ports", () => {
  assert.equal(officialConfirmationUrl("https://open.feishu.cn/page/cli?user_code=abc"), "https://open.feishu.cn/page/cli?user_code=abc")
  assert.ok(officialConfirmationUrl("https://open.larksuite.com/page/cli?user_code=abc"))
  for (const url of [undefined, "javascript:alert(1)", "https://open.feishu.cn.evil.test", "http://open.feishu.cn", "https://evil@open.feishu.cn", "https://open.feishu.cn:8443", "https://example.com/callback", "/callback"]) assert.equal(officialConfirmationUrl(url), undefined)
})

test("expired countdown never goes negative or extends the server expiry", () => {
  assert.equal(remainingSeconds(20_000, 15_001), 5)
  assert.equal(remainingSeconds(20_000, 20_001), 0)
})
