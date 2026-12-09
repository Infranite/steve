// Browser smoke for #/settings/connections/github multi-App creation, coexistence, personal-App install notice, and repo linking.
// Runs against synthetic API fixtures only (no external network).
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"

const ws = { id: "ws_1", name: "Sample space", description: "", item_prefix: "ST", sort: 0, created: 0, role: "owner" }
const steveBot = {
  id: "steve", name: "Steve", role: "Assistant", main: true, harness: "codex", model: null,
  rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {},
  default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_1"],
}
const projects = [
  { id: "prj_personal", ws: "ws_1", name: "PersonalNotes", description: "", device_id: "hub", path: "/tmp/personal-notes", kind: "git", worktree: true, default_bot: null, release: null, archived: false, revision: 1, created: 0, updated: 0 },
  { id: "prj_org", ws: "ws_1", name: "CoreApp", description: "", device_id: "hub", path: "/tmp/core-app", kind: "git", worktree: true, default_bot: null, release: null, archived: false, revision: 1, created: 0, updated: 0 },
]
const shell = {
  version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws],
  bots: [steveBot], allBots: [{ id: "steve", name: "Steve", workspaces: ["ws_1"] }],
  projects, tags: [], tagUses: {}, settings: { theme: "light", onboard: "done" },
  devices: [], runtimes: [], notifications: [], notifySeen: 0,
}

const personalApp = {
  app_id: 1001, slug: "steve-personal", owner: "alice-dev", html_url: "https://github.com/apps/steve-personal",
  private: true, installed: true, connection_id: "con_personal", installed_account: "alice-dev", account_type: "User",
}
const orgAppPending = {
  app_id: 2002, slug: "steve-org", owner: "acme-org", html_url: "https://github.com/apps/steve-org",
  private: true, installed: false, connection_id: null, installed_account: null, account_type: null,
}
const orgAppInstalled = {
  ...orgAppPending, installed: true, connection_id: "con_org", installed_account: "acme-org", account_type: "Organization",
}
const personalConn = {
  id: "con_personal", kind: "app", account: "steve-personal[bot]", status: "ok",
  app_id: 1001, target: "alice-dev", target_type: "User",
}
const orgConn = {
  id: "con_org", kind: "app", account: "steve-org[bot]", status: "ok",
  app_id: 2002, target: "acme-org", target_type: "Organization",
}

const errors = []

async function open({ overview, availableByConn = {}, width = 1280, hash = "/#/settings/connections/github" }) {
  const manifestCalls = []
  const linkCalls = []
  let current = structuredClone(overview)
  const page = await browser.newPage({ viewport: { width, height: width === 390 ? 844 : 900 }, colorScheme: "light", reducedMotion: "reduce", locale: "zh-CN" })
  page.setDefaultTimeout(12000)
  page.on("pageerror", (e) => errors.push(e.message))
  page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })
  await page.addInitScript(() => {
    localStorage.setItem("steve-lang", "zh-CN")
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", "light")
    HTMLFormElement.prototype.submit = function () {
      const i = this.querySelector('input[name="manifest"]')
      ;(window.__submittedManifests ??= []).push({ action: this.action, method: this.method, manifest: i ? JSON.parse(i.value) : null })
    }
  })
  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request(), url = new URL(req.url()), path = url.pathname
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})
    if (path === "/auth/hello") return json({ name: "steve", api: 2, version: "fixture", login: { token: true, oidc: false } })
    if (path === "/api/shell") return json(shell)
    if (path === "/api/snapshot") return json({ epoch: "ep1", rev: 1, cursor: "1", views: { decision: [], item: [], session: [], message: { views: [], next: null, rev: 1 } } })
    if (path === "/api/stream" || path === "/api/events") return route.fulfill({ status: 200, contentType: "text/event-stream", body: ": ok\n\n" }).catch(() => {})
    if (path === "/api/me") return json({ user: { id: "owner", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" })
    if (path === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (path === "/api/plugins/themes") return json({ themes: [] })
    if (path === "/api/onboard") return json({ state: "done" })
    if (path === "/api/hub/info") return json({ version: "fixture", web_version: "fixture", update: null })
    if (path === "/api/summary") return json({ ws: ws.id, workspace_name: ws.name, thinking: false, hold: null })
    if (path === "/api/notifications") return json([])
    if (path === "/api/permission-policy") return json({ policy: { mode: "ask", preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: true }, revision: 1, actor: null }, editable: true, harnesses: [], unconfined_harnesses: ["Codex"] })
    if (path === "/api/conversations/channels") return json({ channels: [] })
    if (path === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (path === "/api/github" && req.method() === "GET") return json(current)
    if (path === "/api/github/repos" && req.method() === "GET") return json(current.repos)
    if (path === "/api/github/available" && req.method() === "GET") {
      const c = url.searchParams.get("connection") || ""
      return json(availableByConn[c] ?? [])
    }
    if (path === "/api/github/repos" && req.method() === "POST") {
      const b = req.postDataJSON()
      linkCalls.push(b)
      const list = availableByConn[b.connection_id] ?? []
      const avail = list.find((a) => a.gh_id === b.gh_id)
      const conn = current.connections.find((x) => x.id === b.connection_id)
      const prj = projects.find((p) => p.id === b.project_id)
      const repo = {
        id: `ghr_${b.gh_id}`, full_name: avail?.full_name ?? "unknown/repo", private: !!avail?.private,
        default_branch: "main", connection: { id: b.connection_id, kind: "app", account: conn?.account ?? "" },
        project: prj ? { id: prj.id, name: prj.name } : null, ingest: "app", healthy: true, problem: null,
        last_delivery: null, settings: { merge_method: "squash", delete_branch: true, ci_fail: "supplement" },
        open_prs: 0, open_issues: 0, enabled: true, revision: 1,
      }
      current.repos.push(repo)
      return json(repo)
    }
    if (path === "/api/github/app/manifest" && req.method() === "POST") {
      const b = req.postDataJSON()
      manifestCalls.push(b)
      const owner = b?.owner
      return json({
        action: owner ? `https://github.com/organizations/${owner}/settings/apps/new?state=st_1` : "https://github.com/settings/apps/new?state=st_1",
        manifest: { name: owner ? `Steve · ${owner}` : "Steve · Sample space", public: false },
        state: "st_1",
      })
    }
    return json({})
  })
  await page.goto(base + hash)
  return { page, manifestCalls, linkCalls }
}

try {
  // 1. Existing personal App: no big ConnectCard, New App entry in GitHub App section, personal-only hint + HoverCard
  {
    const { page, manifestCalls } = await open({
      overview: { apps: [personalApp], connections: [personalConn], repos: [], suggestions: [] },
    })
    await page.locator('[data-gh-app="steve-personal"]').waitFor()
    assert.equal(await page.locator("[data-gh-connect]").count(), 0, "ConnectCard stays hidden when an App exists")
    await page.locator("[data-gh-new-app]").waitFor()
    const noteText = await page.locator('[data-gh-personal-note="steve-personal"]').innerText()
    assert.ok(noteText.includes("只能装在 alice-dev 账号上"), noteText)
    assert.ok(noteText.includes("新建一个组织的 App"), noteText)

    const installLink = page.locator('[data-gh-app="steve-personal"] [data-gh-install-scope="personal"]')
    await installLink.waitFor()
    await installLink.hover()
    const hover = page.locator('[data-gh-personal-hover="steve-personal"]')
    await hover.waitFor()
    const hoverText = await hover.innerText()
    assert.ok(hoverText.includes("只能装在 alice-dev 账号上"), hoverText)
    await hover.locator("[data-gh-personal-new-org]").click()

    const dlg = page.locator("[data-gh-create-app-dialog]")
    await dlg.waitFor()
    assert.equal(await dlg.locator("[data-gh-create-app-go]").isDisabled(), true, "org-targeted dialog requires org name")
    await dlg.locator("#gh-new-app-owner").fill("acme-org")
    assert.equal(await dlg.locator("[data-gh-create-app-go]").isDisabled(), false)
    await dlg.locator("[data-gh-create-app-go]").click()
    await page.waitForFunction(() => (window.__submittedManifests ?? []).length === 1)
    assert.deepEqual(manifestCalls, [{ owner: "acme-org" }])
    const submitted = await page.evaluate(() => window.__submittedManifests[0])
    assert.equal(submitted.action, "https://github.com/organizations/acme-org/settings/apps/new?state=st_1")
    await page.close()
  }

  // 2. Newly created 2nd App banner when 1st App is already installed
  {
    const { page } = await open({
      overview: { apps: [personalApp, orgAppPending], connections: [personalConn], repos: [], suggestions: [] },
      hash: "/#/settings/connections/github?app=created",
    })
    await page.locator("[data-gh-created]").waitFor()
    const personalInstallText = await page.locator('[data-gh-app="steve-personal"] [data-gh-install]').innerText()
    assert.ok(personalInstallText.includes("安装到更多仓库"), personalInstallText)
    const orgInstallText = await page.locator('[data-gh-app="steve-org"] [data-gh-install]').innerText()
    assert.ok(orgInstallText.includes("安装到仓库"), orgInstallText)
    await page.close()
  }

  // 3. Personal App + Org App coexisting: both connections selectable in AddRepoDialog and repos from both can link
  {
    const { page, linkCalls } = await open({
      overview: { apps: [personalApp, orgAppInstalled], connections: [personalConn, orgConn], repos: [], suggestions: [] },
      availableByConn: {
        con_personal: [{ gh_id: 7001, full_name: "alice-dev/personal-notes", private: true, linked: false }],
        con_org: [{ gh_id: 7002, full_name: "acme-org/core-app", private: true, linked: false }],
      },
    })
    await page.locator('[data-gh-app="steve-personal"]').waitFor()
    await page.locator('[data-gh-app="steve-org"]').waitFor()
    assert.equal(await page.locator('[data-gh-app="steve-personal"] [data-gh-install-scope="personal"]').count(), 1)
    assert.equal(await page.locator('[data-gh-app="steve-org"] [data-gh-install-scope="personal"]').count(), 0)
    assert.equal(await page.locator('[data-gh-conn="app"]').count(), 2)

    // Link personal repo
    await page.locator("[data-gh-add]").click()
    const dlg = page.locator("[data-gh-add-dialog]")
    await dlg.waitFor()
    await dlg.locator('[data-gh-avail="alice-dev/personal-notes"]').click()
    await dlg.locator("[data-gh-add-go]").click()
    await page.waitForFunction(() => location.hash.startsWith("#/settings/connections/github/ghr_7001"))

    // Back to overview and link org repo via connection switcher
    await page.goto(base + "/#/settings/connections/github")
    await page.locator("[data-gh-add]").click()
    await dlg.waitFor()
    await dlg.locator('[data-select="gh-conn"]').click()
    await page.getByRole("option", { name: "acme-org", exact: false }).click()
    await dlg.locator('[data-gh-avail="acme-org/core-app"]').click()
    await dlg.locator("[data-gh-add-go]").click()
    await page.waitForFunction(() => location.hash.startsWith("#/settings/connections/github/ghr_7002"))
    assert.deepEqual(linkCalls.map((c) => [c.connection_id, c.gh_id]), [
      ["con_personal", 7001],
      ["con_org", 7002],
    ])
    await page.close()
  }

  // 4. Mobile viewport (390px): footnote visible, no horizontal overflow
  {
    const { page } = await open({
      overview: { apps: [personalApp, orgAppInstalled], connections: [personalConn, orgConn], repos: [], suggestions: [] },
      width: 390,
    })
    await page.locator('[data-gh-personal-note="steve-personal"]').waitFor()
    const overflow = await page.evaluate(() => document.documentElement.scrollWidth > document.documentElement.clientWidth)
    assert.equal(overflow, false, "mobile layout must not overflow horizontally")
    await page.close()
  }

  assert.deepEqual(errors, [])
  console.log("github-apps.browser: ok")
} finally {
  await browser.close()
}
