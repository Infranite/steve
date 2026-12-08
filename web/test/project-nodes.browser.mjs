// Browser smoke for Project <-> Node binding UI, remote directory browsing, access repair guidance,
// stale binding cleanup, preserved #1239/#1237 settings, and NewProjectDialog role/admission gating.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5195"

function json(route, body, status = 200) {
  return route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) })
}

function makeBinding(node_id, status, mode, more = {}) {
  return {
    project_id: "prj_1",
    workspace_id: "ws_1",
    node_id,
    status,
    mode,
    path: mode === "directory" ? "/srv/code/core-app" : null,
    access_status: status === "active" ? "verified" : status === "invalid" ? "denied" : "unknown",
    access_reason: null,
    access_detail: null,
    verified_at: status === "active" ? 1_700_000_000_000 : null,
    next_check_at: null,
    proposed_by: null,
    proposed_reason: null,
    decision_id: null,
    created: 1,
    updated: 1,
    ...more,
  }
}

async function runProjectFlow({ lang, theme, width, height }) {
  const page = await browser.newPage({
    locale: lang,
    viewport: { width, height },
    colorScheme: theme,
    reducedMotion: "reduce",
  })
  page.setDefaultTimeout(10_000)
  const errors = []
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript((l) => localStorage.setItem("steve-lang", l), lang)

  const patches = []
  const binds = []
  let pruned = 0
  let verifyAttempts = 0
  let projectState = {
    id: "prj_1",
    workspace_id: "ws_1",
    name: "Core App",
    description: "Main application repository",
    device_id: "hub",
    path: "/srv/code/core-app",
    kind: "git",
    worktree: true,
    default_bot: null,
    remote_url: "https://github.com/example/broken.git",
    default_branch: "main",
    release: null,
    review_skill_id: null,
    pre_merge_checks: [
      { kind: "monotonic_lock_file", name: "migrations-lock", path: "migrations/LOCK", line_regex: "^(\\d+)\\.sql\\b" },
    ],
    archived: false,
    created: 1,
    updated: 100,
  }
  let nodesResp = {
    project_id: "prj_1",
    editable: true,
    unavailable_bindings: 1,
    stale_bindings: [makeBinding("nod_revoked_hidden", "invalid", "directory", { path: "/srv/old/app" })],
    bindings: [],
    candidates: [
      {
        id: "nod_free",
        name: "Build Box",
        local: false,
        online: true,
        bound: false,
        binding: null,
      },
      {
        id: "local",
        name: "Hub",
        local: true,
        online: true,
        bound: true,
        binding: makeBinding("local", "active", "directory"),
      },
      {
        id: "nod_unnamed_prop",
        name: null,
        local: false,
        online: true,
        bound: true,
        binding: makeBinding("nod_unnamed_prop", "proposed", "directory", {
          path: "/srv/remote/core-app",
          access_status: "denied",
          access_reason: "auth_failed",
          access_detail: "permission denied opening .git",
          proposed_by: "bot:steve",
          proposed_reason: "Faster builds",
          decision_id: "dec_prop_1",
        }),
      },
      {
        id: "nod_broken",
        name: "Remote Box",
        local: false,
        online: true,
        bound: true,
        binding: makeBinding("nod_broken", "invalid", "remote_git", {
          access_status: "denied",
          access_reason: "repo_not_found",
          access_detail: "git ls-remote exit 128",
        }),
      },
    ],
  }

  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const u = new URL(req.url())
    const m = req.method()
    if (u.pathname === "/api/projects/prj_1/nodes" && m === "GET") return json(route, nodesResp)
    if (u.pathname === "/api/projects/prj_1/nodes/prune" && m === "POST") {
      pruned += 1
      nodesResp = { ...nodesResp, unavailable_bindings: 0, stale_bindings: [] }
      return json(route, { project_id: "prj_1", removed: ["nod_revoked_hidden"] })
    }
    if (u.pathname === "/api/projects/prj_1/nodes/nod_broken/verify" && m === "POST") {
      verifyAttempts += 1
      return json(route, { error: "gateway unreachable" }, 502)
    }
    if (u.pathname === "/api/projects/prj_1/nodes/local/verify" && m === "POST") {
      const degraded = makeBinding("local", "active", "directory", {
        access_status: "error",
        access_reason: "node_offline",
        access_detail: "link disconnected",
      })
      nodesResp = {
        ...nodesResp,
        candidates: nodesResp.candidates.map((c) => (c.id === "local" ? { ...c, online: false, binding: degraded } : c)),
      }
      return json(route, degraded)
    }
    if (u.pathname === "/api/projects/prj_1/nodes/nod_broken" && m === "PUT") {
      const body = req.postDataJSON()
      binds.push(["nod_broken", body])
      const active = makeBinding("nod_broken", "active", body.mode)
      nodesResp = {
        ...nodesResp,
        candidates: nodesResp.candidates.map((c) => (c.id === "nod_broken" ? { ...c, bound: true, binding: active } : c)),
      }
      return json(route, active)
    }
    if (u.pathname === "/api/projects/prj_1/nodes/nod_free" && m === "PUT") {
      const body = req.postDataJSON()
      binds.push(["nod_free", body])
      const active = makeBinding("nod_free", "active", "directory", { path: "/srv/code/app" })
      nodesResp = {
        ...nodesResp,
        candidates: nodesResp.candidates.map((c) => (c.id === "nod_free" ? { ...c, bound: true, binding: active } : c)),
      }
      return json(route, active)
    }
    if (u.pathname === "/api/projects/prj_1" && m === "PATCH") {
      const body = req.postDataJSON()
      patches.push(body)
      projectState = { ...projectState, ...body, updated: projectState.updated + 1 }
      return json(route, projectState)
    }
    if (u.pathname === "/api/fs/browse" && m === "GET") {
      const p = u.searchParams.get("path") || ""
      const node = u.searchParams.get("node") || "hub"
      if (node === "nod_free" && p === "/denied") {
        return json(route, { error: "exec disabled" }, 403)
      }
      if (p === "~/code/app") {
        return json(route, { path: "~/code/app", parent: "~/code", exists: true, denied: false, git: true, dirs: [], more: false })
      }
      return json(route, {
        path: "~/code",
        parent: "~",
        exists: true,
        denied: false,
        git: false,
        dirs: [{ name: "app", path: "~/code/app", git: true }],
        more: false,
      })
    }
    if (u.pathname === "/api/shell") {
      const ws = { id: "ws_1", name: "Personal", description: "", item_prefix: "ST", sort: 0, created: 1, role: "owner" }
      return json(route, {
        version: "dev-test",
        workspace: ws,
        workspaces: [ws],
        projects: [projectState],
        bots: [],
        allBots: [],
        tags: [],
        members: [],
        settings: {},
        modules: {},
        owner: true,
        me: { user_id: "u_admin", name: "Admin", login: "admin", role: "owner" },
      })
    }
    if (u.pathname === "/api/devices") return json(route, { devices: [] })
    if (u.pathname === "/api/capabilities/skills") {
      return json(route, [{ id: "sk_1", name: "Rust Review" }])
    }
    if (u.pathname === "/api/kb/proposals") return json(route, [])
    if (u.pathname === "/api/github") {
      return json(route, { app: null, accounts: [], installations: [], connections: [], repos: [], suggestions: [], pending_prs: [] })
    }
    if (u.pathname === "/api/stats/summary") {
      return json(route, {
        throughput: { created: 0, done: 0, wip: 0 },
        quality: { fails: {}, first_pass: 0, first_pass_n: 0 },
        spend: { est: 0, reported: 0 },
        per_item: { est_avg: 0 },
        usage: { turns: 0, turn_ms: 0 },
        time: { wait: { n: 0, sum: 0 } },
        human: { decisions: 0 },
      })
    }
    return json(route, {})
  })

  try {
    await page.goto(`${base}/test/fixtures/project-nodes.html?view=project&theme=${theme}`)
    const banner = page.locator("[data-proj-nodes-banner]")
    await banner.waitFor()

    // No raw internal node IDs leaked in visible text.
    const bodyText = await page.locator("body").innerText()
    assert.ok(!bodyText.includes("nod_unnamed_prop"), "unnamed remote node must not expose raw nod_* ID")
    assert.ok(!bodyText.includes("nod_revoked_hidden"), "stale node must not expose raw nod_* ID")
    assert.ok(!bodyText.includes("nod_broken"), "named node must not expose raw nod_* ID")

    // Persisted proposal failure is visible immediately on load (without local error).
    const propCard = page.locator('[data-proj-node-alert="nod_unnamed_prop"]')
    await propCard.locator('[data-access-refusal="auth_failed"]').waitFor()

    // Technical diagnostic detail is collapsed by default, then opens on click.
    const brokenCard = page.locator('[data-proj-node-alert="nod_broken"]')
    assert.equal(await brokenCard.locator("[data-access-detail]").count(), 0)
    await brokenCard.locator("[data-access-detail-toggle]").click()
    await brokenCard.locator("[data-access-detail]").waitFor()

    // Generic recheck failure is displayed alongside the stored repo_not_found reason.
    await brokenCard.locator('[data-node-recheck="nod_broken"]').click()
    await brokenCard.locator("[data-access-attempt-error]").waitFor()
    assert.match(await brokenCard.locator("[data-access-attempt-error]").innerText(), /gateway unreachable/)
    assert.equal(verifyAttempts, 1)

    // Summary fact & #1239 integration branch fact exist on Overview.
    await page.locator('[data-proj-nodes-summary]').waitFor()
    await page.locator('[data-fact="integration-branch"]').waitFor()

    // No horizontal overflow at this viewport width.
    const overflowOverview = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
    assert.ok(overflowOverview <= 1, `overview overflow ${overflowOverview}px at ${width}px`)

    // Click repair action ("edit_remote") -> switches to Settings and opens editable remote_git editor.
    await brokenCard.locator('[data-repair-action="edit_remote"]').click()
    const editor = page.locator('[data-node-bind-editor="nod_broken"]')
    await editor.waitFor()

    // Priority ordering: invalid -> proposed -> active -> unbound.
    const rowOrder = await page.locator("[data-proj-node-row]").evaluateAll((els) =>
      els.map((el) => el.getAttribute("data-proj-node-row")),
    )
    assert.deepEqual(rowOrder, ["nod_broken", "nod_unnamed_prop", "local", "nod_free"])

    // Preserved #1239 integration branch & #1237 review skill + pre-merge rules.
    await page.locator("[data-proj-integration-branch]").waitFor()
    await page.locator("[data-proj-review-skill]").waitFor()
    await page.locator("[data-proj-pre-merge]").waitFor()
    await page.locator('[data-proj-pre-merge-rule="0"]').waitFor()

    // Prune stale unavailable bindings.
    await page.locator("[data-proj-nodes-prune]").click()
    await page.waitForFunction(() => !document.querySelector("[data-proj-nodes-stale]"))
    assert.equal(pruned, 1)

    // Remote URL inside remote_git editor rejects embedded HTTP(S) credentials inline, then saves + binds.
    const urlInput = editor.locator("[data-inline-remote-url]")
    await urlInput.fill("https://user:secret@github.com/example/fixed.git")
    assert.equal(await editor.locator("[data-bind-save]").isDisabled(), true)
    await urlInput.fill("https://github.com/example/fixed.git")
    await editor.locator("[data-bind-save]").click()
    await page.waitForFunction(() => !document.querySelector('[data-node-bind-editor="nod_broken"]'))
    assert.equal(patches.length, 1)
    assert.equal(patches[0].remote_url, "https://github.com/example/fixed.git")
    assert.equal("default_branch" in patches[0], false, "unchanged default_branch must not be sent in PATCH payload")
    assert.deepEqual(binds[0], ["nod_broken", { mode: "remote_git" }])

    // Verifying an active binding that returns access_status="error" (node_offline) must NOT show a "verified" toast
    // and must render an inline AccessRefusalNotice on the row.
    const localRow = page.locator('[data-proj-node-row="local"]')
    await localRow.locator('[data-proj-node-verify="local"]').click()
    await localRow.locator('[data-access-refusal="node_offline"]').waitFor()
    const afterVerifyText = await page.locator("body").innerText()
    assert.ok(
      !afterVerifyText.includes("access verified") && !afterVerifyText.includes("权限核实正常"),
      "offline active verify must not show verified toast",
    )

    // Directory browser on unbound remote Node: remote 403 maps to #/settings/mydevices/nodes/nod_free/settings,
    // exposes a reset-to-default-folder button, and picking ~/code/app submits it cleanly for backend ~ expansion.
    await page.locator('[data-proj-node-bind="nod_free"]').click()
    const freeEditor = page.locator('[data-node-bind-editor="nod_free"]')
    await freeEditor.locator('[data-dir="app"]').waitFor()
    await freeEditor.locator("[data-bind-path-input]").fill("/denied")
    await freeEditor.locator('[data-dir-browser-repair="node_access"]').waitFor()
    await freeEditor.locator("[data-dir-browser-reset]").click()
    await freeEditor.locator('[data-dir="app"]').waitFor()
    await freeEditor.locator('[data-dir="app"]').click()
    await freeEditor.locator("[data-bind-save]").click()
    await page.waitForFunction(() => !document.querySelector('[data-node-bind-editor="nod_free"]'))
    assert.deepEqual(binds[1], ["nod_free", { mode: "directory", path: "~/code/app" }])

    const overflowSettings = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
    assert.ok(overflowSettings <= 1, `settings overflow ${overflowSettings}px at ${width}px`)
    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

async function runDialogRoleFlow({ role, admittedIds, dispatchMode = "ok" }) {
  const page = await browser.newPage({ locale: "en", viewport: { width: 1280, height: 900 }, reducedMotion: "reduce" })
  page.setDefaultTimeout(10_000)
  const errors = []
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript(() => localStorage.setItem("steve-lang", "en"))

  const created = []
  let browsedHub = false
  let browsedRemote = false
  let releaseDispatch = null
  const dispatchGate = dispatchMode === "pending"
    ? new Promise((resolve) => { releaseDispatch = resolve })
    : null
  let nodesServed = null
  const nodesServedDone = new Promise((resolve) => { nodesServed = resolve })

  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const u = new URL(req.url())
    if (u.pathname === "/api/devices") return json(route, { devices: [] })
    if (u.pathname === "/api/nodes") {
      nodesServed?.()
      return json(route, {
        nodes: [
          { node_id: "local", name: "Hub", fingerprint: "fp0", state: "active", linked: true, local: true },
          { node_id: "nod_ready", name: "Remote Ready", fingerprint: "fp1", state: "active", linked: true, local: false, link_mode: "normal" },
          { node_id: "nod_old", name: "Remote Old", fingerprint: "fp2", state: "active", linked: true, local: false, link_mode: "upgrade_only" },
        ],
      })
    }
    if (u.pathname === "/api/dispatch-nodes") {
      if (dispatchGate) await dispatchGate
      if (dispatchMode === "error") {
        return json(route, { error: "admission lookup unavailable" }, 500)
      }
      return json(route, {
        nodes: admittedIds.map((id) => ({
          id,
          name: id === "local" ? "Hub" : "Remote Ready",
          local: id === "local",
          online: true,
          tags: [],
          active_sessions: 0,
          max_sessions: 4,
        })),
        tags: [],
      })
    }
    if (u.pathname === "/api/fs/browse") {
      const targetNode = u.searchParams.get("node")
      if (targetNode === "hub") browsedHub = true
      else browsedRemote = true
      return json(route, { path: "~/work", parent: "~", exists: true, denied: false, git: false, dirs: [], more: false })
    }
    if (u.pathname === "/api/projects" && req.method() === "POST") {
      const b = req.postDataJSON()
      created.push(b)
      return json(route, { id: "prj_new", name: b.name, ...b })
    }
    if (u.pathname === "/api/shell") {
      const ws = { id: "ws_1", name: "Personal", description: "", item_prefix: "ST", sort: 0, created: 1, role: role === "member" ? "member" : "owner" }
      return json(route, {
        version: "dev-test",
        workspace: ws,
        workspaces: [ws],
        projects: [],
        bots: [],
        allBots: [],
        tags: [],
        members: [],
        settings: {},
        modules: {},
        owner: role === "admin",
        me: { user_id: "u_owner", name: "Owner", login: "owner", role: ws.role },
      })
    }
    return json(route, {})
  })

  try {
    await page.goto(`${base}/test/fixtures/project-nodes.html?view=dialog&role=${role}`)
    await page.locator("[data-new-project-dialog]").waitFor()
    if (dispatchMode === "error") {
      await page.locator("[data-dispatch-nodes-error]").waitFor()
      if (role === "wsowner") {
        // Fail-closed: remote Nodes stay disabled on admission failure, portable remains selected, single admin hint.
        await page.locator("[data-project-remote]").waitFor()
        assert.equal(browsedHub, false, "must not browse Hub on admission error")
        assert.equal(browsedRemote, false, "must not browse remote Node on admission error")
        assert.equal(await page.locator("[data-setup-local-admin-hint]").count(), 1, "must not render duplicate admin hints")
        assert.equal(await page.locator('[data-project-mode="existing"]').isDisabled(), true)
      } else if (role === "admin") {
        await page.locator('[data-dir-browser-node="hub"]').waitFor()
        assert.equal(browsedRemote, false, "admin must not auto-browse unverified remote Node on admission error")
      }
    } else if (dispatchMode === "pending") {
      await nodesServedDone
      await page.locator("[data-project-remote]").waitFor()
      assert.equal(await page.locator('[data-project-mode="existing"]').isDisabled(), true, "must fail-closed while dispatch-nodes is loading")
      assert.equal(browsedHub, false, "must not browse Hub while dispatch-nodes is loading")
      assert.equal(browsedRemote, false, "must not browse remote Node while dispatch-nodes is loading")
      assert.equal(await page.locator("[data-setup-local-admin-hint]").count(), 1)
      releaseDispatch?.()
      await page.locator('[data-dir-browser-node="nod_ready"]').waitFor()
      assert.equal(browsedHub, false)
    } else if (role === "wsowner" && !admittedIds.includes("nod_ready")) {
      // Non-admin workspace owner in a shared workspace: never browses Hub local fs, defaults to portable mode.
      await page.locator("[data-project-remote]").waitFor()
      assert.equal(browsedHub, false, "non-admin workspace owner must not browse local Hub Node")
      assert.equal(browsedRemote, false, "non-admin workspace owner must not browse unadmitted remote Node")
      await page.locator("[data-setup-local-admin-hint]").waitFor()
      assert.equal(await page.locator("[data-setup-local-admin-hint]").count(), 1)
      await page.locator("[data-project-remote]").fill("https://tok@github.com/example/repo.git")
      await page.locator("[data-project-remote-creds-error]").waitFor()
      assert.equal(await page.locator('[data-testid="project-go"]').isDisabled(), true)
      await page.locator("[data-project-remote]").fill("https://github.com/example/repo.git")
      await page.locator('[data-testid="project-go"]').click()
      await page.waitForFunction(() => location.hash === "#/projects/prj_new")
      assert.equal(created.length, 1)
      assert.equal(created[0].remote_url, "https://github.com/example/repo.git")
      assert.equal(created[0].name, "repo")
    } else if (role === "wsowner" && admittedIds.includes("nod_ready")) {
      // Non-admin workspace owner in a solo workspace with an admitted remote Node auto-selects it.
      await page.locator('[data-dir-browser-node="nod_ready"]').waitFor()
      assert.equal(browsedHub, false, "non-admin workspace owner must not browse local Hub Node")
    }
    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

try {
  await runProjectFlow({ lang: "zh-CN", theme: "light", width: 1440, height: 900 })
  await runProjectFlow({ lang: "en", theme: "dark", width: 390, height: 844 })
  await runDialogRoleFlow({ role: "wsowner", admittedIds: ["local"] })
  await runDialogRoleFlow({ role: "wsowner", admittedIds: ["local", "nod_ready"] })
  await runDialogRoleFlow({ role: "wsowner", admittedIds: ["local", "nod_ready"], dispatchMode: "pending" })
  await runDialogRoleFlow({ role: "wsowner", admittedIds: ["local", "nod_ready"], dispatchMode: "error" })
  await runDialogRoleFlow({ role: "admin", admittedIds: ["local", "nod_ready"], dispatchMode: "error" })
  console.log("project-nodes ok")
} finally {
  await browser.close()
}
