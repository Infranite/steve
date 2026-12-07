import assert from "node:assert/strict"
import test from "node:test"
import {
  adminNodeActions,
  adminNodeOwnerLabel,
  adminNodeStatus,
  sortAdminNodes,
} from "../src/hub-admin-nodes-model.ts"

test("adminNodeStatus maps state + link flag consistently", () => {
  assert.equal(adminNodeStatus({ state: "revoked", linked: false }), "revoked")
  assert.equal(adminNodeStatus({ state: "paused", linked: true }), "paused")
  assert.equal(adminNodeStatus({ state: "pending", linked: false }), "pending")
  assert.equal(adminNodeStatus({ state: "active", linked: true }), "online")
  assert.equal(adminNodeStatus({ state: "active", linked: false }), "offline")
})

test("adminNodeActions disables actions on local and revoked nodes", () => {
  assert.deepEqual(adminNodeActions({ local: true, state: "active" }), [])
  assert.deepEqual(adminNodeActions({ local: true, state: "paused" }), [])
  assert.deepEqual(adminNodeActions({ local: false, state: "active" }), ["pause", "revoke"])
  assert.deepEqual(adminNodeActions({ local: false, state: "paused" }), ["resume", "revoke"])
  assert.deepEqual(adminNodeActions({ local: false, state: "pending" }), ["revoke"])
  assert.deepEqual(adminNodeActions({ local: false, state: "revoked" }), [])
})

test("adminNodeOwnerLabel formats hub owner, named member, and falls back to unnamed (never raw id)", () => {
  const labels = { systemOwner: "这台 Hub", unnamed: "未命名成员" }
  assert.equal(
    adminNodeOwnerLabel({ owner_kind: "hub", owner_name: null }, labels),
    "这台 Hub",
  )
  assert.equal(
    adminNodeOwnerLabel({ owner_kind: "user", owner_name: "王磊" }, labels),
    "王磊",
  )
  assert.equal(
    adminNodeOwnerLabel({ owner_kind: "user", owner_name: null }, labels),
    "未命名成员",
  )
  assert.equal(
    adminNodeOwnerLabel({ owner_kind: "user", owner_name: "   " }, labels),
    "未命名成员",
  )
})

test("sortAdminNodes puts built-in local node first and revoked nodes last", () => {
  const sorted = sortAdminNodes([
    { node_id: "n_revoked", local: false, state: "revoked", created: 10 },
    { node_id: "n_remote_b", local: false, state: "active", created: 200 },
    { node_id: "n_remote_a", local: false, state: "paused", created: 100 },
    { node_id: "local", local: true, state: "active", created: 500 },
  ])
  assert.deepEqual(
    sorted.map((n) => n.node_id),
    ["local", "n_remote_a", "n_remote_b", "n_revoked"],
  )
})
