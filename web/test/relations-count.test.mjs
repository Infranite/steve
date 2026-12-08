import assert from "node:assert/strict"
import { test } from "node:test"
import { totalItemRelations } from "../src/item-workbench/relations-count.ts"

const baseItem = {
  id: "ST-1",
  t: "示例事项",
  b: "dev",
  st: "run",
  source: "chat",
  src: ["对话", "chat"],
  ws: "默认",
  project: null,
  up: "刚刚",
  acc: "继承",
  awaitingDecision: false,
  hasQueued: false,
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
  branch: null,
  cwd: null,
  projNext: false,
  detail: false,
  dependents: [],
  created: 0,
  updated: 0,
}

test("totalItemRelations agrees across list snapshot and hydrated detail views", () => {
  const dep = { id: "ST-9" }
  const listItem = { ...baseItem, detail: false, deps: ["ST-2"], relationsCount: 3 }
  const detailItem = {
    ...baseItem,
    detail: true,
    deps: ["ST-2"],
    relations: [
      { item_id: "ST-2", kind: "blocks", source: "manual", created: 1 },
      { item_id: "ST-3", kind: "relates", source: "manual", created: 2 },
      { item_id: "ST-4", kind: "from", source: "structured", created: 3 },
    ],
    relationsCount: 3,
  }
  assert.equal(totalItemRelations(listItem, [dep]), 4)
  assert.equal(totalItemRelations(detailItem, [dep]), 4)
})

test("totalItemRelations counts fallback deps when list relationsCount is omitted and deduplicates detail blocks", () => {
  const listFallback = { ...baseItem, detail: false, deps: ["ST-2", "ST-3"] }
  assert.equal(totalItemRelations(listFallback, []), 2)

  const detailDup = {
    ...baseItem,
    detail: true,
    deps: ["ST-2"],
    relations: [
      { item_id: "ST-2", kind: "blocks", source: "structured", created: 1 },
      { item_id: "ST-5", kind: "from", source: "manual", created: 2 },
    ],
  }
  assert.equal(totalItemRelations(detailDup, [{ id: "ST-6" }, { id: "ST-7" }]), 4)
  assert.equal(totalItemRelations(null, [{ id: "ST-6" }]), 1)
})
