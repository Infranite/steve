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
  path: mode === "directory" ? "/srv/repo" : null,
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

test("summarizeProjectBindings separates attention items and active nodes accurately", () => {
  const summary = m.summarizeProjectBindings({
    project_id: "prj_1",
    editable: true,
    unavailable_bindings: 2,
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
  assert.equal(summary.attentionCount, 2)
  assert.equal(summary.unavailableCount, 2)
})

test("accessReasonRepair maps every ProjectNodeAccessReason to concrete repair target and localized copy", () => {
  for (const reason of ALL_ACCESS_REASONS) {
    const repair = m.accessReasonRepair(reason, "nod_mbp", "directory")
    assert.equal(repair.reason, reason)
    assert.ok(zhPages.projects.accessReasons[repair.labelKey], `missing zh reason: ${reason}`)
    assert.ok(enPages.projects.accessReasons[repair.labelKey], `missing en reason: ${reason}`)
    assert.ok(zhPages.projects.accessHints[repair.hintKey], `missing zh hint: ${reason}`)
    assert.ok(enPages.projects.accessHints[repair.hintKey], `missing en hint: ${reason}`)
    assert.ok(zhPages.projects.repairActions[repair.action.kind], `missing zh action: ${repair.action.kind}`)
    assert.ok(enPages.projects.repairActions[repair.action.kind], `missing en action: ${repair.action.kind}`)
  }

  assert.deepEqual(m.accessReasonRepair("node_exec_disabled", "nod_mbp").action, {
    kind: "node_access",
    href: "#/devices/nodes/nod_mbp/access",
  })
  assert.deepEqual(m.accessReasonRepair("node_offline", "nod_mbp").action, {
    kind: "node_overview",
    href: "#/devices/nodes/nod_mbp",
  })
  assert.deepEqual(m.accessReasonRepair("unsupported_node", "nod_mbp").action, {
    kind: "node_version",
    href: "#/devices/nodes/nod_mbp/version",
  })
  assert.equal(m.accessReasonRepair("repo_not_found", "nod_mbp", "directory").action.kind, "edit_path")
  assert.equal(m.accessReasonRepair("repo_not_found", "nod_mbp", "remote_git").action.kind, "edit_remote")
  assert.equal(m.accessReasonRepair("remote_missing", "nod_mbp", "remote_git").action.kind, "edit_remote")
})

test("browseErrorRepair directs remote 403/409/503 errors to the exact Node repair tab", () => {
  assert.deepEqual(m.browseErrorRepair({ status: 403 }, "nod_mbp"), {
    kind: "node_access",
    href: "#/devices/nodes/nod_mbp/access",
  })
  assert.deepEqual(m.browseErrorRepair({ status: 409 }, "nod_mbp"), {
    kind: "node_version",
    href: "#/devices/nodes/nod_mbp/version",
  })
  assert.deepEqual(m.browseErrorRepair({ status: 503 }, "nod_mbp"), {
    kind: "node_overview",
    href: "#/devices/nodes/nod_mbp",
  })
  assert.equal(m.browseErrorRepair({ status: 403 }, "hub"), null)
  assert.equal(m.browseErrorRepair({ status: 403 }, "local"), null)
  assert.equal(m.browseErrorRepair({ status: 400 }, "nod_mbp"), null)
})

test("extractProjectAccessFailure preserves typed access refusal fields and falls back safely", () => {
  const structured = m.extractProjectAccessFailure({
    message: "access denied",
    status: 409,
    accessStatus: "denied",
    accessReason: "node_exec_disabled",
    accessDetail: "policy.exec=false",
  })
  assert.deepEqual(structured, {
    message: "access denied",
    status: 409,
    accessStatus: "denied",
    accessReason: "node_exec_disabled",
    accessDetail: "policy.exec=false",
  })

  const generic = m.extractProjectAccessFailure(new Error("network down"))
  assert.equal(generic.message, "network down")
  assert.equal(generic.accessReason, undefined)
})

test("nodeSelectableForCreate enables healthy remote Nodes and reports exact refusal reasons", () => {
  const base = (more = {}) => ({
    node_id: "nod_mbp",
    name: "HOME-MBP",
    fingerprint: "fp",
    state: "active",
    linked: true,
    local: false,
    ...more,
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ local: true, linked: false })), { selectable: true })
  assert.deepEqual(m.nodeSelectableForCreate(base()), { selectable: true })
  assert.deepEqual(m.nodeSelectableForCreate(base({ state: "pending" })), {
    selectable: false,
    reason: "pending",
    repairHref: "#/devices/nodes/nod_mbp",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ state: "paused" })), {
    selectable: false,
    reason: "paused",
    repairHref: "#/devices/nodes/nod_mbp",
  })
  assert.deepEqual(m.nodeSelectableForCreate(base({ linked: false })), {
    selectable: false,
    reason: "offline",
    repairHref: "#/devices/nodes/nod_mbp",
  })
  assert.deepEqual(
    m.nodeSelectableForCreate(base({ host: { os: "macos", arch: "aarch64", policy: { policy: { exec: false }, configurable: true } } })),
    {
      selectable: false,
      reason: "exec_disabled",
      repairHref: "#/devices/nodes/nod_mbp/access",
    },
  )
})

test("defaultBindMode and nameFromRemoteUrl handle portable Git and directory projects", () => {
  assert.equal(m.defaultBindMode({ path: "", remote_url: "https://github.com/org/demo.git" }, false), "remote_git")
  assert.equal(m.defaultBindMode({ path: "/srv/demo", remote_url: "https://github.com/org/demo.git" }, false), "directory")
  assert.equal(m.defaultBindMode({ path: "", remote_url: "https://github.com/org/demo.git" }, true), "directory")
  assert.equal(m.defaultBindMode({ path: "/srv/demo", remote_url: null }, false, "remote_git"), "remote_git")

  assert.equal(m.nameFromRemoteUrl("https://github.com/Infranite/steve.git"), "steve")
  assert.equal(m.nameFromRemoteUrl("git@github.com:Infranite/my-app.git/"), "my-app")
  assert.equal(m.nameFromRemoteUrl("   "), "")
  assert.equal(m.nameFromRemoteUrl("https://example.com/org/" + "a".repeat(60) + ".git"), "a".repeat(40))
})
