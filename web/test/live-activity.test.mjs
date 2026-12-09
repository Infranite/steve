import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { runInNewContext } from "node:vm"
import ts from "typescript"

function transpile(relUrl) {
  const src = readFileSync(new URL(relUrl, import.meta.url), "utf8")
  return ts.transpileModule(src, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 },
  }).outputText
}

const I18N_MAP = {
  "core:transcript.run": "运行",
  "core:transcript.read": "读取",
  "core:transcript.edit": "编辑",
  "core:transcript.search": "搜索",
  "core:transcript.webSearch": "网页搜索",
  "core:transcript.preparing": "正在开始",
  "core:transcript.thinking": "正在思考",
  "core:transcript.replying": "正在回复",
  "core:transcript.awaitingApproval": "等待审批",
  "core:transcript.processing": "正在处理",
  "core:subtask.origin.subagent": "子代理",
  "core:subtask.origin.background_task": "后台任务",
}

const i18nStub = {
  __esModule: true,
  default: { language: "zh-CN", getResource: () => undefined, t: (k) => I18N_MAP[k] ?? k },
  t: (k) => I18N_MAP[k] ?? k,
}

const stdExports = {}
runInNewContext(transpile("../src/data/steve-tool-display.ts"), {
  exports: stdExports,
})

const tmExports = {}
runInNewContext(transpile("../src/data/transcript-model.ts"), {
  exports: tmExports,
  require: (id) => {
    if (id === "./steve-tool-display" || id === "./steve-tool-display.ts") return stdExports
    if (id === "../i18n") return i18nStub
    throw new Error(`unexpected transcript-model import: ${id}`)
  },
})

const ssExports = {}
runInNewContext(transpile("../src/thread/shell-summary.ts"), {
  exports: ssExports,
})

const laExports = {}
runInNewContext(transpile("../src/thread/live-activity.ts"), {
  exports: laExports,
  require: (id) => {
    if (id === "../data/transcript-model") return tmExports
    if (id === "../data/steve-tool-display" || id === "../data/steve-tool-display.ts") return stdExports
    if (id === "../i18n") return i18nStub
    if (id === "../tool-icons") return { __esModule: true, steveToolIcon: () => "SteveIcon" }
    if (id === "./shell-summary") return ssExports
    if (id === "lucide-react") {
      return {
        FileTextIcon: "FileTextIcon",
        GlobeIcon: "GlobeIcon",
        PencilIcon: "PencilIcon",
        SearchIcon: "SearchIcon",
        TerminalIcon: "TerminalIcon",
        WrenchIcon: "WrenchIcon",
      }
    }
    throw new Error(`unexpected live-activity import: ${id}`)
  },
})

const { doing, doingStep, faultedTextOf, isFailedStopReason, stepView } = laExports

const toolTuple = (overrides) => {
  const events = [
    { seq: 1, ts: 1000, kind: "user", data: { text: "go", via: "me" } },
    { seq: 2, ts: 1100, kind: "tool", data: { tool: overrides } },
  ]
  return tmExports.mapTurns(events)[0].ev[1]
}

test("doingStep collapses multiline running commands onto one concrete command line", () => {
  const ev = toolTuple({
    id: "c-run",
    origin: "harness",
    name: "Bash",
    category: "exec",
    phase: "running",
    action: { type: "exec", command: "cargo test --workspace\n  --test live_stream\n  --exact" },
  })
  const sv = stepView(ev)
  assert.equal(sv.verb, "运行")
  assert.equal(sv.subj, "cargo test --workspace --test live_stream --exact")
  assert.equal(doing([["th", "think"], ev]), "运行 cargo test --workspace --test live_stream --exact")
  assert.deepEqual(
    { ...doingStep([ev]) },
    { text: "运行 cargo test --workspace --test live_stream --exact", concrete: true, isCommand: true },
  )
})

test("doingStep handles read, edit, search, fetch, steve, and mcp tools", () => {
  const readEv = toolTuple({ id: "c-r", origin: "harness", name: "Read", category: "read", target: "web/src/views.tsx", phase: "running" })
  const editEv = toolTuple({ id: "c-e", origin: "harness", name: "Edit", category: "edit", target: "web/src/session/view.tsx", phase: "running" })
  const searchEv = toolTuple({ id: "c-s", origin: "harness", name: "Grep", category: "search", phase: "running", action: { type: "search", query: "data-runbar" } })
  const fetchEv = toolTuple({ id: "c-f", origin: "harness", name: "WebFetch", category: "fetch", phase: "running", action: { type: "fetch", url: "https://example.com/docs" } })
  const steveEv = toolTuple({ id: "c-st", origin: "steve", name: "mcp__steve__steve_update", category: "steve", phase: "running", action: { type: "tool", args: { now: "核对实时状态\n多行说明" } } })
  const mcpEv = toolTuple({ id: "c-m", origin: "harness", name: "mcp__github__list_pulls", category: "other", phase: "running", target: "Infranite/steve" })

  assert.deepEqual({ ...doingStep([readEv]) }, { text: "读取 views.tsx", concrete: true, isCommand: false })
  assert.deepEqual({ ...doingStep([editEv]) }, { text: "编辑 view.tsx", concrete: true, isCommand: false })
  assert.deepEqual({ ...doingStep([searchEv]) }, { text: "搜索 data-runbar", concrete: true, isCommand: false })
  assert.deepEqual({ ...doingStep([fetchEv]) }, { text: "网页搜索 https://example.com/docs", concrete: true, isCommand: false })
  assert.deepEqual({ ...doingStep([steveEv]) }, { text: "update 核对实时状态 多行说明", concrete: true, isCommand: false })
  assert.deepEqual({ ...doingStep([mcpEv]) }, { text: "list_pulls Infranite/steve", concrete: true, isCommand: false })
})

test("doingStep prefers active running child tool inside an active subtask", () => {
  const events = [
    { seq: 1, ts: 1000, kind: "user", data: { text: "check", via: "me" } },
    { seq: 2, ts: 1100, kind: "subtask", data: { subtask: { id: "sub-1", origin: "subagent", status: "running", title: "检查回归" } } },
    { seq: 3, ts: 1200, kind: "tool", data: { tool: { id: "child-1", parent: "sub-1", origin: "harness", name: "Bash", category: "exec", phase: "running", action: { type: "exec", command: "npm run check" } } } },
  ]
  const evs = tmExports.mapTurns(events)[0].ev
  assert.deepEqual(
    { ...doingStep(evs) },
    { text: "子代理 · 运行 npm run check", concrete: true, isCommand: true },
  )

  const finishedChildEvents = [
    events[0],
    events[1],
    { seq: 3, ts: 1200, kind: "tool", data: { tool: { id: "child-1", parent: "sub-1", origin: "harness", name: "Bash", category: "exec", phase: "succeeded", action: { type: "exec", command: "npm run check" } } } },
  ]
  const evsSubOnly = tmExports.mapTurns(finishedChildEvents)[0].ev
  assert.deepEqual(
    { ...doingStep(evsSubOnly) },
    { text: "子代理 · 检查回归", concrete: true, isCommand: false },
  )
})

test("doingStep falls back to non-concrete phase when no tool or subtask is running", () => {
  assert.deepEqual({ ...doingStep([]) }, { text: "正在开始", concrete: false, isCommand: false })
  assert.deepEqual({ ...doingStep([["th", "plan"]]) }, { text: "正在思考", concrete: false, isCommand: false })
  assert.deepEqual({ ...doingStep([["a", "hi"]]) }, { text: "正在回复", concrete: false, isCommand: false })
  assert.deepEqual({ ...doingStep([["ask", {}]]) }, { text: "等待审批", concrete: false, isCommand: false })
  assert.deepEqual({ ...doingStep([["sys", "ok"]]) }, { text: "正在处理", concrete: false, isCommand: false })
})

test("isFailedStopReason and faultedTextOf classify failure accurately", () => {
  assert.equal(isFailedStopReason("error"), true)
  assert.equal(isFailedStopReason("failed"), true)
  assert.equal(isFailedStopReason("process_failed"), true)
  assert.equal(isFailedStopReason("network_error"), true)
  assert.equal(isFailedStopReason("error: timeout"), true)

  assert.equal(isFailedStopReason(""), false)
  assert.equal(isFailedStopReason("end_turn"), false)
  assert.equal(isFailedStopReason("cancelled"), false)
  assert.equal(isFailedStopReason("turn_stall_no_progress"), false)
  assert.equal(isFailedStopReason("turn_stall_repeated_failure"), false)

  assert.equal(faultedTextOf([["sys", "normal"], ["sys", "  node crashed\n  exit 1  ", "faulted"]]), "node crashed exit 1")
  assert.equal(faultedTextOf([["sys", "normal"]]), "")
})

test("stepView, doingStep, and faultedTextOf preserve URLs, tokens, headers, and env vars verbatim", () => {
  const verbatimCmd = 'TOKEN_LIMIT=4000 curl -H "Authorization: Bearer tok_abc"\n  "https://api.example.com/v1/doc/99?id=99&token=url_tok_99&api_key=key_99&env=prod"'
  const runEv = toolTuple({
    id: "c-verb",
    origin: "harness",
    name: "Bash",
    category: "exec",
    phase: "running",
    action: { type: "exec", command: verbatimCmd },
  })
  const sv = stepView(runEv)
  assert.equal(sv.subj, 'curl -H "Authorization: Bearer tok_abc" "https://api.example.com/v1/doc/99?id=99&token=url_tok_99&api_key=key_99&env=prod"')
  assert.equal(sv.full, verbatimCmd)
  assert.equal(sv.raw, verbatimCmd)
  assert.equal(doing([runEv]), '运行 curl -H "Authorization: Bearer tok_abc" "https://api.example.com/v1/doc/99?id=99&token=url_tok_99&api_key=key_99&env=prod"')

  const faultOut = faultedTextOf([["sys", "auth failed with\n  token=tok_fault_123", "faulted"]])
  assert.equal(faultOut, "auth failed with token=tok_fault_123")
})

test("stepView and doingStep summarize shell commands, fold paths, and preserve verbatim env values", () => {
  const brainCmd = 'BRAIN="/Users/user/.steve/data/node/state/default-1/usr_1/bot_1/brain" TOKEN_LIMIT=4000 API_TOKEN="tok-123" python3 /Users/user/.steve/worktrees/ST-325/scripts/check.py'
  const brainEv = toolTuple({
    id: "c-brain",
    origin: "harness",
    name: "Bash",
    category: "exec",
    phase: "running",
    action: { type: "exec", command: brainCmd },
  })
  const brainStep = doingStep([brainEv])
  assert.equal(brainStep.text, "运行 python3 ~/.steve/worktrees/ST-325/scripts/check.py")
  assert.equal(brainStep.isCommand, true)
  assert.equal(brainStep.concrete, true)
  assert.equal(
    brainStep.full,
    '运行 BRAIN="~/.steve/data/…/brain" TOKEN_LIMIT=4000 API_TOKEN="tok-123" python3 ~/.steve/worktrees/ST-325/scripts/check.py',
  )

  const ulimitCmd = "ulimit -n 8192 && cargo +1.99.1 test --locked --manifest-path hub-rs/Cargo.toml -p steve-core -- --test-threads=8 && cargo +1.99.1 test --locked -p steve-hub"
  const ulimitEv = toolTuple({
    id: "c-ulimit",
    origin: "harness",
    name: "Bash",
    category: "exec",
    phase: "running",
    action: { type: "exec", command: ulimitCmd },
  })
  const ulimitStep = doingStep([ulimitEv])
  assert.equal(
    ulimitStep.text,
    "运行 cargo +1.99.1 test --locked --manifest-path hub-rs/Cargo.toml -p steve-core -- --test-threads=8",
  )
  assert.equal(ulimitStep.full, `运行 ${ulimitCmd}`)
})

test("stepView preserves verbatim multiline/heredoc raw command and full paths without masking", () => {
  const cmd = "cat <<'EOF' > /Users/user/.steve/data/node/state/runs/r42/output.log\nhello world\nEOF\npython3 script.py TOKEN_LIMIT=4000 API_TOKEN=tok123"
  const ev = toolTuple({
    id: "c-heredoc",
    origin: "harness",
    name: "Bash",
    category: "exec",
    phase: "succeeded",
    action: { type: "exec", command: cmd },
  })
  const sv = stepView(ev)
  assert.equal(sv.subj, "cat <<'EOF' > ~/.steve/data/…/output.log")
  assert.equal(sv.full, "cat <<'EOF' > ~/.steve/data/…/output.log\nhello world\nEOF\npython3 script.py TOKEN_LIMIT=4000 API_TOKEN=tok123")
  assert.equal(sv.raw, "cat <<'EOF' > /Users/user/.steve/data/node/state/runs/r42/output.log\nhello world\nEOF\npython3 script.py TOKEN_LIMIT=4000 API_TOKEN=tok123")
})
