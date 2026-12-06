// Run against the Vite dev server; Playwright is a test-only external prerequisite.
// PLAYWRIGHT_MODULE may point at an existing installation's index.mjs.
// No requests are allowed to leave localhost; every API is fake.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5178"
const errors = []
const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 390, height: 844 } })
page.on("pageerror", e => errors.push(e.message))
page.on("console", m => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })
let currentReads = 0, registrationFailure = false
let registration = null, starts = 0, reads = 0, retry = 0, deviceCancelled = false, deviceDrop = false, deviceBody
let holdStart = false, releaseStart, sawStart
const pending = () => ({ id: "reg_fixture", brand: "feishu", state: "pending", verification_uri_complete: "https://open.feishu.cn/page/cli?user_code=FAKE", user_code: "FAKE", expires_at: Date.now() + 600_000, interval: 1 })
await page.route("**/*", async route => {
  const req = route.request(), u = new URL(req.url())
  if (u.origin !== base) return route.abort("blockedbyclient")
  if (!u.pathname.startsWith("/api/")) return route.continue()
  let data = {}
  const path = u.pathname
  if (path.endsWith("/registrations/current")) {
    currentReads++
    if (registrationFailure) return route.fulfill({ status: 404, contentType: "text/plain", body: "Not Found" })
    data = registration
  }
  else if (path.endsWith("/registrations") && req.method() === "POST") { starts++; registration = pending(); data = registration }
  else if (path.endsWith("/reg_fixture/cancel")) { registration = { ...registration, state: "cancelled", app_may_exist: true }; data = registration }
  else if (path.endsWith("/reg_fixture/retry")) { retry++; registration = { ...registration, state: "succeeded", error: undefined, connection_id: "con_fixture" }; data = registration }
  else if (path.endsWith("/reg_fixture")) { reads++; data = registration }
  else if (path.endsWith("/device/start")) { deviceBody = req.postDataJSON(); if (holdStart) { sawStart(); await new Promise(resolve => { releaseStart = resolve }) }; data = { id: "dev_fixture", user_code: "FAKE", verification_uri: "https://accounts.feishu.cn", expires_in: 600, interval: 1 } }
  else if (path.endsWith("/dev_fixture/cancel")) { deviceCancelled = true; data = { status: "cancelled" } }
  else if (path.endsWith("/dev_fixture")) { if (deviceDrop) return route.abort("connectionfailed"); data = { status: deviceCancelled ? "cancelled" : "pending" } }
  else if (path.endsWith("/vault/status")) data = { initialized: true }
  else if (path.endsWith("/adapters") || path.endsWith("/personas")) data = []
  else throw new Error(`unexpected API: ${req.method()} ${path}`)
  return route.fulfill({ contentType: "application/json", body: JSON.stringify(data) })
})
try {
  await page.goto(base + "/test/fixtures/feishu.html?disabled")
  await page.locator("[data-registration-disabled]").waitFor()
  assert.equal(currentReads, 0, "a disabled extension is not probed")
  registrationFailure = true
  await page.goto(base + "/test/fixtures/feishu.html")
  await page.locator("[data-app-registration] [role=alert]").waitFor()
  assert.equal(await page.locator("[data-registration-disabled]").count(), 0)
  assert.equal(await page.locator("[data-registration-start]").isDisabled(), true)
  registrationFailure = false
  await page.locator("[data-app-registration] [role=alert] button").click()
  await page.locator("[data-registration-start]:enabled").waitFor()
  await page.locator("[data-registration-start]").waitFor()
  await page.locator("[data-registration-start]").click({ timeout: 5000 })
  await page.locator('[data-registration-state="pending"]').waitFor()
  assert.equal(starts, 1)
  if (process.env.STEVE_TEST_ARTIFACTS) {
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/lark-mobile.png", fullPage: true })
    await page.setViewportSize({ width: 1280, height: 900 })
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/lark-desktop.png", fullPage: true })
    await page.setViewportSize({ width: 390, height: 844 })
  }
  assert.match(await page.locator("[data-registration-link]").getAttribute("href"), /^https:\/\/open.feishu.cn\//)
  await page.reload()
  await page.locator('[data-registration-state="pending"]').waitFor()
  assert.equal(starts, 1, "reload must restore, not start another application")
  registration = { ...registration, state: "verifying" }
  await page.locator('[data-registration-state="verifying"]').waitFor()
  assert.ok(reads > 0, "the view follows server progress")
  await page.getByRole("button", { name: "取消本次连接" }).click()
  await page.locator('[data-registration-state="cancelled"]').waitFor()
  assert.equal(await page.locator("[data-registration-link]").count(), 0)
  await page.getByRole("button", { name: "高级：OAuth 回调（可选）" }).click()
  assert.equal(await page.locator("[data-redirect-url]").count(), 0, "no location.origin fallback")
  assert.match(await page.locator("body").innerText(), /尚未配置回调地址/)
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "mobile must not overflow")
  registration = {
    ...pending(),
    state: "credentials_saved",
    error: "这个应用的机器人能力还不能用（返回码 99991672）：请到开发者后台开启机器人能力并发布一个版本，再回来重试连接检查",
    error_kind: "verify_bot_unavailable",
    feishu_code: 99991672,
  }
  await page.reload()
  await page.locator('[data-registration-error-kind="verify_bot_unavailable"]').waitFor()
  assert.match(await page.locator('[data-registration-error-kind="verify_bot_unavailable"]').innerText(), /机器人能力/)
  assert.match(await page.locator("[data-registration-error-hint]").innerText(), /开启机器人能力并发布一个版本/)
  assert.match(await page.locator("[data-registration-error-code]").innerText(), /99991672/)
  if (process.env.STEVE_TEST_ARTIFACTS) {
    await page.setViewportSize({ width: 1280, height: 900 })
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/verify-bot-unavailable-desktop.png", fullPage: true, animations: "disabled" })
    await page.setViewportSize({ width: 390, height: 844 })
  }

  registration = {
    ...pending(),
    state: "credentials_saved",
    error: "这个应用不是企业自建应用（应用类型编号 1），Steve 只支持企业自建应用：请在开发者后台创建企业自建应用后再接入",
    error_kind: "verify_not_self_built",
    scene_type: 1,
  }
  await page.reload()
  await page.locator('[data-registration-error-kind="verify_not_self_built"]').waitFor()
  assert.match(await page.locator("[data-registration-error-hint]").innerText(), /企业自建应用/)
  assert.match(await page.locator("[data-registration-error-code]").innerText(), /1/)
  if (process.env.STEVE_TEST_ARTIFACTS) {
    await page.setViewportSize({ width: 1280, height: 900 })
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/verify-not-self-built-desktop.png", fullPage: true, animations: "disabled" })
    await page.setViewportSize({ width: 390, height: 844 })
  }

  registration = {
    ...pending(),
    brand: "lark",
    state: "credentials_saved",
    error: "飞书和 Lark 版本与当前应用不匹配（返回码 10003）：请核对应用所在的平台并重新发起连接",
    error_kind: "verify_brand_mismatch",
    feishu_code: 10003,
  }
  await page.reload()
  await page.locator('[data-registration-error-kind="verify_brand_mismatch"]').waitFor()
  assert.match(await page.locator("[data-registration-error-hint]").innerText(), /飞书还是 Lark/)
  assert.match(await page.locator("[data-registration-error-code]").innerText(), /Lark.*10003/)

  registration = {
    ...pending(),
    state: "credentials_saved",
    error: "验证机器人连接时网络不通，请稍后点击“重试连接检查”",
    error_kind: "verify_network",
  }
  await page.reload()
  await page.locator('[data-registration-error-kind="verify_network"]').waitFor()
  assert.match(await page.locator("[data-registration-error-hint]").innerText(), /重试连接检查/)
  assert.equal(await page.locator("[data-registration-error-code]").count(), 0)
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "mobile must not overflow on verify error")
  if (process.env.STEVE_TEST_ARTIFACTS) {
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/verify-network-mobile.png", fullPage: true, animations: "disabled" })
  }

  registration = {
    ...pending(),
    state: "credentials_saved",
    error: "本机保险箱暂时不可用，暂时无法读取已保存的应用凭据（凭据仍保留在本地，请勿取消）；请解锁保险箱、恢复密钥、允许钥匙串访问或等待密钥轮换完成后点击“重试连接检查”",
    error_kind: "verify_vault_unavailable",
  }
  await page.reload()
  await page.locator('[data-registration-error-kind="verify_vault_unavailable"]').waitFor()
  assert.match(await page.locator('[data-registration-error-kind="verify_vault_unavailable"]').innerText(), /保险箱暂时不可用/)
  assert.match(await page.locator("[data-registration-error-hint]").innerText(), /请勿取消/)
  assert.match(await page.locator("[data-registration-error-hint]").innerText(), /重试连接检查/)
  assert.equal(await page.locator("[data-registration-error-code]").count(), 0)
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "mobile must not overflow on verify vault unavailable")
  if (process.env.STEVE_TEST_ARTIFACTS) {
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/verify-vault-unavailable-mobile.png", fullPage: true, animations: "disabled" })
    await page.setViewportSize({ width: 1280, height: 900 })
    await page.screenshot({ path: process.env.STEVE_TEST_ARTIFACTS + "/verify-vault-unavailable-desktop.png", fullPage: true, animations: "disabled" })
    await page.setViewportSize({ width: 390, height: 844 })
  }

  await page.getByRole("button", { name: "重试连接检查" }).click()
  await page.locator('[data-registration-state="succeeded"]').waitFor()
  assert.equal(retry, 1)
  assert.equal(starts, 1, "verify retry must not begin another application")
  registration = null
  await page.goto(base + "/test/fixtures/feishu.html?existing")
  assert.equal(await page.getByText(/7\s*\/\s*8/).count(), 0)
  await page.locator("[data-self-device]").click()
  await page.getByRole("button", { name: "继续到官方授权" }).click()
  assert.equal(deviceBody.scopes.includes("im:message.send_as_user"), false)
  await page.locator("[data-device-flow]").waitFor()
  deviceDrop = true
  await page.getByText("暂时无法读取进度，正在重试。").waitFor()
  deviceDrop = false
  await page.getByText("等待你确认；链接过期后可重新开始").waitFor()
  await page.getByRole("button", { name: "稍后继续", exact: true }).click()
  assert.equal(deviceCancelled, false, "closing must not claim to cancel")
  await page.getByRole("button", { name: "继续本人授权", exact: true }).click()
  await page.getByRole("button", { name: "取消授权连接", exact: true }).click()
  await page.locator("[data-device-flow]").waitFor({ state: "detached" })
  assert.equal(deviceCancelled, true)
  await page.goto(base + "/test/fixtures/feishu.html?existing&callback")
  await page.getByRole("button", { name: "高级：OAuth 回调（可选）" }).click()
  assert.equal(await page.locator("[data-redirect-url]").innerText(), "https://steve.example.test/auth/connect/callback")
  await page.locator("[data-self-oauth]").click()
  await page.getByRole("button", { name: "申请读取与代发权限", exact: true }).waitFor()
  await page.getByRole("button", { name: "返回", exact: true }).click()
  await page.goto(base + "/test/fixtures/feishu.html?existing&callback&lark")
  await page.getByRole("button", { name: "高级：OAuth 回调（可选）" }).click()
  await page.getByText("当前应用请使用设备码授权；Lark 的回调授权暂未开放。").waitFor()
  assert.equal(await page.locator("[data-self-oauth]").count(), 0)
  await page.goto(base + "/test/fixtures/feishu.html?race")
  holdStart = true
  const started = new Promise(resolve => { sawStart = resolve })
  await page.locator("[data-self-device]").click()
  await page.getByRole("button", { name: "继续到官方授权" }).click()
  await started
  assert.equal(deviceBody.app_connection, "app_a")
  await page.evaluate(() => window.dispatchEvent(new Event("fixture-switch-app")))
  await page.locator('[data-fixture-app="app_b"]').waitFor()
  releaseStart()
  await page.getByRole("button", { name: "授权你本人", exact: true }).waitFor()
  await page.waitForFunction(() => !document.querySelector("[data-self-device]")?.disabled)
  assert.equal(await page.locator("[data-device-flow]").count(), 0, "late app A response cannot open app B authorization")
  assert.equal(await page.getByRole("button", { name: "继续本人授权", exact: true }).count(), 0)
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["official link", "reload without duplicate", "cancel", "optional callback", "390px layout", "credential retry", "optional self identity", "device network recovery", "read-only scope choice", "device close versus cancel", "late response after app switch", "configured callback and explicit full-scope consent", "Lark uses device authorization"], starts, reads, retry }))
} catch (e) { console.error(await page.locator("body").innerText(), errors); throw e } finally { await browser.close() }
