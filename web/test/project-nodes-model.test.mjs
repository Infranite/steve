import assert from "node:assert/strict"
import { test } from "node:test"

const m = await import("../src/project-nodes-model.ts")
const zhPages = (await import("../src/i18n/locales/zh-CN/pages.ts")).default
const enPages = (await import("../src/i18n/locales/en/pages.ts")).default

const ALL_ACCESS_REASONS = [
  "auth_failed",
  "repo_not_found",
  "dir_missing",
  "outside_roots",
  "node_exec_disabled",
  "node_offline",
  "node_unauthorized",
  "git_unavailable",
  "network_error",
  "timeout",
  "remote_missing",
  "unsupported_node",
  "invalid_target",
  "unknown",
]

const cand = (id, more = {}) => ({
  id,
  name: more.name ?? id,
  local: more.local ?? false,
  online: more.online ?? true,
  bound: !!more.binding,
  binding: more.binding ?? null,
})

const binding = (node_id, status, mode = "directory", more = {}) => ({
  project_id: "prj_1",
  workspace_id: "default",
  node_id,
  status,
  mode,
  path: mode === "directory" ? "/srv/remote/repo" : null,
  access_status: status === "active" ? "verified" : status === "invalid" ? "denied" : "unknown",
  access_reason: status === "invalid" ? "auth_failed" : null,
  access_detail: null,
  verified_at: status === "active" ? 1000 : null,
  next_check_at: 2000,
  proposed_by: status === "proposed" ? "bot:steve" : null,
  proposed_reason: status === "proposed" ? "offload builds" : null,
  decision_id: status === "proposed" ? "dec_1" : null,
  created: 1,
  updated: 1,
  ...more,
})

test("orderProjectNodeCandidates surfaces invalid, then proposed, then active, then online/offline unbound", () => {
  const input = [
    cand("nod_off", { name: "Zulu", online: false }),
    cand("nod_on", { name: "Alpha", online: true }),
    cand("nod_act", { name: "Bravo", binding: binding("nod_act", "active") }),
    cand("local", { name: "Hub", local: true, binding: binding("local", "active") }),
    cand("nod_prop", { name: "Charlie", binding: binding("nod_prop", "proposed") }),
    cand("nod_bad", { name: "Delta", binding: binding("nod_bad", "invalid") }),
  ]
  const ordered = m.orderProjectNodeCandidates(input)
  assert.deepEqual(
    ordered.map((c) => c.id),
    ["nod_bad", "nod_prop", "local", "nod_act", "nod_on", "nod_off"],
  )
})

test("summarizeProjectBindings separates attention items, active nodes, and stale bindings safely", () => {
  const stale = [binding("nod_gone", "invalid", "directory")]
  const summary = m.summarizeProjectBindings({
    project_id: "prj_1",
    editable: true,
    unavailable_bindings: 2,
    stale_bindings: stale,
    bindings: [],
    candidates: [
      cand("local", { local: true, binding: binding("local", "active") }),
      cand("nod_bad", { binding: binding("nod_bad", "invalid") }),
      cand("nod_prop", { binding: binding("nod_prop", "proposed") }),
      cand("nod_free", {}),
    ],
  })
  assert.deepEqual(summary.active.map((c) => c.id), ["local"])
  assert.deepEqual(summary.invalid.map((c) => c.id), ["nod_bad"])
  assert.deepEqual(summary.proposed.map((c) => c.id), ["nod_prop"])
  assert.equal(summary.stale.length, 1)
  assert.equal(summary.attentionCount, 2)
  assert.equal(summary.unavailableCount, 2)

  // Defensive against empty/unmocked array shapes from unrelated test fixtures.
  const empty = m.summarizeProjectBindings(undefined)
  assert.equal(empty.attentionCount, 0)
  assert.equal(empty.unavailableCount, 0)
  assert.deepEqual(empty.stale, [])
})

test("accessReasonRepair maps all 14 ProjectNodeAccessReason values to 3-tab routes and localized copy", () => {
  for (const reason of ALL_ACCESS_REASONS) {
    const repair = m.accessReasonRepair(reason, "nod_remote", "directory")
    assert.equal(repair.reason, reason)
    assert.ok(zhPages.projects.accessReasons[repair.labelKey], `missing zh reason: ${reason}`)
    assert.ok(enPages.projects.accessReasons[repair.labelKey], `missing en reason: ${reason}`)
    assert.ok(zhPages.projects.accessHints[repair.hintKey], `missing zh hint: ${reason}`)
    assert.ok(enPages.projects.accessHints[repair.hintKey], `missing en hint: ${reason}`)
    assert.ok(zhPages.projects.repairActions[repair.action.kind], `missing zh action: ${repair.action.kind}`)
    assert.ok(enPages.projects.repairActions[repair.action.kind], `missing en action: ${repair.action.kind}`)
  }

  assert.equal(m.NODES_LIST_HREF, "#/settings/mydevices")
  assert.deepEqual(m.accessReasonRepair("node_exec_disabled", "nod_remote").action, {
    kind: "node_access",
    href: "#/settings/mydevices/nodes/nod_remote/settings",
  })
  assert.deepEqual(m.accessReasonRepair("node_offline", "nod_remote").action, {
    kind: "node_overview",
    href: "#/settings/mydevices/nodes/nod_remote",
  })
  assert.deepEqual(m.accessReasonRepair("unsupported_node", "nod_remote").action, {
    kind: "node_version",
    href: "#/settings/mydevices/nodes/nod_remote/settings",
  })
  assert.equal(m.accessReasonRepair("repo_not_found", "nod_remote", "directory").action.kind, "edit_path")
  assert.equal(m.accessReasonRepair("repo_not_found", "nod_remote", "remote_git").action.kind, "edit_remote")
  assert.equal(m.accessReasonRepair("invalid_target", "nod_remote", "directory").action.kind, "edit_path")
  assert.equal(m.accessReasonRepair("invalid_target", "nod_remote", "remote_git").action.kind, "edit_remote")
  assert.equal(m.accessReasonRepair("remote_missing", "nod_remote", "remote_git").action.kind, "edit_remote")
})

test("browseErrorRepair directs remote 403/409/503 errors to current 3-tab Node routes and ignores 404/local", () => {
  assert.deepEqual(m.browseErrorRepair({ status: 403 }, "nod_remote"), {
    kind: "node_access",
    href: "#/settings/mydevices/nodes/nod_remote/settings",
  })
  assert.deepEqual(m.browseErrorRepair({ status: 409 }, "nod_remote"), {
    kind: "node_version",
    href: "#/settings/mydevices/nodes/nod_remote/settings",
  })
  assert.deepEqual(m.browseErrorRepair({ status: 503 }, "nod_remote"), {
    kind: "node_overview",
    href: "#/settings/mydevices/nodes/nod_remote",
  })
  assert.equal(m.browseErrorRepair({ status: 404 }, "nod_remote"), null)
  assert.equal(m.browseErrorRepair({ status: 403 }, "hub"), null)
  assert.equal(m.browseErrorRepair({ status: 403 }, "local"), null)
  assert.equal(m.browseErrorRepair({ status: 400 }, "nod_remote"), null)
})

test("extractProjectAccessFailure preserves typed access refusal fields including invalid_target", () => {
  const structured = m.extractProjectAccessFailure({
    message: "target changed",
    status: 409,
    accessStatus: "denied",
    accessReason: "invalid_target",
    accessDetail: "remote url updated",
  })
  assert.deepEqual(structured, {
    message: "target changed",
    status: 409,
    accessStatus: "denied",
    accessReason: "invalid_target",
    accessDetail: "remote url updated",
  })

  const generic = m.extractProjectAccessFailure(new Error("network down"))
  assert.equal(generic.message, "network down")
  assert.equal(generic.accessReason, undefined)
})

test("nodeSelectableForCreate gates pending, paused, offline, upgrade_only, exec_disabled, and shared workspaces", () => {
  const base = (more = {}) => ({
    node_id: "nod_remote",
    name: "RemoteBox",
    fingerprint: "fp",
    state: "active",
    linked: true,
    local: false,
    ...more,
  })
  const admitted = new Set(["local", "nod_remote"])
  const shared = new Set(["local"])

  assert.deepEqual(m.nodeSelectableForCreate(base({ local: true, linked: false }), shared), { selectable: true })
  assert.deepEqual(m.nodeSelectableForCreate(base(), admitted), { selectable: true })
  assert.deepEqual(m.nodeSelectableForCreate(base(), shared), {
    selectable: false,
    reason: "not_in_workspace",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ link_mode: "upgrade_only" }), admitted), {
    selectable: false,
    reason: "upgrade_only",
    repairHref: "#/settings/mydevices/nodes/nod_remote/settings",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ upgrade: { link_mode: "upgrade_only" } }), admitted), {
    selectable: false,
    reason: "upgrade_only",
    repairHref: "#/settings/mydevices/nodes/nod_remote/settings",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ state: "pending" }), admitted), {
    selectable: false,
    reason: "pending",
    repairHref: "#/settings/mydevices/nodes/nod_remote",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ state: "paused" }), admitted), {
    selectable: false,
    reason: "paused",
    repairHref: "#/settings/mydevices/nodes/nod_remote",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ linked: false }), admitted), {
    selectable: false,
    reason: "offline",
    repairHref: "#/settings/mydevices/nodes/nod_remote",
  })
  assert.deepEqual(
    m.nodeSelectableForCreate(
      base({ host: { os: "macos", arch: "aarch64", policy: { policy: { exec: false }, configurable: true } } }),
      admitted,
    ),
    {
      selectable: false,
      reason: "exec_disabled",
      repairHref: "#/settings/mydevices/nodes/nod_remote/settings",
    },
  )
})

test("canCreateOnNode enforces instance owner for local Hub and workspace owner for remote Nodes", () => {
  assert.equal(m.canCreateOnNode("hub", true, true), true)
  assert.equal(m.canCreateOnNode("hub", false, true), false)
  assert.equal(m.canCreateOnNode("local", false, true), false)
  assert.equal(m.canCreateOnNode("nod_remote", false, true), true)
  assert.equal(m.canCreateOnNode("nod_remote", false, false), false)
})

test("hasHttpUrlUserinfo rejects embedded HTTP(S) credentials deterministically while allowing SSH and @scope paths", () => {
  assert.equal(m.hasHttpUrlUserinfo("https://user:pass@github.com/org/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("HTTPS://token@github.com/org/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("http://:secret@example.com/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("https://@example.com/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("https://user:pass@[::1]/org/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("https://[::1]:8443/org/@scope/repo.git"), false)
  assert.equal(m.hasHttpUrlUserinfo("https://user:pass\\@github.com/org/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("https://github.com\\foo@example.com/repo.git"), true)
  assert.equal(m.hasHttpUrlUserinfo("https://github.com/org/@scope/repo.git"), false)
  assert.equal(m.hasHttpUrlUserinfo("https://github.com/org/repo.git?ref=a@b"), false)
  assert.equal(m.hasHttpUrlUserinfo("https://github.com/org/repo.git#tag@1"), false)
  assert.equal(m.hasHttpUrlUserinfo("git@github.com:org/repo.git"), false)
  assert.equal(m.hasHttpUrlUserinfo("ssh://git@github.com/org/repo.git"), false)
})

test("defaultBindMode, nameFromRemoteUrl, and formatProposedBy handle portable Git and internal prefixes", () => {
  assert.equal(m.defaultBindMode({ path: "", remote_url: "https://github.com/org/demo.git" }, false), "remote_git")
  assert.equal(m.defaultBindMode({ path: "/srv/remote/demo", remote_url: "https://github.com/org/demo.git" }, false), "directory")
  assert.equal(m.defaultBindMode({ path: "", remote_url: "https://github.com/org/demo.git" }, true), "directory")
  assert.equal(m.defaultBindMode({ path: "/srv/remote/demo", remote_url: null }, false, "remote_git"), "remote_git")

  assert.equal(m.nameFromRemoteUrl("https://github.com/Infranite/steve.git"), "steve")
  assert.equal(m.nameFromRemoteUrl("git@github.com:Infranite/my-app.git/"), "my-app")
  assert.equal(m.nameFromRemoteUrl("   "), "")
  assert.equal(m.nameFromRemoteUrl("https://example.com/org/" + "a".repeat(60) + ".git"), "a".repeat(40))

  assert.equal(m.formatProposedBy("bot:steve"), "Steve")
  assert.equal(m.formatProposedBy("bot:b_1", (id) => (id === "b_1" ? "Coder" : undefined)), "Coder")
})
