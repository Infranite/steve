import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { runInNewContext } from "node:vm"
import ts from "typescript"

const src = readFileSync(new URL("../src/items-hierarchy.ts", import.meta.url), "utf8")
const compiled = ts.transpileModule(src, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 },
}).outputText

const mod = {}
runInNewContext(compiled, { exports: mod })
const {
  MAX_ITEM_HIERARCHY_DEPTH,
  buildItemHierarchy,
  excludeFoldedDigestChildren,
  groupHierarchyByStatus,
  isDigestBatchItem,
  isDigestParentItem,
  isFoldedDigestChild,
  isWorkflowChildItem,
  parentSubscriptionId,
} = mod

const makeItem = (id, parentId = null, src = ["", "chat"]) => ({
  id,
  t: `Item ${id}`,
  b: "dev",
  st: "run",
  src,
  ws: "default",
  project: null,
  up: "10:00",
  acc: "inherit",
  goals: [],
  progress: "",
  rounds: [],
  waits: [],
  ss: [],
  tl: [],
  outs: [],
  anns: [],
  q: [],
  qs: null,
  parent: parentId ? { item: parentId } : null,
  branch: null,
  cwd: null,
  detail: false,
  dependents: [],
  created: 1,
  updated: 1,
})

test("buildItemHierarchy nests visible children under visible parents and preserves sort order", () => {
  const items = [
    makeItem("ST-10"),
    makeItem("ST-12", "ST-10"),
    makeItem("ST-20"),
    makeItem("ST-11", "ST-10"),
    makeItem("ST-31", "ST-999"),
  ]
  const rows = structuredClone(buildItemHierarchy(items, new Set()))
  assert.deepEqual(
    rows.map((r) => [r.id, r.depth, r.descendantCount, r.nestedUnderParent]),
    [
      ["ST-10", 0, 2, false],
      ["ST-12", 1, 0, true],
      ["ST-11", 1, 0, true],
      ["ST-20", 0, 0, false],
      ["ST-31", 0, 0, false],
    ],
  )
})

test("buildItemHierarchy clamps indentation depth at MAX_ITEM_HIERARCHY_DEPTH while tracking full descendantCount", () => {
  const items = [
    makeItem("ST-1"),
    makeItem("ST-2", "ST-1"),
    makeItem("ST-3", "ST-2"),
    makeItem("ST-4", "ST-3"),
    makeItem("ST-5", "ST-4"),
    makeItem("ST-6", "ST-5"),
  ]
  const rows = structuredClone(buildItemHierarchy(items, new Set()))
  assert.deepEqual(
    rows.map((r) => [r.id, r.depth, r.descendantCount, r.nestedUnderParent]),
    [
      ["ST-1", 0, 5, false],
      ["ST-2", 1, 4, true],
      ["ST-3", 2, 3, true],
      ["ST-4", 3, 2, true],
      ["ST-5", MAX_ITEM_HIERARCHY_DEPTH, 1, true],
      ["ST-6", MAX_ITEM_HIERARCHY_DEPTH, 0, true],
    ],
  )
})

test("buildItemHierarchy hides descendants of collapsed parents and restores on expand", () => {
  const items = [
    makeItem("ST-1"),
    makeItem("ST-2", "ST-1"),
    makeItem("ST-3", "ST-2"),
    makeItem("ST-4"),
  ]
  const collapsed = structuredClone(buildItemHierarchy(items, new Set(["ST-1"])))
  assert.deepEqual(
    collapsed.map((r) => [r.id, r.collapsed, r.descendantCount]),
    [
      ["ST-1", true, 2],
      ["ST-4", false, 0],
    ],
  )

  const subCollapsed = structuredClone(buildItemHierarchy(items, new Set(["ST-2"])))
  assert.deepEqual(
    subCollapsed.map((r) => [r.id, r.depth, r.collapsed, r.descendantCount]),
    [
      ["ST-1", 0, false, 2],
      ["ST-2", 1, true, 1],
      ["ST-4", 0, false, 0],
    ],
  )
})

test("buildItemHierarchy breaks self, 2-node, and 3-node cycles deterministically without losing rows", () => {
  const selfCycle = structuredClone(buildItemHierarchy([makeItem("ST-1", "ST-1")], new Set()))
  assert.deepEqual(selfCycle.map((r) => [r.id, r.depth, r.nestedUnderParent]), [["ST-1", 0, false]])

  const twoCycle = structuredClone(
    buildItemHierarchy([makeItem("ST-10", "ST-11"), makeItem("ST-11", "ST-10")], new Set()),
  )
  assert.deepEqual(
    twoCycle.map((r) => [r.id, r.depth, r.nestedUnderParent]),
    [
      ["ST-10", 0, false],
      ["ST-11", 1, true],
    ],
  )

  const threeCycle = structuredClone(
    buildItemHierarchy(
      [makeItem("ST-1", "ST-3"), makeItem("ST-2", "ST-1"), makeItem("ST-3", "ST-2"), makeItem("ST-4")],
      new Set(),
    ),
  )
  assert.deepEqual(
    threeCycle.map((r) => [r.id, r.depth]),
    [
      ["ST-1", 0],
      ["ST-2", 1],
      ["ST-3", 2],
      ["ST-4", 0],
    ],
  )
})

test("isWorkflowChildItem distinguishes workflow subtasks from manual forks", () => {
  assert.equal(isWorkflowChildItem({ src: ["workflow", "script"] }), true)
  assert.equal(isWorkflowChildItem({ src: ["script", "script"] }), true)
  assert.equal(isWorkflowChildItem({ src: ["", "workflow"] }), true)
  assert.equal(isWorkflowChildItem({ src: ["workflow", "chat"] }), false)
  assert.equal(isWorkflowChildItem({ src: ["", "fork"] }), false)
  assert.equal(isWorkflowChildItem({ src: ["", "chat"] }), false)
})

test("parentSubscriptionId returns parent ID only when parent link can render", () => {
  assert.equal(parentSubscriptionId("ST-304", { closed: false, nestedUnderParent: false }), "ST-304")
  assert.equal(parentSubscriptionId("ST-304", { closed: true, nestedUnderParent: false }), null)
  assert.equal(parentSubscriptionId("ST-304", { closed: false, nestedUnderParent: true }), null)
  assert.equal(parentSubscriptionId(null, { closed: false, nestedUnderParent: false }), null)
  assert.equal(parentSubscriptionId(undefined, { closed: false, nestedUnderParent: false }), null)
  assert.equal(parentSubscriptionId("", { closed: false, nestedUnderParent: false }), null)
})

test("ViewTable entity subscription wakes on late parent arrival and rename while child view reference is unchanged", async () => {
  const { ViewTable } = await import("../src/data/table.ts")
  const table = new ViewTable()
  const childView = { id: "ST-244", archived: false, title: "子任务", parent: { item: "ST-304" } }
  const unrelatedView = { id: "ST-999", archived: false, title: "无关事项" }
  table.mergeSnapshot(1, { item: [childView, unrelatedView] })

  const parentSubId = parentSubscriptionId(childView.parent.item, { closed: false, nestedUnderParent: false })
  assert.equal(parentSubId, "ST-304")

  let hits = 0
  const unsub = table.subscribeEntity("item", parentSubId, () => {
    hits++
  })

  // Unrelated item changes do not wake parent subscription and child view keeps identity
  table.mergePatch(2, [{ type: "item", op: "upsert", id: "ST-999", view: { ...unrelatedView, title: "无关事项更新" } }])
  assert.equal(hits, 0)
  assert.equal(table.viewOf("item", "ST-244"), childView)
  assert.equal(table.viewOf("item", "ST-304"), undefined)

  // Late parent arrival wakes subscription with parent title while child view identity stays unchanged
  table.mergePatch(3, [{ type: "item", op: "upsert", id: "ST-304", view: { id: "ST-304", archived: false, title: "延迟父事项" } }])
  assert.equal(hits, 1)
  assert.equal(table.viewOf("item", "ST-304")?.title, "延迟父事项")
  assert.equal(table.viewOf("item", "ST-244"), childView)

  // Parent rename wakes subscription again while child view identity stays unchanged
  table.mergePatch(4, [{ type: "item", op: "upsert", id: "ST-304", view: { id: "ST-304", archived: false, title: "父事项新标题" } }])
  assert.equal(hits, 2)
  assert.equal(table.viewOf("item", "ST-304")?.title, "父事项新标题")
  assert.equal(table.viewOf("item", "ST-244"), childView)

  unsub()
})

test("groupHierarchyByStatus folds cross-status digest batch children under collapsed-by-default parent", () => {
  const parent = { ...makeItem("ST-500", null, ["整理", "digest_parent"]), st: "run" }
  const batch1 = { ...makeItem("ST-501", "ST-500", ["整理批次", "digest_batch"]), st: "done" }
  const batch2 = { ...makeItem("ST-502", "ST-500", ["整理批次", "digest_batch"]), st: "fail" }
  const batch3 = { ...makeItem("ST-503", "ST-500", ["整理批次", "digest_batch"]), st: "run" }
  const standalone = { ...makeItem("ST-504", null, ["chat", "chat"]), st: "done" }
  const items = [parent, batch1, batch2, batch3, standalone]

  assert.equal(isDigestParentItem(parent), true)
  assert.equal(isDigestBatchItem(batch1), true)
  assert.equal(isFoldedDigestChild(batch1, new Map([["ST-500", parent]])), true)
  assert.deepEqual(
    excludeFoldedDigestChildren(items).map((x) => x.id),
    ["ST-500", "ST-504"],
  )

  const collapsedBuckets = groupHierarchyByStatus(items, new Set(), new Set(), (x) => x.st)
  assert.deepEqual(
    structuredClone((collapsedBuckets.get("run") ?? []).map((tree) => tree.map((r) => [r.id, r.collapsed, r.descendantCount]))),
    [[["ST-500", true, 3]]],
  )
  assert.deepEqual(
    structuredClone((collapsedBuckets.get("done") ?? []).map((tree) => tree.map((r) => r.id))),
    [["ST-504"]],
  )
  assert.equal(collapsedBuckets.has("fail"), false, "failed digest batch stays folded under active parent")

  const expandedBuckets = groupHierarchyByStatus(items, new Set(), new Set(["ST-500"]), (x) => x.st)
  assert.deepEqual(
    structuredClone((expandedBuckets.get("run") ?? []).map((tree) => tree.map((r) => [r.id, r.depth, r.collapsed]))),
    [
      [
        ["ST-500", 0, false],
        ["ST-501", 1, false],
        ["ST-502", 1, false],
        ["ST-503", 1, false],
      ],
    ],
  )
})

test("groupHierarchyByStatus keeps non-digest cross-status workflow children in their own status buckets", () => {
  const wfParent = { ...makeItem("ST-240", null, ["workflow", "script"]), st: "run" }
  const wfRunChild = { ...makeItem("ST-242", "ST-240", ["workflow", "script"]), st: "run" }
  const wfPauseChild = { ...makeItem("ST-243", "ST-240", ["workflow", "script"]), st: "pause" }

  const buckets = groupHierarchyByStatus([wfParent, wfRunChild, wfPauseChild], new Set(), new Set(), (x) => x.st)
  assert.deepEqual(
    structuredClone((buckets.get("run") ?? []).map((tree) => tree.map((r) => [r.id, r.depth, r.descendantCount]))),
    [
      [
        ["ST-240", 0, 1],
        ["ST-242", 1, 0],
      ],
    ],
  )
  assert.deepEqual(
    structuredClone((buckets.get("pause") ?? []).map((tree) => tree.map((r) => [r.id, r.depth, r.descendantCount]))),
    [[["ST-243", 0, 0]]],
  )
})
