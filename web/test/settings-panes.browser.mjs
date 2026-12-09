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
    if (u.pathname === "/api/permission-policy" && r.method() === "GET") return route.fulfill({ contentType: "application/json", body: JSON.stringify({ policy: { mode: "ask", preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: true }, revision: 0, actor: null }, editable: true, harnesses: [], unconfined_harnesses: ["Codex"] }) })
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

  /* Remaining Settings panes & config views: 0 requests on data-plane SSE, 1 refresh on typed *_config SSE */
  {
    const now = Date.now()
    let gets = {}
    const bump = (k) => { gets[k] = (gets[k] ?? 0) + 1 }
    const emitEvents = (list) => page.evaluate((evs) => {
      for (const detail of evs) window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail }))
    }, list)
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 900 }, reducedMotion: "reduce" })
    page.on("pageerror", (e) => errors.push(e.message))
    await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
    const mailAcc = {
      connection_id: "con_mail",
      address: "me@example.com",
      adapter: "imap",
      status: "ok",
      last_sync: now - 30_000,
      unread: 2,
      settings: { signature: "Best", duty: "", send_delay_s: 10, archive_on_done: false, sync_days: 30, append_sent: "auto", revision: 1, updated: now },
    }
    const vaultItem = {
      id: "vi_1",
      vault: { id: "v_1", name: "Shared", scope: "shared" },
      template: "login",
      title: "Work Mail",
      site: "mail.example.com",
      sensitivity: "normal",
      grants: [],
      account: null,
      fields: [{ id: "f1", label: "User", type: "text", secret: false, value: "me@example.com", hint: null }],
      created: now - 60_000,
      updated: now - 30_000,
    }
    const okHealth = { last_ok: now - 60_000, last_error: "", error_at: 0 }
    await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
      const r = route.request(), u = new URL(r.url()), p = u.pathname
      const k = p + (u.search || "")
      if (r.method() === "GET") bump(k)
      const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) })
      if (p === "/api/shell") return
      if (p === "/api/me") return json({ user: { id: "usr_1", name: "Morgan", login: "morgan", email: "me@example.com", role: "owner" } })
      if (p === "/api/contacts/me") return json({ id: "me1", name: "Morgan", is_me: true, kind: "real", aliases: [], rels: ["me"], tags: [], org: null, avatar: null, note: "", status: "active", visibility: "private", profile: { checked: 1, next_check: null, source: null, fields: {} }, jobs: [], attrs: [], teams: [], merges: [], reports_to: [] })
      if (p === "/api/me/profile") {
        return json({
          user_id: "usr_1",
          has_directory_plugin: false,
          name: { value: "Morgan", directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
          title: { value: null, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
          department: { chain: [], directory_chain: [], origin: null, overridden: false, source_label: null, updated_at: null },
          manager: { value: null, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
          work_location: { value: null, directory_value: null, origin: null, overridden: false, directory_provides_location: false, source_label: null, updated_at: null },
          timezone: { iana: "UTC", configured: false, local_time: "12:00" },
          online_hours: { status: "not_enough_data", windows: null, origin: null, overridden: false, sample_days: 0, min_active_days: 10, window_days: 28, computed_at: null },
          languages: { shares: [], origin: null, overridden: false, sample_days: 0, computed_at: null },
          who_i_am: [],
          how_i_communicate: [],
          rules: [],
          can_edit_memory: true,
          current_focus: [],
          recent_results: { items: [], computed_at: null, window_days: 28 },
          help_with: [],
          interests: [],
          data_sources: [],
          prompt_header_preview: null,
          prompt_header_chars: 0,
          prompt_header_max_chars: 300,
        })
      }
      if (p === "/api/vault/status") return json({ initialized: true, keychain: "ok", kek_version: 1, rotating: false, passkeys: 1 })
      if (p === "/api/passkeys") return json([{ id: "pk_1", name: "Touch ID", rp_id: "localhost", created: now }])
      if (p === "/api/vault/items") return json([vaultItem])
      if (p === "/api/vault/items/vi_1") return json(vaultItem)
      if (p === "/api/vault/uses") return json([])
      if (p === "/api/accounts" && u.searchParams.get("scope") === "mine") {
        return json([{ id: "acc_mail", system: { id: "mail", name: "Mail", kind: "mail" }, party: { id: "me1", name: "Morgan", type: "person", is_me: true }, kind: "personal", handle: "me@example.com", display_name: "Work Mail", verified: true, confidence: 1, source: "manual", source_label: "手动", connection: { id: "con_mail", status: "ok", caps: ["mail.read"], last_sync: now }, vault_items: [{ id: "vi_1", title: "Work Mail" }], revision: 1 }])
      }
      if (p === "/api/accounts") return json([])
      if (p === "/api/accounts/acc_mail") {
        return json({ id: "acc_mail", system: { id: "mail", name: "Mail", kind: "mail" }, party: { id: "me1", name: "Morgan", type: "person", is_me: true }, kind: "personal", handle: "me@example.com", display_name: "Work Mail", verified: true, confidence: 1, source: "manual", source_label: "手动", connection: { id: "con_mail", status: "ok", caps: ["mail.read"], last_sync: now }, vault_items: [{ id: "vi_1", title: "Work Mail" }], revision: 1 })
      }
      if (p === "/api/connections/con_mail") {
        return json({ id: "con_mail", account_id: "acc_mail", adapter: "imap", auth: "credential", status: "ok", caps: ["mail.read"], available_caps: ["mail.read"], health: okHealth, last_sync: now - 30_000, installed: true })
      }
      if (p === "/api/mail/accounts") return json([mailAcc])
      if (p === "/api/match-rules") return json([])
      if (p === "/api/systems") return json([])
      if (p === "/api/connections/adapters") return json([{ id: "imap", name: "IMAP", auth: "credential", fields: [] }])
      if (p === "/api/github") {
        return json({
          apps: [],
          connections: [{ id: "con_gh", kind: "app", account: "steve[bot]", status: "ok", target: "acme", health: okHealth }],
          repos: [{ id: "ghr_1", full_name: "acme/api", private: true, default_branch: "main", connection: { id: "con_gh", kind: "app", account: "steve[bot]" }, project: null, ingest: "app", healthy: true, problem: null, last_delivery: now, settings: {}, open_prs: 0, open_issues: 0, enabled: true, revision: 1 }],
          suggestions: [],
        })
      }
      return json({ error: "fixture" }, 404)
    })

    // A. ProfileSettingsPane (#/profile): ignores mm, patch, unrelated party; refreshes once on own party
    await page.goto(base + "/test/fixtures/settings-panes.html#/profile")
    await page.locator("[data-profile-settings]").waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([
      { type: "mm", id: "mm_1" },
      { type: "patch", ops: [] },
      { type: "party", id: "pty_other" },
    ])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, {}, `ProfileSettingsPane must ignore mm/patch/other party, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "party", id: "me1" }])
    await page.waitForTimeout(350)
    assert.equal(gets["/api/contacts/me"], 1, "ProfileSettingsPane must refresh once on own party")

    // B. VaultSettingsPane (#/settings/vault), VaultItemView (#/settings/vault/vi_1), PasskeysSection (#/passkeys)
    await page.goto(base + "/test/fixtures/settings-panes.html#/settings/vault")
    await page.locator('[data-settings-pane="vault"]').waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([{ type: "vault", id: "vi_1" }])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, {}, `VaultSettingsPane must ignore data-plane vault event, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "vault_config", id: "vi_1" }])
    await page.waitForTimeout(350)
    assert.equal(gets["/api/vault/status"], 1, "VaultSettingsPane must refresh once on vault_config")

    await page.goto(base + "/test/fixtures/settings-panes.html#/settings/vault/vi_1")
    await page.locator("[data-del-vault]").waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([
      { type: "vault", id: "vi_1" },
      { type: "vault_config", id: "vi_other" },
    ])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, {}, `VaultItemView must ignore data-plane vault and foreign vault_config, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "vault_config", id: "vi_1" }])
    await page.waitForTimeout(350)
    assert.equal(gets["/api/vault/items/vi_1"], 1, "VaultItemView must refresh once on own vault_config")

    await page.goto(base + "/test/fixtures/settings-panes.html#/passkeys")
    await page.locator("[data-passkeys-section]").waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([{ type: "vault", id: "vi_1" }])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, {}, `PasskeysSection must ignore data-plane vault event, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "vault_config", id: "vi_1" }])
    await page.waitForTimeout(350)
    assert.equal(gets["/api/passkeys"], 1, "PasskeysSection must refresh once on vault_config")
    assert.equal(gets["/api/vault/status"], 1, "PasskeysSection status must refresh once on vault_config")

    // C. AccountsView (#/settings/connections/accounts) & AccountDetail + useMailSettings (#/settings/connections/accounts/acc_mail)
    await page.goto(base + "/test/fixtures/settings-panes.html#/settings/connections/accounts")
    await page.locator("[data-add-account-menu]").waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([{ type: "account", id: "acc_sync" }])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, {}, `AccountsView must ignore data-plane account event, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "account_config", id: "acc_mail" }])
    await page.waitForTimeout(350)
    assert.equal(gets["/api/accounts?scope=mine"], 1, "AccountsView must refresh once on account_config")

    await page.goto(base + "/test/fixtures/settings-panes.html#/settings/connections/accounts/acc_mail")
    await page.locator('[data-mail-settings="con_mail"]').waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([
      { type: "account", id: "acc_mail" },
      { type: "mail", id: "th_1" },
      { type: "vault", id: "vi_1" },
      { type: "account_config", id: "acc_other" },
      { type: "mail_config", id: "con_other" },
      { type: "connection", id: "con_other" },
    ])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, {}, `AccountDetail/useMailSettings must ignore data-plane & foreign events, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "mail_config", id: "con_mail" }])
    await page.waitForTimeout(350)
    assert.deepEqual(gets, { "/api/mail/accounts": 1 }, "mail_config must refresh only useMailSettings once")
    gets = {}
    await emitEvents([{ type: "account_config", id: "acc_mail" }])
    await page.waitForTimeout(350)
    assert.equal(gets["/api/accounts/acc_mail"], 1, "own account_config must refresh AccountDetail once")

    // D. GitHub IndexView (#/settings/connections/github)
    await page.goto(base + "/test/fixtures/settings-panes.html#/settings/connections/github")
    await page.locator('[data-gh-repo="acme/api"]').waitFor()
    await page.waitForTimeout(80)
    gets = {}
    await emitEvents([{ type: "gh", id: "ghr_1" }])
    await page.waitForTimeout(450)
    assert.deepEqual(gets, {}, `GitHub IndexView must ignore data-plane gh sync event, got ${JSON.stringify(gets)}`)
    await emitEvents([{ type: "gh_config", id: "ghr_1" }])
    await page.waitForTimeout(450)
    assert.equal(gets["/api/github"], 1, "GitHub IndexView must refresh once on gh_config")

    await page.close()
  }

  assert.deepEqual(errors, [])
  console.log("settings panes browser: ok")
} finally {
  await browser.close()
}
