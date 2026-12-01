// Browser smoke test for remote-Node projects and portable Git repositories (zh-CN + en).
// Verifies selectable remote exec=true Nodes, disabled offline/exec-disabled status labels,
// absence of legacy nodeRemoteSoon/nodeHint strings, portable Git registration (node="none"),
// remote directory browse + registration (node=<id>), and live offline node warning on ProjectView.
import assert from "node:assert/strict"
import { createServer as createHttp } from "node:http"
import { createWebProxy } from "./fixtures/hub-proxy.mjs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")

const now = Date.now()
const ws = { id: "default", name: "默认", description: "", item_prefix: "ST", sort: 0, created: now, role: "owner" }
let projects = []
let nodes = [
  { node_id: "local", name: "Mac Hub", fingerprint: "0".repeat(32), state: "active", linked: true, local: true, exec_allowed: true, project_ops: true, remote_git: true, max_sessions: 4, running: 0, waiting: 0, last_seen: now },
  { node_id: "nod_exec", name: "Linux 开发机", fingerprint: "1".repeat(32), state: "active", linked: true, local: false, exec_allowed: true, project_ops: true, remote_git: true, max_sessions: 4, running: 0, waiting: 0, last_seen: now },
  { node_id: "nod_ro", name: "只读构建机", fingerprint: "2".repeat(32), state: "active", linked: true, local: false, exec_allowed: false, project_ops: false, remote_git: false, max_sessions: 4, running: 0, waiting: 0, last_seen: now },
  { node_id: "nod_probe", name: "探测中节点", fingerprint: "4".repeat(32), state: "active", linked: true, local: false, exec_allowed: null, project_ops: null, remote_git: null, max_sessions: 4, running: 0, waiting: 0, last_seen: now },
  { node_id: "nod_off", name: "离线笔记本", fingerprint: "3".repeat(32), state: "active", linked: false, local: false, exec_allowed: true, project_ops: true, remote_git: true, max_sessions: 4, running: 0, waiting: 0, last_seen: now },
]
const calls = { browse: [], setup: [], create: [] }
const streams = new Set()
const broadcast = (ev) => {
  const payload = `data: ${JSON.stringify(ev)}\n\n`
  for (const s of streams) s.write(payload)
}

const hub = createHttp(async (req, res) => {
  const u = new URL(req.url, "http://127.0.0.1"), p = u.pathname
  const json = (v, status = 200) => { res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" }); res.end(JSON.stringify(v)) }
  let raw = ""; for await (const chunk of req) raw += chunk
  const body = raw ? JSON.parse(raw) : null

  if (p === "/auth/hello") return json({ name: "steve", version: "0.2.112", api: 2, login: { token: false, oidc: false } })
  if (p === "/auth/dev") { res.writeHead(302, { "set-cookie": "fixture-auth=1; HttpOnly; SameSite=Lax; Path=/", location: "/" }); return res.end() }
  if (p === "/api/stream") {
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store" })
    res.write(": keepalive\n\n")
    streams.add(res)
    req.on("close", () => streams.delete(res))
    return
  }
  if (p === "/api/shell") return json({ version: "0.2.112", web_version: "0.2.112", owner: true, workspace: ws, workspaces: [ws], bots: [], allBots: [], projects, tags: [], settings: { onboard: "1" } })
  if (p === "/api/snapshot") return json({ epoch: "fixture", rev: 1, cursor: "fixture:1", views: { item: [], session: [], decision: [], message: { views: [], next: null } } })
  if (p === "/api/views") return json({ views: [], next: null })
  if (p === "/api/summary") return json({ ws: "default", thinking: false, hold: null })
  if (p === "/api/notifications") return json([])
  if (p === "/api/plugins/themes") return json({ themes: [] })
  if (p === "/api/me") return json({ user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "0.2.112", web_version: "0.2.112" })
  if (p === "/api/me/contact") return json({ error: "not_found" }, 404)
  if (p === "/api/devices") return json({ devices: [{ id: "hub", node_id: "local", name: "Mac Hub", roles: ["Hub"], connected: true, can_configure: true, revision: 0, os: "macos", version: "0.2.112", status: "online", max_sessions: 4, seen: now, created: now }], runtimes: [] })
  if (p === "/api/nodes") return json({ nodes })
  if (p === "/api/runtimes") return json([])
  if (p === "/api/github/overview") return json({ connections: [], repos: [], ok: true })

  if (p === "/api/fs/browse") {
    const node = u.searchParams.get("node") || "hub"
    const path = u.searchParams.get("path") || ""
    calls.browse.push({ node, path })
    if (node === "nod_exec") {
      return json({
        path: path || "~",
        parent: path && path !== "/srv" ? "/srv" : null,
        exists: true,
        denied: false,
        git: path.endsWith("/repo-alpha"),
        dirs: [{ name: "repo-alpha", path: "/srv/code/repo-alpha", git: true }],
        more: false,
      })
    }
    return json({ path: path || "~", parent: null, exists: true, denied: false, git: false, dirs: [{ name: "hub-only", path: "/hub/hub-only", git: false }], more: false })
  }

  if (p === "/api/projects" && req.method === "POST") {
    calls.create.push(body)
    const created = {
      id: "prj_" + (projects.length + 1),
      workspace_id: "default",
      name: body.name,
      description: body.description || "",
      device_id: body.node || "hub",
      path: body.path,
      kind: "git",
      worktree: body.worktree ?? true,
      default_bot: body.default_bot ?? null,
      release: null,
      archived: false,
      created: now,
      updated: now,
      remote_url: null,
      default_branch: null,
    }
    projects = [...projects, created]
    return json(created)
  }

  if (p === "/api/projects/setup" && req.method === "POST") {
    calls.setup.push(body)
    const created = {
      id: "prj_" + (projects.length + 1),
      workspace_id: "default",
      name: body.name,
      description: body.description || "",
      device_id: body.node === "none" ? "" : (body.node || "hub"),
      path: body.node === "none" ? "" : body.preview,
      kind: "git",
      worktree: body.worktree ?? true,
      default_bot: body.default_bot ?? null,
      release: null,
      archived: false,
      created: now,
      updated: now,
      remote_url: body.mode === "clone" ? body.remote : null,
      default_branch: body.branch ?? null,
    }
    projects = [...projects, created]
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store" })
    res.end(`data: ${JSON.stringify({ project: created })}\n\n`)
    return
  }

  return json({ error: "fixture" }, 404)
})

await new Promise((r) => hub.listen(0, "127.0.0.1", r))
const hubUrl = `http://127.0.0.1:${hub.address().port}`
const web = await createWebProxy({ hubUrl })
const base = web.url
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const errors = []

try {
  // ── zh-CN checks ──
  const zhCtx = await browser.newContext({ locale: "zh-CN", viewport: { width: 1280, height: 900 } })
  const page = await zhCtx.newPage()
  page.on("pageerror", (e) => errors.push(e.message))

  await page.goto(base + "/auth/dev")
  await page.goto(base + "/#/projects")
  await page.locator("[data-new-project]").click()
  await page.locator("[data-new-project-dialog]").waitFor()

  // Switch to Git mode -> defaults to "none" (pull on demand) & hides directory browser
  await page.locator('[data-project-mode="clone"]').click()
  await page.waitForFunction(() => !document.querySelector("[data-project-path]"))
  assert.match(await page.locator('[data-select="project-node"]').innerText(), /不指定/)

  // Open Node dropdown -> check selectable/disabled options and zero legacy hint copy
  await page.locator('[data-select="project-node"]').click()
  const zhOpts = await page.locator('[role="option"]').all()
  const zhText = await Promise.all(zhOpts.map(async (o) => ({
    text: (await o.innerText()).trim(),
    disabled: (await o.getAttribute("aria-disabled")) === "true" || (await o.getAttribute("data-disabled")) !== null,
  })))
  assert.ok(zhText.some((x) => x.text.includes("Linux 开发机") && !x.disabled), `Linux 开发机 must be selectable: ${JSON.stringify(zhText)}`)
  assert.ok(zhText.some((x) => x.text.includes("只读构建机（未允许执行）") && x.disabled), `readonly node must be disabled with reason: ${JSON.stringify(zhText)}`)
  assert.ok(zhText.some((x) => x.text.includes("探测中节点（正在探测能力）") && x.disabled), `unprobed node must fail closed as disabled: ${JSON.stringify(zhText)}`)
  assert.ok(zhText.some((x) => x.text.includes("离线笔记本（离线）") && x.disabled), `offline node must be disabled with reason: ${JSON.stringify(zhText)}`)
  assert.ok(!zhText.some((x) => x.text.includes("暂不支持")), "legacy nodeRemoteSoon label must be gone")
  await page.getByRole("option", { name: /不指定/ }).click()

  const dialogText = await page.locator("[data-new-project-dialog]").innerText()
  assert.ok(!dialogText.includes("目前项目只能建在 Hub 所在机器"), "legacy nodeHint copy must be gone")
  await page.locator("[data-node-unavailable-hint]").waitFor()

  // Auto-fill project name from remote URL and submit portable Git project (node: "none")
  await page.locator("#pj-remote").fill("https://github.com/acme/portable-demo.git")
  assert.equal(await page.locator("#pj-n").inputValue(), "portable-demo")
  await page.locator('[data-testid="project-go"]').click()
  await page.waitForURL(/#\/projects\/prj_1/)
  await page.locator("[data-project-remote]").waitFor()
  assert.equal(await page.locator("[data-project-remote]").innerText(), "https://github.com/acme/portable-demo.git")
  assert.equal(calls.setup.length, 1)
  assert.equal(calls.setup[0].node, "none")
  assert.equal(calls.setup[0].mode, "clone")
  assert.equal("parent" in calls.setup[0], false)

  // Return to Projects -> open dialog in existing mode -> pick remote Node -> browse -> register
  await page.goto(base + "/#/projects")
  await page.locator("[data-new-project]").click()
  await page.locator("[data-new-project-dialog]").waitFor()
  await page.locator('[data-select="project-node"]').click()
  await page.getByRole("option", { name: "Linux 开发机", exact: true }).click()
  await page.getByRole("button", { name: /repo-alpha/ }).click()
  assert.ok(calls.browse.some((b) => b.node === "nod_exec"), `expected /api/fs/browse?node=nod_exec, got ${JSON.stringify(calls.browse)}`)
  assert.equal(await page.locator("[data-project-path]").inputValue(), "/srv/code/repo-alpha")
  await page.locator('[data-testid="project-go"]').click()
  await page.waitForURL(/#\/projects\/prj_2/)
  assert.equal(calls.create.length, 1)
  assert.equal(calls.create[0].node, "nod_exec")
  assert.equal(calls.create[0].path, "/srv/code/repo-alpha")
  const whereText = await page.locator("[data-proj-where]").innerText()
  assert.ok(whereText.includes("Linux 开发机"), `Where missing bound node name: ${whereText}`)

  // Take bound Node offline -> live SSE updates detail page with [data-project-node-offline]
  nodes = nodes.map((n) => (n.node_id === "nod_exec" ? { ...n, linked: false } : n))
  broadcast({ type: "node", id: "nod_exec" })
  await page.locator("[data-project-node-offline]").waitFor()
  await page.locator('[data-testid="bound-node-offline"]').waitFor()
  await zhCtx.close()

  // ── English locale checks ──
  const enCtx = await browser.newContext({ locale: "en-US", viewport: { width: 1280, height: 900 } })
  const enPage = await enCtx.newPage()
  enPage.on("pageerror", (e) => errors.push(e.message))

  await enPage.goto(base + "/auth/dev")
  await enPage.goto(base + "/#/projects")
  await enPage.waitForFunction(() => document.documentElement.lang === "en")
  await enPage.locator("[data-new-project]").click()
  await enPage.locator('[data-project-mode="clone"]').click()
  await enPage.locator('[data-select="project-node"]').click()
  const enOpts = await enPage.locator('[role="option"]').all()
  const enText = await Promise.all(enOpts.map(async (o) => ({
    text: (await o.innerText()).trim(),
    disabled: (await o.getAttribute("aria-disabled")) === "true" || (await o.getAttribute("data-disabled")) !== null,
  })))
  assert.ok(enText.some((x) => x.text.includes("None (pull on demand") && !x.disabled))
  assert.ok(enText.some((x) => x.text.includes("execution disabled") && x.disabled))
  assert.ok(enText.some((x) => x.text.includes("checking capabilities") && x.disabled))
  assert.ok(enText.some((x) => x.text.includes("offline") && x.disabled))
  assert.ok(!enText.some((x) => x.text.includes("not supported yet")), "legacy English nodeRemoteSoon must be gone")
  await enPage.keyboard.press("Escape")

  // Offline bound project in English detail view
  await enPage.goto(base + "/#/projects/prj_2")
  await enPage.locator("[data-project-node-offline]").waitFor()
  assert.equal(await enPage.locator("[data-project-node-offline]").innerText(), "offline")
  await enCtx.close()

  assert.deepEqual(errors, [])
  console.log("projects-remote: all zh-CN + en browser checks passed")
} finally {
  await browser.close()
  await web.close()
  for (const s of streams) s.end()
  hub.closeAllConnections()
  await new Promise((r) => hub.close(r))
}
