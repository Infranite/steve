import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { runInNewContext } from "node:vm"
import ts from "typescript"
import {
  COMPLETED_SUBTASKS_VISIBLE_MAX,
  formatSubtaskUsageItems,
  hasReportedSubtaskUsage,
  partitionFoldableSubtasks,
  runGuardedCancel,
} from "../src/components/subtask-display.ts"

const root = new URL("..", import.meta.url).pathname
const steveToolDisplayCode = ts.transpileModule(
  readFileSync(join(root, "src/data/steve-tool-display.ts"), "utf8"),
  { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } },
).outputText
const steveToolDisplayExports = {}
runInNewContext(steveToolDisplayCode, { exports: steveToolDisplayExports })
const srcPath = join(root, "src/data/transcript-model.ts")
const code = ts.transpileModule(readFileSync(srcPath, "utf8"), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText
const exportsObj = {}
runInNewContext(code, {
  exports: exportsObj,
  require: (id) => {
    if (id === "./steve-tool-display") return steveToolDisplayExports
    if (id === "../i18n") {
      const t = (k) => k
      return { __esModule: true, default: { language: "en", getResource: () => undefined, t }, t }
    }
    throw new Error(`unexpected import: ${id}`)
  },
})
const {
  activeSubtasksOf,
  mapTurns,
  mergeSessionBlockSubtasks,
  partitionWork,
  sessionSubtasksEqual,
  sessionSubtasksOf,
  subtaskOf,
  subtaskTimes,
  toolDurationMs,
  toolId,
  toolParent,
} = exportsObj

const ev = (seq, ts, kind, data) => ({ seq, ts, kind, data })

test("subtask events update in place, preserve timestamps, nest child tools, and hide duplicate launcher rows", () => {
  const events = [
    ev(1, 1000, "user", { text: "check repo", via: "me" }),
    ev(2, 1100, "tool", { tool: { id: "call-sub", origin: "harness", name: "subagent", category: "other", title: "subagent", phase: "running" } }),
    ev(3, 1110, "subtask", { subtask: { id: "call-sub", origin: "subagent", status: "running", title: "Audit auth", actor: "reviewer", can_cancel: true } }),
    ev(4, 1200, "tool", { tool: { id: "child-read", parent: "call-sub", origin: "harness", name: "Read", category: "read", title: "Read auth.rs", target: "auth.rs", phase: "succeeded", duration_ms: 85 } }),
    ev(5, 1300, "subtask", { subtask: { id: "bg-1", origin: "background_task", status: "running", title: "Run cargo test", actor: "Bash", can_cancel: false } }),
    ev(6, 1800, "subtask", { subtask: { id: "call-sub", origin: "subagent", status: "done", title: "Audit auth", actor: "reviewer", can_cancel: false, duration_ms: 690, summary: "No issues found", usage: { input: 400, output: 120, cost: { decimal: "0.004", currency: "USD" } } } }),
  ]

  const turns = mapTurns(events)
  assert.equal(turns.length, 1)
  const work = turns[0].rows.find((r) => r.t === "work")
  assert.ok(work, "expected work segment containing subtasks")

  const part = partitionWork(work.evs)
  assert.deepEqual(Array.from(part.subtaskIds).sort(), ["bg-1", "call-sub"])
  // Launcher tool `call-sub` and child tool `child-read` are not duplicated at root level
  const rootSubIds = Array.from(part.rootIndices).map((i) => subtaskOf(work.evs[i])?.id).filter(Boolean)
  assert.deepEqual(rootSubIds, ["call-sub", "bg-1"])
  const rootToolIds = Array.from(part.rootIndices).map((i) => toolId(work.evs[i])).filter(Boolean)
  assert.deepEqual(rootToolIds, [])

  // Child tool is nested under `call-sub` and preserves parent + duration_ms
  const childIndices = Array.from(part.childrenBySubtask.get("call-sub") ?? [])
  assert.equal(childIndices.length, 1)
  const childEv = work.evs[childIndices[0]]
  assert.equal(toolId(childEv), "child-read")
  assert.equal(toolParent(childEv), "call-sub")
  assert.equal(toolDurationMs(childEv), 85)

  // In-place update preserved started=1110, recorded ended=1800, and tracked latest updated=1800
  const subEv = work.evs[part.rootIndices[0]]
  assert.equal(subtaskOf(subEv)?.status, "done")
  assert.equal(subtaskOf(subEv)?.usage?.output, 120)
  assert.deepEqual({ ...subtaskTimes(subEv) }, { started: 1110, ended: 1800, updated: 1800 })

  // Only `bg-1` remains active for the header RunningNow capsule
  const active = activeSubtasksOf({ turns, oldest: null, newest: 6 })
  assert.equal(active.length, 1)
  assert.equal(active[0].subtask.id, "bg-1")
  assert.equal(active[0].subtask.can_cancel, false)
})

test("activeSubtasksOf clears after turn_end even when an earlier subtask stayed running (#223)", () => {
  const closedTurnEvents = [
    ev(1, 1000, "user", { text: "inspect repo", via: "me" }),
    ev(2, 1100, "subtask", { subtask: { id: "sub-stale", origin: "subagent", status: "running", title: "researcher" } }),
    ev(3, 1200, "text", { role: "assistant", text: "finished" }),
    ev(4, 1300, "turn_end", { stopReason: "end_turn" }),
  ]
  const closedTurns = mapTurns(closedTurnEvents)
  assert.deepEqual([...activeSubtasksOf({ turns: closedTurns, oldest: null, newest: 4 })], [])

  const resumedTurnEvents = [
    ...closedTurnEvents,
    ev(5, 1400, "subtask", { subtask: { id: "sub-fresh", origin: "subagent", status: "running", title: "verifier", can_cancel: true } }),
  ]
  const resumedTurns = mapTurns(resumedTurnEvents)
  const freshActive = activeSubtasksOf({ turns: resumedTurns, oldest: null, newest: 5 })
  assert.equal(freshActive.length, 1)
  assert.equal(freshActive[0].subtask.id, "sub-fresh")
})

test("sessionSubtasksOf deduplicates by id, keeps earliest started_at, preserves reported usage, and avoids inventing unreported usage", () => {
  const events = [
    ev(1, 1000, "user", { text: "run checks", via: "me" }),
    ev(2, 1100, "subtask", {
      subtask: {
        id: "sub-u",
        origin: "subagent",
        status: "running",
        title: "Security audit",
        actor: "reviewer",
        usage: { input: 1200, output: 300, reasoning: 150, cost: { decimal: "0.0125", currency: "USD" } },
      },
    }),
    ev(3, 1500, "subtask", {
      subtask: {
        id: "sub-u",
        origin: "subagent",
        status: "done",
        title: "Security audit",
        summary: "Clean",
        duration_ms: 400,
      },
    }),
    ev(4, 1550, "turn_end", { stopReason: "end_turn" }),
    ev(5, 1560, "user", { text: "continue", via: "me" }),
    ev(6, 1570, "subtask", {
      subtask: {
        id: "sub-u",
        origin: "subagent",
        status: "done",
        title: "Subagent",
        duration_ms: 0,
      },
    }),
    ev(7, 1600, "subtask", {
      subtask: {
        id: "sub-no-usage",
        origin: "background_task",
        status: "done",
        title: "Run tests",
      },
    }),
  ]
  const turns = mapTurns(events)
  const summary = sessionSubtasksOf({ turns, oldest: null, newest: 7 })
  assert.equal(summary.length, 2)
  assert.equal(summary[0].id, "sub-u")
  assert.equal(summary[0].status, "done")
  assert.equal(summary[0].title, "Security audit")
  assert.equal(summary[0].actor, "reviewer")
  assert.equal(summary[0].summary, "Clean")
  assert.equal(summary[0].started_at, 1100)
  assert.equal(summary[0].duration_ms, 400)
  assert.equal(summary[0].usage?.input, 1200)
  assert.equal(summary[0].usage?.cost?.decimal, "0.0125")
  assert.equal(summary[1].id, "sub-no-usage")
  assert.equal(summary[1].usage, undefined)
})

test("partitionFoldableSubtasks folds completed beyond 3 while keeping active and failed visible, and usage helpers omit unreported data", () => {
  const items = [
    { id: "d1", status: "done" },
    { id: "r1", status: "running" },
    { id: "d2", status: "done" },
    { id: "f1", status: "failed" },
    { id: "d3", status: "cancelled" },
    { id: "d4", status: "done" },
    { id: "w1", status: "needs_you" },
  ]
  assert.equal(COMPLETED_SUBTASKS_VISIBLE_MAX, 3)
  const collapsed = partitionFoldableSubtasks(items, (x) => x.status, false)
  assert.equal(collapsed.hiddenCount, 1)
  assert.equal(collapsed.totalFoldable, 4)
  assert.deepEqual(collapsed.visible.map((x) => x.id), ["r1", "d2", "f1", "d3", "d4", "w1"])

  const expanded = partitionFoldableSubtasks(items, (x) => x.status, true)
  assert.equal(expanded.hiddenCount, 0)
  assert.equal(expanded.visible.length, items.length)

  assert.equal(hasReportedSubtaskUsage(undefined), false)
  assert.equal(hasReportedSubtaskUsage({}), false)
  assert.deepEqual(formatSubtaskUsageItems(undefined), [])
  assert.deepEqual(formatSubtaskUsageItems({}), [])

  assert.equal(hasReportedSubtaskUsage({ cost: { decimal: "   ", currency: "USD" } }), false)
  assert.deepEqual(formatSubtaskUsageItems({ cost: { decimal: "   ", currency: "USD" } }), [])
  assert.deepEqual(
    formatSubtaskUsageItems({ input: 500, cost: { decimal: "  ", currency: "USD" } }),
    [{ kind: "inTokens", n: "500" }],
  )
  assert.deepEqual(
    formatSubtaskUsageItems({ cost: { decimal: " 0.025 ", currency: "USD" } }),
    [{ kind: "cost", text: "$0.03" }],
  )

  assert.equal(hasReportedSubtaskUsage({ input: 1500, output: 200, cost: { decimal: "0.004", currency: "USD" } }), true)
  assert.deepEqual(
    formatSubtaskUsageItems({ input: 1500, output: 200, reasoning: 50, cost: { decimal: "0.004", currency: "USD" } }),
    [
      { kind: "inTokens", n: "1.5K" },
      { kind: "outTokens", n: "200" },
      { kind: "reasoningTokens", n: "50" },
      { kind: "cost", text: "$0.0040" },
    ],
  )
})

test("sessionSubtasksOf tracks latest event ts across running updates, post-terminal updates, and blank cost decimals", () => {
  const events = [
    ev(1, 1000, "user", { text: "go", via: "me" }),
    ev(2, 1100, "subtask", {
      subtask: { id: "s1", origin: "subagent", status: "running", title: "Scan", usage: { cost: { decimal: "0.02", currency: "USD" } } },
    }),
    ev(3, 1350, "subtask", {
      subtask: { id: "s1", origin: "subagent", status: "running", title: "Scan", progress: "halfway" },
    }),
    ev(4, 1500, "subtask", {
      subtask: { id: "s1", origin: "subagent", status: "done", title: "Scan", summary: "ok" },
    }),
    ev(5, 1720, "subtask", {
      subtask: { id: "s1", origin: "subagent", status: "done", title: "Scan", usage: { reasoning: 40, cost: { decimal: "   ", currency: "USD" } } },
    }),
    ev(6, 1750, "turn_end", { stopReason: "end_turn" }),
    ev(7, 1760, "user", { text: "follow up", via: "me" }),
    ev(8, undefined, "subtask", {
      subtask: { id: "s1", origin: "subagent", status: "done", title: "Subagent" },
    }),
  ]
  const turns = mapTurns(events)
  const list = sessionSubtasksOf({ turns, oldest: null, newest: 8 })
  assert.equal(list.length, 1)
  assert.equal(list[0].started_at, 1100)
  assert.equal(list[0].updated_at, 1720)
  assert.equal(list[0].usage?.cost?.decimal, "0.02")
  assert.equal(list[0].usage?.reasoning, 40)
})

test("mergeSessionBlockSubtasks keeps unpaged earlier subtasks and prevents same-ms stale running cache from overwriting settled rows", () => {
  const fallback = [
    { id: "early-1", origin: "subagent", status: "done", title: "Turn 1 review", can_cancel: false, started_at: 1000, updated_at: 1200 },
    { id: "cross-2", origin: "background_task", status: "running", title: "Long build", actor: "run_command", can_cancel: false, started_at: 1100, updated_at: 1500, usage: { input: 600 } },
    { id: "settled-3", origin: "subagent", status: "done", title: "Lint", can_cancel: false, started_at: 1400, updated_at: 2000, summary: "Clean" },
  ]
  const pageEvents = [
    ev(50, 2000, "user", { text: "latest page", via: "me" }),
    ev(51, 2000, "subtask", { subtask: { id: "settled-3", origin: "subagent", status: "running", title: "Lint" } }),
    ev(52, 2400, "subtask", { subtask: { id: "cross-2", origin: "background_task", status: "done", title: "Subagent", summary: "Built" } }),
    ev(53, 2500, "subtask", { subtask: { id: "new-4", origin: "native_workflow", status: "done", title: "Deploy check" } }),
  ]
  const paginatedTranscript = { turns: mapTurns(pageEvents), oldest: 50, newest: 53 }
  const pageSubs = sessionSubtasksOf(paginatedTranscript)

  // Non-live: earlier turn subtask preserved, same-ms stale `running` rejected (strict >), strictly newer merged cleanly.
  const mergedIdle = mergeSessionBlockSubtasks(fallback, pageSubs, false)
  assert.deepEqual(Array.from(mergedIdle, (x) => x.id), ["early-1", "cross-2", "settled-3", "new-4"])
  assert.equal(mergedIdle[0].title, "Turn 1 review")
  assert.equal(mergedIdle[1].status, "done")
  assert.equal(mergedIdle[1].title, "Long build")
  assert.equal(mergedIdle[1].actor, "run_command")
  assert.equal(mergedIdle[1].started_at, 1100)
  assert.equal(mergedIdle[1].updated_at, 2400)
  assert.equal(mergedIdle[1].usage?.input, 600)
  assert.equal(mergedIdle[2].status, "done")
  assert.equal(mergedIdle[2].summary, "Clean")
  assert.equal(mergedIdle[3].status, "done")

  // Live: same-ms stale `running` does not regress settled `done`, while same-ms `done` supersedes `running`.
  const mergedLive = mergeSessionBlockSubtasks(
    [
      { id: "settled-3", origin: "subagent", status: "done", title: "Lint", can_cancel: false, updated_at: 2000 },
      { id: "finishing-5", origin: "subagent", status: "running", title: "Verify", can_cancel: true, updated_at: 2000 },
    ],
    [
      { id: "settled-3", origin: "subagent", status: "running", title: "Lint", can_cancel: true, updated_at: 2000 },
      { id: "finishing-5", origin: "subagent", status: "done", title: "Verify", can_cancel: false, updated_at: 2000 },
    ],
    true,
  )
  assert.equal(mergedLive[0].status, "done")
  assert.equal(mergedLive[1].status, "done")
})

test("sessionSubtasksEqual checks metadata and context usage fields", () => {
  const base = {
    id: "s1",
    origin: "subagent",
    status: "running",
    title: "Audit",
    actor: "reviewer",
    model: "model-a",
    can_cancel: true,
    started_at: 1000,
    updated_at: 1100,
    usage: { context_used: 1000, context_limit: 8000 },
  }
  assert.equal(sessionSubtasksEqual([base], [{ ...base, usage: { ...base.usage } }]), true)
  for (const patch of [
    { origin: "background_task" },
    { actor: "coder" },
    { model: "model-b" },
    { can_cancel: false },
    { started_at: 1001 },
    { usage: { context_used: 2000, context_limit: 8000 } },
    { usage: { context_used: 1000, context_limit: 16000 } },
  ]) {
    assert.equal(sessionSubtasksEqual([base], [{ ...base, ...patch }]), false, `expected diff for ${JSON.stringify(patch)}`)
  }
})

test("runGuardedCancel clears inFlight on sync throw and async rejection and blocks re-entrant calls", async () => {
  const inFlight = new Set()
  const pendingStates = []
  const errors = []
  const setPending = (key, active) => pendingStates.push([key, active])

  // Synchronous throw
  await runGuardedCancel(
    "sub-sync",
    inFlight,
    setPending,
    () => { throw new Error("sync boom") },
    (err) => errors.push(err.message),
  )
  assert.equal(inFlight.size, 0)
  assert.deepEqual(errors, ["sync boom"])
  assert.deepEqual(pendingStates, [["sub-sync", true], ["sub-sync", false]])

  // Async rejection + re-entrancy guard
  let rejectPending
  let invocations = 0
  const first = runGuardedCancel(
    "sub-async",
    inFlight,
    setPending,
    () => {
      invocations++
      return new Promise((_, reject) => { rejectPending = reject })
    },
    (err) => errors.push(err.message),
  )
  const second = runGuardedCancel(
    "sub-async",
    inFlight,
    setPending,
    () => { invocations++ },
    (err) => errors.push(err.message),
  )
  await second
  assert.equal(invocations, 1)
  assert.equal(inFlight.has("sub-async"), true)
  rejectPending(new Error("async boom"))
  await first
  assert.equal(inFlight.size, 0)
  assert.deepEqual(errors, ["sync boom", "async boom"])
})

test("web transcript and turn-trace contain no hardcoded Task/Agent subagent detection", () => {
  for (const rel of ["src/thread/transcript.tsx", "src/thread/turn-trace.tsx"]) {
    const src = readFileSync(join(root, rel), "utf8")
    assert.ok(!src.includes("DELEGATE"), `${rel} must not define hardcoded DELEGATE list`)
    assert.ok(!/["']Task["']/.test(src), `${rel} must not branch on literal "Task"`)
    assert.ok(!/["']Agent["']/.test(src), `${rel} must not branch on literal "Agent"`)
  }
})
