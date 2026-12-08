// Browser smoke test for ItemWorkbench DepsWorkbenchPane:
// 4 relation partitions, self-reopen cycle row, cancelled items allowed for relates/from only,
// affectUI <Select> retype (with direction preservation for incoming dependents -> from), and remove.
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { pageResponse, patchFrame, snapshotViews, viewsResponse, itemView } from "./fixtures/wire-views.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"

const sseClients = new Set()
let sseHead = 1
const publish = (o) => {
  const n = ++sseHead
  const chunk = `id: fixture:${n}\ndata: ${JSON.stringify(o)}\n\n`
  for (const c of sseClients) c.write(chunk)
}
const sse = createServer((req, res) => {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" })
  res.write(": ok\n\n")
  sseClients.add(res)
  req.on("close", () => sseClients.delete(res))
})
await new Promise((r) => sse.listen(0, "127.0.0.1", r))
const ssePort = sse.address().port

const now = Date.now()
const ws = { id: "default", name: "默认", description: "", item_prefix: "ST", sort: 0, created: 0 }

const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前后端实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]
const runtimes = [
  { id: "codex", name: "Codex", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
  { id: "claude-code", name: "Claude Code", ok: true, version: "", path: "", models: [], note: "", modes: ["auto"] },
]

function buildState() {
  const items = [
    itemView({ id: "ST-251", title: "已完成来源事项", bot_id: "dev", state: { kind: "closed", outcome: "completed" }, cycle: 1, revision: 1, created: now - 90_000, updated: now - 10_000 }),
    itemView({ id: "ST-261", title: "已取消事项乙", bot_id: "dev", state: { kind: "closed", outcome: "cancelled" }, cycle: 1, revision: 1, created: now - 84_000, updated: now - 19_000 }),
    itemView({ id: "ST-270", title: "提议池设计", bot_id: "dev", state: { kind: "active" }, cycle: 2, revision: 2, relations_count: 3, created: now - 60_000, updated: now - 10_000 }),
    itemView({ id: "ST-282", title: "会话隔离设计", bot_id: "dev", state: { kind: "active" }, relations_count: 1, created: now - 55_000, updated: now - 10_000 }),
    itemView({ id: "ST-290", title: "下游跟进事项甲", bot_id: "dev", state: { kind: "active" }, deps: ["ST-270"], relations_count: 1, created: now - 50_000, updated: now - 9_000 }),
    itemView({ id: "ST-291", title: "下游跟进事项乙", bot_id: "dev", state: { kind: "active" }, deps: ["ST-270"], relations_count: 1, created: now - 49_000, updated: now - 8_000 }),
    itemView({ id: "ST-292", title: "下游跟进事项丙", bot_id: "dev", state: { kind: "active" }, deps: ["ST-270"], relations_count: 1, created: now - 48_000, updated: now - 7_000 }),
  ]

  const relationsByItem = {
    "ST-270": [
      { item_id: "ST-282", kind: "relates", reason: "保留旧理由", source: "manual", created: now - 40_000 },
      { item_id: "ST-251", kind: "from", source: "structured", created: now - 35_000 },
      { item_id: "ST-270", kind: "from", source: "structured", created: now - 30_000, prev_cycle: 1, new_cycle: 2 },
    ],
    "ST-282": [
      { item_id: "ST-270", kind: "relates", reason: "保留旧理由", source: "manual", created: now - 40_000 },
    ],
    "ST-290": [
      { item_id: "ST-270", kind: "blocks", reason: "downstream-a", source: "structured", created: now - 20_000 },
    ],
    "ST-291": [
      { item_id: "ST-270", kind: "blocks", reason: "downstream-b", source: "structured", created: now - 19_000 },
    ],
    "ST-292": [
      { item_id: "ST-270", kind: "blocks", reason: "downstream-c", source: "structured", created: now - 18_000 },
    ],
  }

  return { items, relationsByItem }
}

const errors = []
try {
  for (const width of [1280, 390]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 860 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10_000)
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })

    const state = buildState()
    const relationCalls = []
    const fallbackViewFetches = []
    let rev = 1
    sseHead = rev

    const relationsOf = (id) => (state.relationsByItem[id] ??= [])
    // Mirror real `views/items.rs` `detail_stamp` (including incoming `item_deps` & ordered links props/source)
    // and `projection/flush.rs` hot-view JSON hash deduplication so missed stamp changes fail fast.
    const hashU53 = (s) => {
      let h1 = 0xdeadbeef ^ s.length, h2 = 0x41c6ce57 ^ s.length
      for (let i = 0; i < s.length; i++) {
        const ch = s.charCodeAt(i)
        h1 = Math.imul(h1 ^ ch, 2654435761)
        h2 = Math.imul(h2 ^ ch, 1597334677)
      }
      h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909)
      h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909)
      return 4294967296 * (2097151 & h2) + (h1 >>> 0)
    }
    const computeStamp = (id) => {
      const outDeps = relationsOf(id)
        .filter((r) => r.kind === "blocks")
        .sort((a, b) => a.item_id.localeCompare(b.item_id))
        .map((r) => [r.item_id, r.reason ?? "", r.source ?? "manual"])
      const inDeps = state.items
        .filter((x) => (x.deps ?? []).includes(id))
        .map((x) => x.id)
        .sort()
      const outLinks = relationsOf(id)
        .filter((r) => r.kind === "relates" || r.kind === "from")
        .sort((a, b) => a.kind.localeCompare(b.kind) || a.item_id.localeCompare(b.item_id))
        .map((r) => [r.kind, r.item_id, r.reason ?? "", r.source ?? "manual"])
      return hashU53(JSON.stringify([outDeps, inDeps, outLinks]))
    }
    const lastSentHash = new Map()
    const syncCount = (id) => {
      const iv = state.items.find((x) => x.id === id)
      if (!iv) return
      const nonBlocks = relationsOf(id).filter((r) => r.kind !== "blocks")
      const depSet = new Set(iv.deps ?? [])
      iv.relations_count = depSet.size + nonBlocks.length
      iv.detail_stamp = computeStamp(id)
    }
    for (const iv of state.items) {
      syncCount(iv.id)
      lastSentHash.set(iv.id, JSON.stringify(iv))
    }
    const publishedBatches = []
    const publishDeduped = (ids) => {
      const ops = []
      for (const x of [...new Set(ids)]) {
        const iv = state.items.find((i) => i.id === x)
        if (!iv) continue
        const hash = JSON.stringify(iv)
        if (lastSentHash.get(x) === hash) continue
        lastSentHash.set(x, hash)
        ops.push({ type: "item", op: "upsert", id: x, view: structuredClone(iv) })
      }
      publishedBatches.push(ops.map((o) => o.id))
      if (ops.length > 0) {
        rev += 1
        publish(patchFrame(ops, rev))
      }
      return rev
    }
    const upsertRel = (id, entry) => {
      const list = relationsOf(id)
      const idx = list.findIndex((r) => r.item_id === entry.item_id && r.kind === entry.kind)
      if (idx >= 0) list[idx] = { ...list[idx], ...entry }
      else list.push(entry)
    }
    const dropRel = (id, target, kind) => {
      state.relationsByItem[id] = relationsOf(id).filter((r) => !(r.item_id === target && r.kind === kind))
      if (kind === "blocks") {
        const iv = state.items.find((x) => x.id === id)
        if (iv) iv.deps = (iv.deps ?? []).filter((d) => d !== target)
      }
    }
    const addEdge = (id, target, kind, reason) => {
      const entry = { item_id: target, kind, source: "manual", created: now, ...(reason ? { reason } : {}) }
      if (kind === "blocks") {
        const iv = state.items.find((x) => x.id === id)
        if (iv) iv.deps = [...new Set([...(iv.deps ?? []), target])]
        upsertRel(id, entry)
      } else if (kind === "relates") {
        upsertRel(id, entry)
        upsertRel(target, { item_id: id, kind: "relates", source: "manual", created: now, ...(reason ? { reason } : {}) })
      } else {
        upsertRel(id, entry)
      }
      syncCount(id)
      syncCount(target)
    }
    const removeEdge = (id, target, kind, direction) => {
      const [sub, obj] = direction === "incoming" ? [target, id] : [id, target]
      if (kind === "relates") {
        dropRel(sub, obj, "relates")
        dropRel(obj, sub, "relates")
      } else {
        dropRel(sub, obj, kind)
      }
      syncCount(sub)
      syncCount(obj)
    }

    await page.route("**/*", async (route) => {
      const u = new URL(route.request().url())
      if (u.origin !== base) return route.abort()
      if (u.pathname === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "fixture", api: 2, login: { token: false, oidc: false } } })
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const method = route.request().method(), p = u.pathname
      if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })
      if (p === "/api/shell") {
        return route.fulfill({ json: {
          modules: { feishuRegistration: false },
          version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws],
          bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })),
          projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes,
        } })
      }
      if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
      if (p === "/api/tags") return route.fulfill({ json: { tags: [], uses: {} } })
      if (p === "/api/devices") return route.fulfill({ json: { devices: [] } })
      if (p === "/api/snapshot") {
        return route.fulfill({
          json: snapshotViews({
            item: state.items,
            session: [],
            decision: [],
            message: pageResponse([], rev, null),
          }, { rev, cursor: `fixture:${rev}` }),
        })
      }
      if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
      if (p === "/api/views") {
        const ids = (u.searchParams.get("ids") ?? "").split(",").filter(Boolean)
        if (u.searchParams.get("kind") === "item" && ids.length > 0) {
          fallbackViewFetches.push(ids)
        }
        const views = ids.flatMap((id) => {
          const iv = state.items.find((x) => x.id === id)
          return iv ? [{ type: "item", id, view: iv }] : []
        })
        return route.fulfill({ json: viewsResponse(views, rev) })
      }
      if (p === "/api/views/page") return route.fulfill({ json: pageResponse([], rev, null) })
      if (p === "/api/notifications") return route.fulfill({ json: [] })
      if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
      if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
      if (p.startsWith("/api/stats/")) return route.fulfill({ status: 404, json: {} })

      const wfMatch = p.match(/^\/api\/items\/([^/]+)\/workflow$/)
      if (wfMatch) return route.fulfill({ json: { run: null } })

      const gitMatch = p.match(/^\/api\/items\/([^/]+)\/git$/)
      if (gitMatch) {
        return route.fulfill({
          json: {
            status: "no_workspace",
            branch: null,
            base: null,
            worktree: null,
            head: null,
            dirty: false,
            dirty_files: 0,
            merged: false,
            commits: [],
            total_commits: 0,
            omitted_commits: 0,
            files: [],
            total_files: 0,
            omitted_files: 0,
            total_added: 0,
            total_removed: 0,
            truncated: false,
          },
        })
      }

      const relCollectionMatch = p.match(/^\/api\/items\/([^/]+)\/relations$/)
      if (relCollectionMatch && method === "POST") {
        const id = decodeURIComponent(relCollectionMatch[1])
        const body = route.request().postDataJSON()
        relationCalls.push({ op: "add", id, body })
        addEdge(id, body.target, body.kind, body.reason)
        const curRev = publishDeduped([id, body.target])
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(curRev) }, json: { ok: true } })
      }

      const relTargetMatch = p.match(/^\/api\/items\/([^/]+)\/relations\/([^/]+)$/)
      if (relTargetMatch && method === "PATCH") {
        const id = decodeURIComponent(relTargetMatch[1])
        const target = decodeURIComponent(relTargetMatch[2])
        const body = route.request().postDataJSON()
        relationCalls.push({ op: "retype", id, target, body })
        const direction = body.direction ?? "outgoing"
        removeEdge(id, target, body.from_kind, direction)
        if (direction === "incoming" && body.from_kind === "blocks") {
          if (body.to_kind === "from") {
            addEdge(target, id, "from", body.reason)
          } else if (body.to_kind === "blocks") {
            addEdge(id, target, "blocks", body.reason)
          } else {
            addEdge(target, id, "relates", body.reason)
          }
        } else {
          addEdge(id, target, body.to_kind, body.reason)
        }
        const curRev = publishDeduped([id, target])
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(curRev) }, json: { ok: true } })
      }

      if (relTargetMatch && method === "DELETE") {
        const id = decodeURIComponent(relTargetMatch[1])
        const target = decodeURIComponent(relTargetMatch[2])
        const kind = u.searchParams.get("kind") ?? "relates"
        const direction = u.searchParams.get("direction") ?? "outgoing"
        relationCalls.push({ op: "remove", id, target, kind, direction })
        removeEdge(id, target, kind, direction)
        const curRev = publishDeduped([id, target])
        return route.fulfill({ status: 200, headers: { "x-steve-rev": String(curRev) }, json: { ok: true } })
      }

      const itemDetailMatch = p.match(/^\/api\/items\/([^/]+)$/)
      if (itemDetailMatch && method === "GET") {
        const id = decodeURIComponent(itemDetailMatch[1])
        const iv = state.items.find((x) => x.id === id)
        if (iv) {
          return route.fulfill({
            json: {
              id,
              source: ["对话", "chat"],
              cwd: null,
              branch: null,
              plan: [],
              goalsList: [{ version: 1, text: iv.title, created: now - 30_000 }],
              planRounds: [],
              timeline: [{ id: 1, ts: now - 30_000, actor: "steve", kind: "sys", text: "建立事项", session_id: null }],
              artifacts: [],
              decisions: [],
              dependents: state.items.filter((x) => (x.deps ?? []).includes(id)).map((x) => x.id),
              relations: relationsOf(id),
              annotations: [],
            },
          })
        }
      }

      return route.fulfill({ json: {} })
    })

    await page.addInitScript(() => {
      localStorage.setItem("steve-lang", "zh-CN")
      localStorage.setItem("steve-onboarded", "1")
    })
    const shellDone = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/shell")
    await page.goto(base + "/#/items/ST-270")
    await shellDone

    await page.locator('[data-workbench-launch="deps"]:visible, [data-mobile-item-tabs] [data-seg="deps"]:visible, [data-workbench-tab="deps"]:visible').first().click()
    await page.locator("[data-workbench-deps]").waitFor()

    for (const sec of ["blocks", "dependents", "relates", "from"]) {
      await page.locator(`[data-deps-section="${sec}"]`).waitFor()
    }
    await page.locator('[data-relation-row="dependents:ST-290"]').waitFor()
    await page.locator('[data-relation-row="relates:ST-282"]').waitFor()
    await page.locator('[data-relation-row="from:ST-251"]').waitFor()
    await page.locator("[data-cycle-reopen-link]").waitFor()

    // Cancelled item ST-261 is excluded from `blocks`, selectable in `relates` and `from`
    await page.locator("[data-add-dep]").click()
    await page.locator('[data-dep-opt="ST-282"]').waitFor()
    assert.equal(await page.locator('[data-dep-opt="ST-261"]').count(), 0)
    await page.keyboard.press("Escape")

    await page.locator("[data-add-relates]").click()
    await page.locator('[data-relates-opt="ST-261"]').waitFor()
    await page.keyboard.press("Escape")

    await page.locator("[data-add-from]").click()
    await page.locator('[data-from-opt="ST-261"]').click()
    await page.locator('[data-relation-row="from:ST-261"]').waitFor()

    // Cancelled item ST-261 is also excluded from outgoing retype -> `blocks` (前置依赖).
    await page.locator('[data-relation-retype="from:ST-261"]').click()
    assert.equal(await page.getByRole("option", { name: "前置依赖" }).count(), 0)
    await page.getByRole("option", { name: "相关事项" }).waitFor()
    await page.keyboard.press("Escape")

    // Outgoing relates -> blocks via affectUI <Select> (must NOT resend old `reason`).
    const retypeOut = page.locator('[data-relation-retype="relates:ST-282"]')
    assert.equal(await retypeOut.evaluate((el) => el.tagName), "BUTTON")
    await retypeOut.click()
    await page.getByRole("option", { name: "前置依赖" }).click()
    await page.locator('[data-relation-row="blocks:ST-282"]').waitFor()

    // Incoming dependent (ST-290 depends on ST-270) shows directional label `被依赖`, NOT `前置依赖`.
    const retypeIn = page.locator('[data-relation-retype="dependents:ST-290"]')
    assert.equal((await retypeIn.textContent())?.trim(), "被依赖")
    await retypeIn.click()
    await page.getByRole("option", { name: "对方源自当前" }).click()
    await page.locator('[data-relation-row="dependents:ST-290"]').waitFor({ state: "detached" })
    assert.equal(await page.locator('[data-relation-row="from:ST-290"]').count(), 0)
    assert.deepEqual(publishedBatches.at(-1)?.sort(), ["ST-270", "ST-290"], "incoming retype must emit deduplicated SSE for both ST-270 and ST-290")

    // Incoming dependent ST-291 flipped into outgoing prerequisite via `改为前置依赖` (`flip_blocks`).
    const flipIn = page.locator('[data-relation-retype="dependents:ST-291"]')
    await flipIn.click()
    await page.getByRole("option", { name: "改为前置依赖" }).click()
    await page.locator('[data-relation-row="dependents:ST-291"]').waitFor({ state: "detached" })
    await page.locator('[data-relation-row="blocks:ST-291"]').waitFor()
    assert.deepEqual(publishedBatches.at(-1)?.sort(), ["ST-270", "ST-291"])

    // Incoming dependent ST-292 deleted immediately without ghost row or 1s fallback poll.
    await page.locator('[data-relation-row="dependents:ST-292"]').hover()
    await page.locator('[data-relation-remove="dependents:ST-292"]').click({ force: true })
    await page.locator('[data-relation-row="dependents:ST-292"]').waitFor({ state: "detached" })
    assert.deepEqual(publishedBatches.at(-1)?.sort(), ["ST-270", "ST-292"], "incoming delete must emit deduplicated SSE for both ST-270 and ST-292")

    // Remove added `from:ST-261` (hot/pure-from target does not stall settle).
    await page.locator('[data-relation-row="from:ST-261"]').hover()
    await page.locator('[data-relation-remove="from:ST-261"]').click({ force: true })
    await page.locator('[data-relation-row="from:ST-261"]').waitFor({ state: "detached" })

    assert.deepEqual(fallbackViewFetches, [], `settle must not hit 1s fallback /api/views poll: ${JSON.stringify(fallbackViewFetches)}`)
    assert.deepEqual(relationCalls, [
      { op: "add", id: "ST-270", body: { target: "ST-261", kind: "from" } },
      { op: "retype", id: "ST-270", target: "ST-282", body: { from_kind: "relates", to_kind: "blocks", direction: "outgoing" } },
      { op: "retype", id: "ST-270", target: "ST-290", body: { from_kind: "blocks", to_kind: "from", direction: "incoming" } },
      { op: "retype", id: "ST-270", target: "ST-291", body: { from_kind: "blocks", to_kind: "blocks", direction: "incoming" } },
      { op: "remove", id: "ST-270", target: "ST-292", kind: "blocks", direction: "incoming" },
      { op: "remove", id: "ST-270", target: "ST-261", kind: "from", direction: "outgoing" },
    ])
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, test: "item-relations", viewports: [1280, 390] }))
} finally {
  sse.close()
  await browser.close()
}
