import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import ts from "typescript"

const displaySrc = readFileSync(new URL("../src/data/steve-tool-display.ts", import.meta.url), "utf8")
const displayCode = ts.transpileModule(displaySrc, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 },
}).outputText
const displayMod = {}
runInNewContext(displayCode, { exports: displayMod })

const src = readFileSync(new URL("../src/data/transcript-model.ts", import.meta.url), "utf8")
const code = ts.transpileModule(src, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 },
}).outputText
const tm = {}
runInNewContext(code, {
  exports: tm,
  require: (id) => {
    if (id === "../i18n") return { __esModule: true, default: { language: "en", getResource: () => undefined, t: (k) => k }, t: (k) => k }
    if (id === "./steve-tool-display" || id === "./steve-tool-display.ts") return displayMod
    throw new Error(`Unexpected require(${id})`)
  },
})

function sampleEvents() {
  const t0 = 1_700_000_000_000
  return [
    { seq: 1, ts: t0, kind: "user", data: { text: "Check module", via: "me" } },
    { seq: 2, ts: t0 + 10, kind: "text", data: { role: "thought", text: "Looking " } },
    { seq: 3, ts: t0 + 20, kind: "text", data: { role: "thought", text: "at files" } },
    { seq: 4, ts: t0 + 30, kind: "tool", data: { tool: { id: "c1", origin: "harness", name: "Edit", category: "edit", target: "a.ts", phase: "running" } } },
    { seq: 5, ts: t0 + 40, kind: "subtask", data: { subtask: { id: "sub1", title: "Sub", status: "running" } } },
    { seq: 6, ts: t0 + 50, kind: "tool", data: { tool: { id: "c1", origin: "harness", name: "Edit", category: "edit", target: "a.ts", phase: "succeeded", duration_ms: 20, result: [{ type: "diff", path: "a.ts", old: "x", new: "x\ny", added: 1, removed: 0 }] } } },
    { seq: 7, ts: t0 + 60, kind: "text", data: { role: "assistant", text: "First narration " } },
    { seq: 8, ts: t0 + 70, kind: "tool", data: { tool: { id: "c2", origin: "harness", name: "Read", category: "read", target: "b.ts", phase: "running" } } },
    { seq: 9, ts: t0 + 80, kind: "system", data: { text: "checkpoint" } },
    // Late tool update for c2 across a system boundary exercises the segment rebuild path
    { seq: 10, ts: t0 + 90, kind: "tool", data: { tool: { id: "c2", origin: "harness", name: "Read", category: "read", target: "b.ts", phase: "succeeded", result: [{ type: "text", text: "ok" }] } } },
    { seq: 11, ts: t0 + 100, kind: "subtask", data: { subtask: { id: "sub1", title: "Sub", status: "done" } } },
    { seq: 12, ts: t0 + 110, kind: "text", data: { role: "thought", text: "Summarizing" } },
    { seq: 13, ts: t0 + 120, kind: "text", data: { role: "assistant", text: "Answer " } },
    { seq: 14, ts: t0 + 130, kind: "text", data: { role: "assistant", text: "part 2 " } },
    { seq: 15, ts: t0 + 140, kind: "text", data: { role: "assistant", text: "part 3" } },
    { seq: 16, ts: t0 + 150, kind: "turn_end", data: { stopReason: "end_turn" } },
  ]
}

test("appendEvents matches mapTurns identically whether streamed one-by-one or in batches", () => {
  const all = sampleEvents()
  const bulk = tm.mapTurns(all)

  // One event per batch
  let one = { turns: tm.mapTurns(all.slice(0, 1)), oldest: null, newest: all[0].seq }
  for (let i = 1; i < all.length; i++) one = tm.appendEvents(one, [all[i]])

  // Batches of 3
  let three = { turns: tm.mapTurns(all.slice(0, 1)), oldest: null, newest: all[0].seq }
  for (let i = 1; i < all.length; i += 3) three = tm.appendEvents(three, all.slice(i, i + 3))

  const snap = (turns) => JSON.parse(JSON.stringify(turns.map(({ start, ev, seqs, ends, ts, rows }) => ({ start, ev, seqs, ends, ts, rows }))))
  assert.deepEqual(snap(one.turns), snap(bulk))
  assert.deepEqual(snap(three.turns), snap(bulk))
  // Cross-check against standalone segmentsOf reference
  assert.deepEqual(JSON.parse(JSON.stringify(one.turns[0].rows)), JSON.parse(JSON.stringify(tm.segmentsOf(one.turns[0]))))
})

test("streaming assistant tokens preserves earlier Seg identities including the preceding work block", () => {
  const t0 = 1_700_000_000_000
  const seed = [
    { seq: 1, ts: t0, kind: "user", data: { text: "Write answer", via: "me" } },
    { seq: 2, ts: t0 + 10, kind: "text", data: { role: "thought", text: "Thinking" } },
    { seq: 3, ts: t0 + 20, kind: "tool", data: { tool: { id: "c1", origin: "harness", name: "Read", category: "read", target: "a.ts", phase: "succeeded" } } },
    { seq: 4, ts: t0 + 30, kind: "text", data: { role: "assistant", text: "Start " } },
  ]
  let tr = { turns: tm.mapTurns(seed), oldest: null, newest: 4 }
  const userSeg = tr.turns[0].rows[0]
  const workSeg = tr.turns[0].rows[1]
  assert.equal(userSeg.t, "u")
  assert.equal(workSeg.t, "work")

  for (let seq = 5; seq <= 104; seq++) {
    tr = tm.appendEvents(tr, [{ seq, ts: t0 + seq * 10, kind: "text", data: { role: "assistant", text: `tok${seq} ` } }])
    assert.equal(tr.turns[0].rows[0], userSeg, `user seg identity preserved at seq ${seq}`)
    assert.equal(tr.turns[0].rows[1], workSeg, `work seg identity preserved at seq ${seq}`)
  }
  assert.equal(tr.turns[0].rows[2].t, "a")
  assert.ok(tr.turns[0].rows[2].evs[0][1].endsWith("tok104 "))
})

test("autoModeWarningOf tracks warning and stop escalation in the latest turn and clears on a new clean turn", () => {
  const t0 = 1_700_000_000_000
  const turn1 = [
    { seq: 1, ts: t0, kind: "user", data: { text: "Run checks", via: "me" } },
    {
      seq: 2,
      ts: t0 + 10,
      kind: "system",
      data: {
        code: "auto_mode_classifier_unavailable",
        severity: "warning",
        harness: "Sample Harness",
        stopped: false,
        text: "Sample Harness auto mode unavailable",
      },
    },
  ]
  let tr = { turns: tm.mapTurns(turn1), oldest: null, newest: 2 }
  assert.deepEqual(JSON.parse(JSON.stringify(tm.autoModeWarningOf(tr))), {
    code: "auto_mode_classifier_unavailable",
    harness: "Sample Harness",
    stopped: false,
    text: "Sample Harness auto mode unavailable",
  })

  // Escalating to stopped inside the same turn upgrades the warning selector
  tr = tm.appendEvents(tr, [
    {
      seq: 3,
      ts: t0 + 20,
      kind: "system",
      data: {
        code: "auto_mode_classifier_unavailable",
        severity: "error",
        harness: "Sample Harness",
        stopped: true,
        text: "Sample Harness auto mode stopped",
      },
    },
    { seq: 4, ts: t0 + 30, kind: "turn_end", data: { stopReason: "end_turn" } },
  ])
  assert.equal(tm.autoModeWarningOf(tr)?.stopped, true)

  // Starting a fresh turn without the warning clears the active banner while preserving earlier turn rows
  tr = tm.appendEvents(tr, [
    { seq: 5, ts: t0 + 40, kind: "user", data: { text: "Retry", via: "me" } },
    { seq: 6, ts: t0 + 50, kind: "text", data: { role: "assistant", text: "All good" } },
  ])
  assert.equal(tm.autoModeWarningOf(tr), null)
  assert.equal(tr.turns[0].ev[1][2], "auto_mode_classifier_unavailable")
})

test("multi-file tool diffs keep per-file attribution and skip 0/0 no-ops consistently across bulk, streaming, and segmentsOf", () => {
  const t0 = 1_700_000_000_000
  const all = [
    { seq: 1, ts: t0, kind: "user", data: { text: "Patch files", via: "me" } },
    {
      seq: 2,
      ts: t0 + 10,
      kind: "tool",
      data: {
        tool: {
          id: "patch1",
          origin: "harness",
          name: "ApplyPatch",
          category: "edit",
          target: "src/a.ts",
          phase: "succeeded",
          result: [
            { type: "diff", path: "src/a.ts", old: "old a", new: "new a1\nnew a2", added: 2, removed: 1 },
            { type: "diff", path: "src/b.ts", old: "", new: "b1\nb2\nb3\nb4\nb5", added: 5, removed: 0 },
            { type: "diff", path: "src/a.ts", old: "x\ny", new: "x1\nx2", added: 2, removed: 2 },
            { type: "diff", path: "src/noop.ts", old: "", new: "", added: 0, removed: 0 },
          ],
        },
      },
    },
    {
      seq: 3,
      ts: t0 + 20,
      kind: "tool",
      data: {
        tool: {
          id: "del1",
          origin: "harness",
          name: "Edit",
          category: "edit",
          target: "src/del.ts",
          phase: "succeeded",
          result: [
            { type: "diff", path: "src/del.ts", old: "gone", new: "", added: 0, removed: 1 },
          ],
        },
      },
    },
    { seq: 4, ts: t0 + 30, kind: "turn_end", data: { stopReason: "end_turn" } },
  ]

  const bulk = tm.mapTurns(all)
  let one = { turns: tm.mapTurns(all.slice(0, 1)), oldest: null, newest: all[0].seq }
  for (let i = 1; i < all.length; i++) one = tm.appendEvents(one, [all[i]])
  let two = { turns: tm.mapTurns(all.slice(0, 2)), oldest: null, newest: all[1].seq }
  two = tm.appendEvents(two, all.slice(2))

  const snap = (turns) => JSON.parse(JSON.stringify(turns.map(({ rows }) => rows)))
  assert.deepEqual(snap(one.turns), snap(bulk))
  assert.deepEqual(snap(two.turns), snap(bulk))
  assert.deepEqual(snap([{ rows: tm.segmentsOf(one.turns[0]) }]), snap(bulk))

  const filesRow = bulk[0].rows.find((r) => r.t === "files")
  assert.deepEqual(JSON.parse(JSON.stringify(filesRow?.files)), [
    ["src/a.ts", 4, 3],
    ["src/b.ts", 5, 0],
    ["src/del.ts", 0, 1],
  ])
  const delTuple = bulk[0].ev[2]
  assert.equal(delTuple[4], "- gone")
})

test("0/0 no-op edits do not emit a files summary row", () => {
  const t0 = 1_700_000_000_000
  const events = [
    { seq: 1, ts: t0, kind: "user", data: { text: "Noop", via: "me" } },
    {
      seq: 2,
      ts: t0 + 10,
      kind: "tool",
      data: {
        tool: {
          id: "n1",
          origin: "harness",
          name: "Edit",
          category: "edit",
          target: "src/same.ts",
          phase: "succeeded",
          result: [{ type: "diff", path: "src/same.ts", old: "", new: "", added: 0, removed: 0 }],
        },
      },
    },
    { seq: 3, ts: t0 + 20, kind: "turn_end", data: { stopReason: "end_turn" } },
  ]
  const turns = tm.mapTurns(events)
  assert.equal(turns[0].rows.some((r) => r.t === "files"), false)
  assert.equal(tm.segmentsOf(turns[0]).some((r) => r.t === "files"), false)
})

test("a folded turn names at most two counts: changed files, failures, then commands, in their usual order", () => {
  const all = [["sub", "11 subtasks"], ["run", "104 commands"], ["read", "131 files read"], ["changed", "23 files changed"], ["other", "25 other"], ["thought", "112 thoughts"], ["failed", "1 failed"]]
  assert.deepEqual(tm.workSummaryOf(all), ["23 files changed", "1 failed"])
  // nothing changed or failed: commands before subtasks
  assert.deepEqual(tm.workSummaryOf([["sub", "2 subtasks"], ["run", "4 commands"], ["read", "3 read"]]), ["2 subtasks", "4 commands"])
  assert.deepEqual(tm.workSummaryOf([["run", "4 commands"], ["changed", "1 file changed"]]), ["4 commands", "1 file changed"])
  // whatever there is, when it is little
  assert.deepEqual(tm.workSummaryOf([["thought", "1 thought"]]), ["1 thought"])
  assert.deepEqual(tm.workSummaryOf([["failed", "2 failed"]]), ["2 failed"])
  assert.deepEqual(tm.workSummaryOf([]), [])
  assert.equal(tm.WORK_SUMMARY_MAX, 2)
})

test("steve_tool_call gateway tool events unwrap to real tool and description without Steve · Steve", () => {
  const t0 = 1_700_000_000_000
  const turns = tm.mapTurns([
    { seq: 1, ts: t0, kind: "user", data: { text: "Run digest", via: "me" } },
    {
      seq: 2,
      ts: t0 + 10,
      kind: "tool",
      data: {
        tool: {
          id: "sg1",
          origin: "steve",
          name: "steve_tool_call",
          category: "read",
          target: "Steve",
          action: { type: "tool", args: { name: "mcp_steve_steve_digest_read", arguments: { packet: "pkt_55", chunk: 3 } } },
          phase: "succeeded",
        },
      },
    },
    { seq: 3, ts: t0 + 20, kind: "turn_end", data: { stopReason: "end_turn" } },
  ])
  const tuple = turns[0].ev.find((e) => e[0] === "tool")
  assert.ok(tuple, "tool tuple must be emitted")
  assert.equal(tuple[0], "tool")
  assert.equal(tuple[1], "steve")
  assert.notEqual(tuple[2], "Steve")
  assert.equal(tuple[3], "pkt_55 #3")
  assert.equal(tuple[9], "steve_digest_read")
})
