// Vite-only fixture: 设置 · 工作空间 / 数据 (the affectUI fields, switches and danger zone). All /api calls are
// answered here. Checks that a refresh after saving one workspace field never replaces text typed in another, that
// Escape puts a field back, that the irreversible "clear all memories" confirm opens on Cancel (Enter right after
// opening clears nothing) and hands the focus back on Escape, that the settings selects carry data-select on the combobox, and that a phone stacks a select under its row.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })

const errors = []
const open = async (pane, { width = 1440, theme = "light", role = "owner", owner = "0" } = {}) => {
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 }, reducedMotion: "reduce", colorScheme: theme })
  page.on("pageerror", (e) => errors.push(e.message))
  const calls = []
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const r = route.request(), u = new URL(r.url())
    calls.push({ method: r.method(), path: u.pathname, body: r.postData() ? JSON.parse(r.postData()) : null })
    // a save's refresh never lands by itself here: the test lands it with __land when it wants to
    if (u.pathname === "/api/shell") return
    if (u.pathname === "/api/vault/status" && r.method() === "GET") return route.fulfill({ contentType: "application/json", body: JSON.stringify({ initialized: true, keychain: "locked", kek_version: 1, rotating: false }) })
    if (u.pathname === "/api/vault/passkeys" && r.method() === "GET") return route.fulfill({ contentType: "application/json", body: JSON.stringify([]) })
    if (u.pathname === "/api/vault/items" && r.method() === "GET") return route.fulfill({ contentType: "application/json", body: JSON.stringify([]) })
    if (u.pathname === "/api/vault/uses" && r.method() === "GET") return route.fulfill({ contentType: "application/json", body: JSON.stringify([]) })
    if (u.pathname === "/api/permission-policy" && r.method() === "GET") return route.fulfill({ contentType: "application/json", body: JSON.stringify({ policy: { mode: "ask", revision: 0, actor: null }, editable: true, harnesses: [], unconfined_harnesses: ["Codex"] }) })
    if (["PATCH", "DELETE", "POST"].includes(r.method())) return route.fulfill({ contentType: "application/json", body: "{}" })
    return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "fixture" }) })
  })
  const query = new URLSearchParams()
  if (theme === "dark") query.set("theme", "dark")
  if (role !== "owner") query.set("role", role)
  query.set("owner", owner)
  const qs = query.toString()
  await page.goto(base + `/test/fixtures/settings-panes.html${qs ? `?${qs}` : ""}#/settings/${pane}`)
  await page.locator(`[data-settings-pane="${pane}"]`).waitFor()
  return { page, calls }
}

try {
  /* 工作空间: a refresh after saving the name keeps what is being typed in the description */
  {
    const { page, calls } = await open("workspace")
    const name = page.locator("[data-ws-name]"), desc = page.locator("[data-ws-desc]")
    await name.fill("Steve Hub")
    await desc.click() // the name loses focus and saves
    await page.keyboard.type("，正在写")
    assert.deepEqual(calls.filter((c) => c.method === "PATCH").map((c) => c.body), [{ name: "Steve Hub", description: "开源智能体枢纽", item_prefix: "ST" }])
    await page.evaluate(() => window.__land({ workspace: { name: "Steve Hub" } }))
    assert.equal(await desc.inputValue(), "开源智能体枢纽，正在写", "the refresh kept the description being typed")
    assert.equal(await name.inputValue(), "Steve Hub")
    /* the Hub changed the prefix elsewhere: an untouched field takes it */
    await page.evaluate(() => window.__land({ workspace: { item_prefix: "SV" } }))
    assert.equal(await page.locator("[data-prefix]").inputValue(), "SV")
    /* Escape puts the field back to what the Hub has, and leaving it then saves nothing */
    await page.keyboard.press("Escape")
    assert.equal(await desc.inputValue(), "开源智能体枢纽")
    const before = calls.filter((c) => c.method === "PATCH").length
    await name.click()
    assert.equal(calls.filter((c) => c.method === "PATCH").length, before, "nothing to save after Escape")
    await page.close()
  }

  /* 数据保留 · 危险操作: the confirm opens in place on Cancel */
  for (const width of [1440, 390]) {
    const { page, calls } = await open("retention", { width })
    const opener = page.locator("[data-danger-open-btn]")
    await opener.focus()
    await page.keyboard.press("Enter")
    await page.locator("[data-danger-confirm]").waitFor()
    assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-danger-cancel")), true, "focus starts on Cancel")
    assert.equal(await opener.getAttribute("aria-expanded"), "true")
    assert.ok(await opener.isDisabled())
    const group = page.locator(`#${await opener.getAttribute("aria-controls")}`)
    assert.equal(await group.getAttribute("role"), "group")
    assert.match(await group.getAttribute("aria-labelledby"), /what$/)
    /* Enter right after opening is Cancel: nothing is cleared */
    await page.keyboard.press("Enter")
    await page.locator("[data-danger-confirm]").waitFor({ state: "detached" })
    assert.equal(calls.filter((c) => c.method === "DELETE").length, 0, "Enter after opening cleared nothing")
    await page.waitForFunction(() => document.activeElement?.hasAttribute("data-danger-open-btn"))
    /* Escape folds it back and returns the focus to the opener */
    await opener.click()
    await page.locator("[data-danger-confirm]").waitFor()
    await page.keyboard.press("Escape")
    await page.locator("[data-danger-confirm]").waitFor({ state: "detached" })
    await page.waitForFunction(() => document.activeElement?.hasAttribute("data-danger-open-btn"))
    assert.equal(await opener.getAttribute("aria-expanded"), "false")
    /* and the confirm button itself clears */
    await opener.click()
    await page.locator("[data-danger-confirm]").click()
    await page.waitForTimeout(100)
    assert.deepEqual(calls.filter((c) => c.method === "DELETE").map((c) => c.path), ["/api/memories"])
    await page.close()
  }

  /* 数据保留 · 危险操作 for non-owner member: disabled clear button + owner-only ScopeHint reason */
  {
    const { page, calls } = await open("retention", { width: 1440, role: "member" })
    const note = page.locator('[data-danger="clear-mem"] [data-clear-mem-owner-only]')
    await note.waitFor()
    assert.match(await note.innerText(), /只有工作空间主人能清除/)
    const btn = page.locator('[data-danger="clear-mem"] [data-danger-open-btn]')
    assert.equal(await btn.count(), 1)
    assert.equal(await btn.isDisabled(), true)
    assert.equal(calls.filter((c) => c.method === "DELETE").length, 0)
    await page.close()
  }

  /* S4: VaultSettingsPane uses <Row role="listitem"> for non-owner recovery notice. */
  {
    const { page } = await open("vault", { width: 1440, role: "member" })
    const row = page.locator("[data-vault-recover-owner-only]")
    await row.waitFor()
    assert.equal(await row.getAttribute("role"), "listitem")
    if (shots) await page.screenshot({ path: `${shots}/settings-vault-member-1440.png`, fullPage: true, animations: "disabled" })
    await page.close()
  }

  /* 通用 on a phone: retired workspace lang/home controls are gone; remaining select spans full row width */
  {
    const { page } = await open("general", { width: 390 })
    assert.equal(await page.locator('[data-select="home"]').count(), 0, "retired home setting select is removed")
    assert.equal(await page.locator('[data-select="lang"]').count(), 0, "retired workspace lang setting select is removed")
    const text = await page.locator('[data-settings-pane="general"]').innerText()
    assert.ok(!text.includes("打开时进入"), "no retired 打开时进入 row in general settings")
    assert.ok(!text.includes("语言"), "no retired workspace 语言 row in general settings")
    const s = page.locator('[data-select="away"]')
    assert.equal(await s.getAttribute("role"), "combobox")
    const [row, box] = await s.evaluate((el) => [el.closest('[data-slot="item"]').getBoundingClientRect().width, el.getBoundingClientRect().width])
    assert.ok(box > row * 0.8, `away select is ${box}px in a ${row}px row`)
    if (shots) await page.screenshot({ path: `${shots}/settings-general-390.png`, fullPage: true })
    await page.close()
  }

  /* A5 + B2: Non-ws-owner member sees interactive `awayH` combobox with personal-per-workspace ScopeHint and can update it. */
  {
    const { page, calls } = await open("general", { width: 1440, role: "member" })
    assert.equal(await page.locator("[data-away-owner-only]").count(), 0)
    const awaySelect = page.locator('[data-select="away"]')
    await awaySelect.waitFor()
    assert.equal(await awaySelect.getAttribute("role"), "combobox")
    assert.equal(await awaySelect.isDisabled(), false)
    assert.match(await page.locator('[data-scope-hint="user"]').innerText(), /只影响你，按工作空间保存/)
    assert.equal(await page.locator('[data-select="home"]').count(), 0)
    await awaySelect.click()
    await page.getByRole("option", { name: "8 小时" }).click()
    await page.waitForTimeout(100)
    assert.deepEqual(
      calls.filter((c) => c.method === "PATCH" && c.path === "/api/settings").map((c) => c.body),
      [{ awayH: "8" }],
    )
    if (shots) await page.screenshot({ path: `${shots}/settings-general-member-1440.png`, fullPage: true, animations: "disabled" })
    await page.close()
  }

  /* 事项与通知: no legacy handoff threshold row, no untranslated English Choose… placeholder in zh-CN, and noExecutor follows workspace owner rather than st.owner while non-owner setting depsAfter stays editable */
  {
    const { page } = await open("items", { width: 1440, role: "member", owner: "1" })
    assert.equal(await page.locator('[data-select="handoff"]').count(), 0, "legacy handoff threshold select is removed")
    assert.equal(await page.locator('[data-select="settings-no-executor"]').isDisabled(), true, "instance admin who is workspace member cannot change noExecutor")
    assert.match(await page.locator('[data-no-executor-owner-only]').innerText(), /只有工作空间主人能改/)
    assert.equal(await page.locator('[data-select="deps-after"]').isDisabled(), false, "non-owner member can still edit non-owner setting depsAfter")
    const text = await page.locator('[data-settings-pane="items"]').innerText()
    assert.ok(!text.includes("交接阈值"), "no legacy 交接阈值 row in settings")
    assert.ok(!/Choose\s*(\.\.\.|…)/i.test(text), `no English Choose placeholder in zh-CN: ${text}`)
    await page.close()
  }
  {
    const { page } = await open("items", { width: 1440, role: "owner", owner: "0" })
    assert.equal(await page.locator('[data-select="settings-no-executor"]').isDisabled(), false, "workspace owner who is not instance admin can change noExecutor")
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log("settings panes browser: ok")
} finally {
  await browser.close()
}
