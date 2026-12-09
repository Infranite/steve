/* A page starts at a user prompt. Each turn keeps its mapped rows and incremental build state,
 * so earlier pages, completed turns, and earlier segments inside the live turn keep their
 * identities as live events arrive without O(N^2) turn rebuilds. */
import type { REvent, RSubtaskStatus, RSubtaskUsage, RSubtaskView } from "../api"
import type { SessionSubtaskSummary } from "../gen/SessionSubtaskSummary"
import type { SessionSubtaskUsage } from "../gen/SessionSubtaskUsage"
import i18n, { t } from "../i18n"
import { describeSteveTool, resolveSteveToolLabel, unwrapSteveTool } from "./steve-tool-display"

export type Ev = any[]
export const toolId = (e: Ev): string => (e[0] === "tool" && typeof e[15] === "string" ? e[15] : "")
export const toolParent = (e: Ev): string | undefined => (e[0] === "tool" && typeof e[16] === "string" && e[16] ? e[16] : undefined)
export const toolDurationMs = (e: Ev): number | undefined => (e[0] === "tool" && typeof e[17] === "number" && Number.isFinite(e[17]) ? e[17] : undefined)
export const isSubtaskEv = (e: Ev): boolean => e[0] === "sub" && !!e[1]
export const subtaskOf = (e: Ev): RSubtaskView | undefined => (e[0] === "sub" ? (e[1] as RSubtaskView) : undefined)
export const subtaskTimes = (e: Ev): { started?: number; ended?: number; updated?: number } => (e[0] === "sub"
  ? {
    started: typeof e[2] === "number" ? e[2] : undefined,
    ended: typeof e[3] === "number" ? e[3] : undefined,
    updated: typeof e[4] === "number" ? e[4] : undefined,
  }
  : {})

type UsageInput = RSubtaskUsage | SessionSubtaskUsage | null | undefined

function pickUsageFields(u: UsageInput): SessionSubtaskUsage | undefined {
  if (!u) return undefined
  const out: SessionSubtaskUsage = {
    ...(u.input != null ? { input: u.input } : {}),
    ...(u.output != null ? { output: u.output } : {}),
    ...(u.cache_read != null ? { cache_read: u.cache_read } : {}),
    ...(u.cache_write != null ? { cache_write: u.cache_write } : {}),
    ...(u.reasoning != null ? { reasoning: u.reasoning } : {}),
    ...(u.total_tokens != null ? { total_tokens: u.total_tokens } : {}),
    ...(u.context_used != null ? { context_used: u.context_used } : {}),
    ...(u.context_limit != null ? { context_limit: u.context_limit } : {}),
    ...(u.cost != null && u.cost.decimal.trim() ? { cost: u.cost } : {}),
  }
  return Object.keys(out).length > 0 ? out : undefined
}

function mergeSubtaskUsage(prev: UsageInput, next: UsageInput): SessionSubtaskUsage | undefined {
  const a = pickUsageFields(prev)
  const b = pickUsageFields(next)
  if (!a) return b
  if (!b) return a
  return { ...a, ...b }
}

const GENERIC_SUBTASK_TITLES = new Set(["", "Subagent"])

function mergeSubtaskView(prev: RSubtaskView, next: RSubtaskView): RSubtaskView {
  const keepPrevTitle = GENERIC_SUBTASK_TITLES.has(next.title) && !GENERIC_SUBTASK_TITLES.has(prev.title)
  const duration_ms =
    next.duration_ms != null && (next.duration_ms > 0 || prev.duration_ms == null || prev.duration_ms === 0)
      ? next.duration_ms
      : prev.duration_ms
  return {
    ...prev,
    ...next,
    title: keepPrevTitle ? prev.title : next.title,
    actor: next.actor ?? prev.actor,
    model: next.model ?? prev.model,
    progress: next.progress ?? prev.progress,
    summary: next.summary ?? prev.summary,
    error: next.error ?? prev.error,
    duration_ms,
    usage: mergeSubtaskUsage(prev.usage, next.usage),
  }
}
export const isActiveSubtaskStatus = (s: RSubtaskStatus | string | undefined): boolean => s === "running" || s === "queued" || s === "needs_you"
/** one line for a prompt Steve hands an agent (the task brief runs to pages: role, rules, retrieved knowledge) */
export function briefHead(text: string): string {
  const title = /^You are working for Steve\b[^\n]*?“(.+?)”/.exec(text)?.[1]
  if (title) return t("core:brief.titled", { title })
  const line = text.split("\n").find((l) => l.trim())?.trim() ?? ""
  return !line ? t("core:brief.plain") : line.length > 120 ? line.slice(0, 120) + "…" : line
}
const KIND: Record<string, string> = { read: "read", edit: "edit", search: "search", exec: "run", fetch: "fetch", think: "read", delete: "edit", move: "edit", other: "other" }
const unfence = (t: string) => t.replace(/^```[a-z]*\n?/, "").replace(/\n?```\s*$/, "")
const diffLines = (s: unknown) => String(s ?? "").split("\n").filter((l, _i, a) => a.length > 1 || l)
const diffText = (d: any) => [...diffLines(d.old).map((l) => "- " + l), ...diffLines(d.new).map((l) => "+ " + l)].join("\n")
export type FileDiff = [path: string, added: number, removed: number]
function toolName(name: string) {
  return resolveSteveToolLabel(name, (short) => {
    const label = i18n.getResource(i18n.language, "core", "steveTool." + short)
    return typeof label === "string" ? label : undefined
  })
}

/** a tool's whole current view (transcript `tool`, the Node protocol's ToolView) → its transcript tuple, in place */
function toolEv(t: Ev, v: any) {
  const rawName = String(v.name ?? ""), title = String(v.title ?? "")
  const steve = v.origin === "steve" || v.category === "steve", live = v.phase === "succeeded" || v.phase === "failed" ? 0 : 1
  const rawArgs = v.action?.type === "tool" ? v.action.args : undefined
  const unwrapped = steve ? unwrapSteveTool(rawName, rawArgs) : { tool: rawName, args: rawArgs }
  const name = steve ? unwrapped.tool : rawName
  const args = unwrapped.args
  const steveDesc = steve
    ? describeSteveTool(name, args, String(v.target ?? (title !== "Steve" ? title : ""))) || String(v.description ?? "").trim()
    : ""
  const result: any[] = Array.isArray(v.result) ? v.result : [], diffs = result.filter((p) => p?.type === "diff")
  const text = result.filter((p) => p?.type === "text").map((p) => String(p.text ?? "")).join("\n")
  const kind = KIND[v.category] ?? (v.action?.type === "exec" ? "run" : "other")
  let fileDiffs: FileDiff[] | undefined
  let perFilePatches: Record<string, string> | undefined
  t.length = 0
  if (steve) t.push("tool", "steve", toolName(name), steveDesc, "", live)
  else t.push("tool", kind, name || title.split(" ")[0] || i18n.t("core:tool.fallback"), v.target ?? title.split(" ").slice(1).join(" ").slice(0, 80), "", live)
  if (diffs.length) {
    t[4] = diffs.map(diffText).filter(Boolean).join("\n⋯\n")
    let totalAdded = 0, totalRemoved = 0
    const perFile = new Map<string, FileDiff>()
    const patchMap: Record<string, string[]> = {}
    for (const d of diffs) {
      const added = Number(d.added) || 0, removed = Number(d.removed) || 0
      totalAdded += added
      totalRemoved += removed
      const path = String(d.path || (diffs.length === 1 && !steve ? v.target ?? "" : ""))
      if (!path) continue
      const hunks = diffText(d)
      if (hunks) {
        (patchMap[path] ??= []).push(hunks)
      }
      if (added <= 0 && removed <= 0) continue
      const f = perFile.get(path) ?? [path, 0, 0]
      f[1] += added; f[2] += removed
      perFile.set(path, f)
    }
    t[6] = totalAdded
    t[7] = totalRemoved
    fileDiffs = [...perFile.values()]
    const joinedEntries = Object.entries(patchMap).map(([p, chunks]) => [p, chunks.join("\n⋯\n")] as const)
    if (joinedEntries.length > 0) perFilePatches = Object.fromEntries(joinedEntries)
    if (!steve && diffs[0].path) t[3] = diffs[0].path
  }
  else if (text) t[4] = t[1] === "run" ? unfence(text) : text
  if (!t[4] && v.error) t[4] = String(v.error)
  t[8] = v.phase === "failed" ? 1 : 0; t[9] = name
  const a = v.action
  if (a?.type === "exec") t[11] = a.command; else if (a?.type === "search") t[11] = a.query; else if (a?.type === "fetch") t[11] = a.url
  else if (t[1] === "run" && v.target) t[11] = v.target
  if (!steve && v.description) t[10] = v.description
  if (steve && steveDesc) t[10] = steveDesc
  if (args) {
    if (typeof args.now === "string") t[10] = args.now
    if (Array.isArray(args.plan)) t[12] = args.plan.map((x: any) => [String(x.step ?? ""), !!x.done])
    if (typeof args.summary === "string") t[10] = args.summary.split("\n")[0].slice(0, 160)
    if (typeof args.question === "string") t[10] = args.question
    /* [14]: what went into one of Steve's own tools, as the Hub stored it, for the call's card and timeline */
    if (steve && Object.keys(args).length) t[14] = args
  }
  /* [15]: call id, [16]: parent subtask id when nested, [17]: adapter-observed duration in ms, [18]: per-file stats, [19]: per-file patches */
  t[15] = String(v.id ?? "")
  if (typeof v.parent === "string" && v.parent) t[16] = v.parent
  if (typeof v.duration_ms === "number" && Number.isFinite(v.duration_ms)) t[17] = v.duration_ms
  if (fileDiffs) t[18] = fileDiffs
  if (perFilePatches) t[19] = perFilePatches
  return t
}

export type Seg = { id: string; t: string; evs: Ev[]; seq: number; through: number; prompt?: string; /** when each of `evs` came */ at?: number[]; t0?: number; t1?: number; end?: string; files?: FileDiff[] }
export type Tuples = { ev: Ev[]; seqs: number[]; ends: number[]; ts: number[] }

const PROMPT = ["u", "hi"]

/** Non-empty per-file diff stats (`[path, added, removed]`) for a non-failed edit tool tuple. */
export function toolFileDiffs(e: Ev): FileDiff[] {
  if (e[0] !== "tool" || e[1] !== "edit" || e[8] === 1) return []
  if (Array.isArray(e[18])) {
    return (e[18] as FileDiff[]).filter(([p, a, d]) => !!p && (a > 0 || d > 0))
  }
  if (e[6] == null || !e[3]) return []
  const a = Number(e[6]) || 0, d = Number(e[7]) || 0
  return a > 0 || d > 0 ? [[String(e[3]), a, d]] : []
}

/** Per-file recorded diff text keyed by file path for a non-failed edit tool tuple. */
export function toolFilePatches(e: Ev): Record<string, string> {
  if (e[0] !== "tool" || e[1] !== "edit" || e[8] === 1) return {}
  if (e[19] && typeof e[19] === "object" && !Array.isArray(e[19])) {
    return e[19] as Record<string, string>
  }
  if (typeof e[3] === "string" && e[3] && typeof e[4] === "string" && e[4]) {
    return { [e[3]]: e[4] }
  }
  return {}
}

function addEditedFiles(files: Map<string, FileDiff>, e: Ev) {
  for (const [path, added, removed] of toolFileDiffs(e)) {
    const f = files.get(path) ?? [path, 0, 0]
    f[1] += added; f[2] += removed; files.set(path, f)
  }
}

function collectEditedFiles(files: Map<string, FileDiff>, indices: readonly number[], ev: readonly Ev[]) {
  for (const i of indices) addEditedFiles(files, ev[i])
}

export function segmentsOf(tuple: Tuples, rangeStart = 0): Seg[] {
  const { ev, seqs, ends, ts } = tuple
  const rows: Seg[] = []
  let buf: number[] = [], t0 = 0, work: Seg | undefined, prompt: string | undefined
  let files = new Map<string, [string, number, number]>()
  const row = (at: number, kind: string, evs: Ev[], more?: Partial<Seg>) => {
    const seq = seqs[at]
    const out: Seg = { id: seq + ":" + kind, t: kind, evs, seq, through: ends[at], prompt, ...more }
    rows.push(out)
    return out
  }
  const flush = (end?: [string, number]) => {
    if (!buf.length) return
    const answer = ev[buf.at(-1)!][0] === "a" ? buf.pop() : undefined
    if (buf.length) {
      const first = buf[0], last = buf.at(-1)!
      work = row(first, "work", buf.map((i) => ev[i]), {
        at: buf.map((i) => ts[i]), t0: t0 || ts[first], t1: end?.[1] ?? ts[last + 1] ?? ts[last], end: end?.[0],
      })
      collectEditedFiles(files, buf, ev)
    }
    if (answer !== undefined) row(answer, "a", [ev[answer]])
    buf = []
  }
  const turnDone = (i: number) => {
    if (files.size) row(i, "files", [], { files: [...files.values()].map(([p, a, d]): [string, number, number] => [p, a, d]) })
    files = new Map()
  }
  for (let i = 0; i < ev.length; i++) {
    const e = ev[i], kind = e[0]
    if (PROMPT.includes(kind)) {
      flush(); turnDone(i); t0 = ts[i]; work = undefined
      prompt = kind === "hi" ? briefHead(String(e[3] ?? e[1])) : String(e[1] ?? "")
      if (i >= rangeStart) row(i, kind, [e])
    } else if (i < rangeStart) continue
    else if (kind === "th" || kind === "tool" || kind === "sub" || kind === "a") buf.push(i)
    else if (kind === "end") {
      if (!buf.length && work && !work.end) Object.assign(work, { end: e[1], t1: ts[i] })
      flush([e[1], ts[i]]); turnDone(i); t0 = 0; work = undefined
    } else {
      const split = buf.length > 0
      flush(); row(i, kind, [e]); if (split) t0 = 0
    }
  }
  flush()
  turnDone(ev.length - 1)
  return rows
}

type TurnWorkCache = {
  rev: number
  count: number
  t1: number | undefined
  seg: Seg
  filesSeg?: Seg
}

type TurnState = {
  tools: Map<string, { idx: number; ev: Ev }>
  subtasks: Map<string, { idx: number; ev: Ev }>
  committedRows: Seg[]
  buf: number[]
  t0: number
  workRowIdx: number | undefined
  prompt: string | undefined
  files: Map<string, [string, number, number]>
  workRev: number
  workCache?: TurnWorkCache
}

export type TranscriptTurn = {
  start: number
  events: REvent[]
  ev: Ev[]
  seqs: number[]
  ends: number[]
  ts: number[]
  rows: Seg[]
}

/* Private incremental build state per turn (kept off the public TranscriptTurn shape). */
const turnStates = new WeakMap<TranscriptTurn, TurnState>()

function createTurnState(): TurnState {
  return {
    tools: new Map(),
    subtasks: new Map(),
    committedRows: [],
    buf: [],
    t0: 0,
    workRowIdx: undefined,
    prompt: undefined,
    files: new Map(),
    workRev: 0,
  }
}

function advanceSegments(turn: Tuples, state: TurnState, startIdx: number) {
  const { ev, seqs, ends, ts } = turn
  const makeRow = (at: number, kind: string, evs: Ev[], more?: Partial<Seg>): Seg => {
    const seq = seqs[at]
    return { id: seq + ":" + kind, t: kind, evs, seq, through: ends[at], prompt: state.prompt, ...more }
  }
  const flushCommitted = (end?: [string, number]) => {
    if (!state.buf.length) return
    const answer = ev[state.buf.at(-1)!][0] === "a" ? state.buf.pop() : undefined
    if (state.buf.length) {
      const first = state.buf[0], last = state.buf.at(-1)!
      const seg = makeRow(first, "work", state.buf.map((idx) => ev[idx]), {
        at: state.buf.map((idx) => ts[idx]),
        t0: state.t0 || ts[first],
        t1: end?.[1] ?? ts[last + 1] ?? ts[last],
        end: end?.[0],
      })
      state.workRowIdx = state.committedRows.length
      state.committedRows.push(seg)
      collectEditedFiles(state.files, state.buf, ev)
    }
    if (answer !== undefined) state.committedRows.push(makeRow(answer, "a", [ev[answer]]))
    state.buf = []
    state.workCache = undefined
    state.workRev++
  }
  const turnDoneCommitted = (atIdx: number) => {
    if (state.files.size) {
      state.committedRows.push(makeRow(atIdx, "files", [], {
        files: [...state.files.values()].map(([p, a, d]): [string, number, number] => [p, a, d]),
      }))
    }
    state.files = new Map()
  }

  for (let i = startIdx; i < ev.length; i++) {
    const e = ev[i], kind = e[0]
    if (PROMPT.includes(kind)) {
      flushCommitted(); turnDoneCommitted(i); state.t0 = ts[i]; state.workRowIdx = undefined
      state.prompt = kind === "hi" ? briefHead(String(e[3] ?? e[1])) : String(e[1] ?? "")
      state.committedRows.push(makeRow(i, kind, [e]))
    } else if (kind === "th" || kind === "tool" || kind === "sub" || kind === "a") {
      if (kind !== "a") state.workRev++
      state.buf.push(i)
    } else if (kind === "end") {
      if (!state.buf.length && state.workRowIdx !== undefined) {
        const prevWork = state.committedRows[state.workRowIdx]
        if (prevWork && !prevWork.end) state.committedRows[state.workRowIdx] = { ...prevWork, end: e[1], t1: ts[i] }
      }
      flushCommitted([e[1], ts[i]]); turnDoneCommitted(i); state.t0 = 0; state.workRowIdx = undefined
    } else {
      const split = state.buf.length > 0
      flushCommitted()
      state.committedRows.push(makeRow(i, kind, [e]))
      if (split) state.t0 = 0
    }
  }
}

function materializeRows(turn: Tuples, state: TurnState): Seg[] {
  const { ev, seqs, ends, ts } = turn
  const rows = state.committedRows.slice()
  if (!ev.length) return rows
  const buf = state.buf
  const hasAnswer = buf.length > 0 && ev[buf.at(-1)!][0] === "a"
  const workCount = hasAnswer ? buf.length - 1 : buf.length
  let filesSeg: Seg | undefined
  if (workCount > 0) {
    const first = buf[0], last = buf[workCount - 1]
    const t1 = ts[last + 1] ?? ts[last]
    let cache = state.workCache
    if (!cache || cache.rev !== state.workRev || cache.count !== workCount || cache.t1 !== t1) {
      const workEvs = new Array<Ev>(workCount)
      const workAt = new Array<number>(workCount)
      const mergedFiles = new Map<string, [string, number, number]>()
      for (const [p, [path, a, d]] of state.files) mergedFiles.set(p, [path, a, d])
      for (let k = 0; k < workCount; k++) {
        const idx = buf[k], e = ev[idx]
        workEvs[k] = e
        workAt[k] = ts[idx]
        addEditedFiles(mergedFiles, e)
      }
      const seg: Seg = {
        id: seqs[first] + ":work", t: "work", evs: workEvs, seq: seqs[first], through: ends[first], prompt: state.prompt,
        at: workAt, t0: state.t0 || ts[first], t1, end: undefined,
      }
      const lastIdx = ev.length - 1
      const fSeg: Seg | undefined = mergedFiles.size
        ? { id: seqs[lastIdx] + ":files", t: "files", evs: [], seq: seqs[lastIdx], through: ends[lastIdx], prompt: state.prompt, files: [...mergedFiles.values()] }
        : undefined
      cache = { rev: state.workRev, count: workCount, t1, seg, filesSeg: fSeg }
      state.workCache = cache
    }
    rows.push(cache.seg)
    filesSeg = cache.filesSeg
  } else if (state.files.size) {
    const lastIdx = ev.length - 1
    filesSeg = {
      id: seqs[lastIdx] + ":files", t: "files", evs: [], seq: seqs[lastIdx], through: ends[lastIdx], prompt: state.prompt,
      files: [...state.files.values()].map(([p, a, d]): [string, number, number] => [p, a, d]),
    }
  }
  if (hasAnswer) {
    const answer = buf[buf.length - 1]
    rows.push({ id: seqs[answer] + ":a", t: "a", evs: [ev[answer]], seq: seqs[answer], through: ends[answer], prompt: state.prompt })
  }
  if (filesSeg) {
    const lastIdx = ev.length - 1
    if (filesSeg.seq !== seqs[lastIdx] || filesSeg.through !== ends[lastIdx]) {
      filesSeg = { ...filesSeg, id: seqs[lastIdx] + ":files", seq: seqs[lastIdx], through: ends[lastIdx] }
    }
    rows.push(filesSeg)
  }
  return rows
}

/** Incrementally fold `fresh` events into an existing turn in O(|fresh|) while keeping earlier unchanged `Seg` identities. */
export function appendToTurn(prev: TranscriptTurn, fresh: readonly REvent[]): TranscriptTurn {
  if (!fresh.length) return prev
  const state = turnStates.get(prev)
  if (!state) return mapTurn([...prev.events, ...fresh])
  const { events, ev, seqs, ends, ts } = prev
  const firstNewTuple = ev.length
  let needSegmentRebuild = false
  let curTs = 0
  const push = (tuple: Ev, seq: number) => {
    ev.push(tuple); seqs.push(seq); ends.push(seq); ts.push(curTs)
  }

  for (const e of fresh) {
    events.push(e)
    const d = e.data ?? {}
    curTs = e.ts ?? 0
    if (e.kind === "user") {
      if (d.via === "steve") push(["hi", briefHead(String(d.text ?? "")), d.files, String(d.text ?? "")], e.seq)
      else push(["u", d.text, d.via === "me" ? "" : d.via, d.files], e.seq)
      continue
    }
    if (e.kind === "text") {
      const text = String(d.text ?? ""), k = d.role === "thought" ? "th" : "a"
      const lastIdx = ev.length - 1, last = lastIdx >= 0 ? ev[lastIdx] : undefined
      if (last?.[0] === k) {
        ev[lastIdx] = k === "th" ? ["th", last[1] + text, ""] : ["a", last[1] + text]
        ends[lastIdx] = e.seq
        if (k === "th") {
          if (state.buf.length > 0 && lastIdx >= state.buf[0]) state.workRev++
          else if (lastIdx < firstNewTuple) needSegmentRebuild = true
        }
      } else {
        push(k === "th" ? ["th", text, ""] : ["a", text], e.seq)
      }
      continue
    }
    if (e.kind === "tool") {
      const v = d.tool ?? {}, id = String(v.id ?? ""), had = state.tools.get(id), over = v.phase === "succeeded" || v.phase === "failed"
      /* [13]: when the call ended (the update that settled it), so a turn's timeline can draw each call as long as it took */
      if (had) {
        const ended = had.ev[13]
        const nextEv = toolEv([], v)
        if (ended != null || over) nextEv[13] = ended ?? e.ts
        ev[had.idx] = nextEv
        had.ev = nextEv
        if (state.buf.length > 0 && had.idx >= state.buf[0]) state.workRev++
        else if (had.idx < firstNewTuple) needSegmentRebuild = true
        continue
      }
      const nextEv = toolEv([], v)
      if (over) nextEv[13] = e.ts
      const idx = ev.length
      state.tools.set(id, { idx, ev: nextEv })
      push(nextEv, e.seq)
      continue
    }
    if (e.kind === "subtask") {
      const v = d.subtask as RSubtaskView | undefined
      if (!v || !v.id) continue
      const id = String(v.id), over = v.status === "done" || v.status === "failed" || v.status === "cancelled"
      const had = state.subtasks.get(id)
      if (had) {
        const started = had.ev[2], ended = had.ev[3]
        const prev = subtaskOf(had.ev)
        const merged = prev ? mergeSubtaskView(prev, v) : v
        const nextEv: Ev = ["sub", merged, started ?? e.ts, ended != null || over ? (ended ?? e.ts) : undefined, e.ts]
        ev[had.idx] = nextEv
        had.ev = nextEv
        if (state.buf.length > 0 && had.idx >= state.buf[0]) state.workRev++
        else if (had.idx < firstNewTuple) needSegmentRebuild = true
        continue
      }
      const sub: Ev = ["sub", v, e.ts, over ? e.ts : undefined, e.ts]
      const idx = ev.length
      state.subtasks.set(id, { idx, ev: sub })
      push(sub, e.seq)
      continue
    }
    if (e.kind === "system") {
      if (d.faulted) push(["sys", d.text, "faulted"], e.seq)
      else if (d.code === "auto_mode_classifier_unavailable") {
        push(["sys", d.text, "auto_mode_classifier_unavailable", {
          code: "auto_mode_classifier_unavailable",
          harness: typeof d.harness === "string" ? d.harness : "",
          stopped: Boolean(d.stopped || d.severity === "error"),
          text: String(d.text ?? ""),
        } satisfies AutoModeClassifierWarning], e.seq)
      } else push(["sys", d.text], e.seq)
      continue
    }
    if (e.kind === "permission") { push(["ask", String(d.title ?? t("core:tool.permission")), d.decision], e.seq); continue }
    if (e.kind === "turn_end") { push(["end", d.stopReason ?? ""], e.seq); continue }
    if (e.kind === "queued") { push(["sys", t("core:queueLine.queued", { text: briefHead(String(d.text ?? "")) })], e.seq); continue }
    if (e.kind === "queued_edited") { push(["sys", t("core:queueLine.edited", { text: briefHead(String(d.text ?? "")) })], e.seq); continue }
    if (e.kind === "queued_removed") { push(["sys", t("core:queueLine.removed", { text: briefHead(String(d.text ?? "")) })], e.seq); continue }
    if (e.kind === "queued_sent_now") { push(["sys", t(d.interrupted ? "core:queueLine.sentNowInterrupted" : "core:queueLine.sentNow", { text: briefHead(String(d.text ?? "")) })], e.seq); continue }
  }

  if (needSegmentRebuild) {
    state.committedRows = []
    state.buf = []
    state.t0 = 0
    state.workRowIdx = undefined
    state.prompt = undefined
    state.files = new Map()
    state.workCache = undefined
    state.workRev++
    advanceSegments(prev, state, 0)
  } else if (ev.length > firstNewTuple) {
    advanceSegments(prev, state, firstNewTuple)
  }

  const next: TranscriptTurn = { start: prev.start, events, ev, seqs, ends, ts, rows: materializeRows(prev, state) }
  turnStates.set(next, state)
  return next
}

function mapTurn(events: REvent[]): TranscriptTurn {
  const empty: TranscriptTurn = { start: events[0].seq, events: [], ev: [], seqs: [], ends: [], ts: [], rows: [] }
  turnStates.set(empty, createTurnState())
  return appendToTurn(empty, events)
}

export type Transcript = { turns: TranscriptTurn[]; oldest: number | null; newest: number }

export type AutoModeClassifierWarning = {
  code: "auto_mode_classifier_unavailable"
  harness: string
  stopped: boolean
  text: string
}

/** Latest auto-mode classifier unavailability warning in the active/most recent turn, or null once a new turn runs cleanly. */
export function autoModeWarningOf(transcript: Transcript | undefined): AutoModeClassifierWarning | null {
  if (!transcript?.turns.length) return null
  const latest = transcript.turns.at(-1)!
  for (let i = latest.ev.length - 1; i >= 0; i--) {
    const e = latest.ev[i]
    if (e[0] === "sys" && e[2] === "auto_mode_classifier_unavailable" && e[3]) {
      return e[3] as AutoModeClassifierWarning
    }
  }
  return null
}

export type ActiveSubtask = { subtask: RSubtaskView; started?: number; childSteps: number }
/** Active (running/queued/needs_you) subtasks in the latest turn after any turn-end boundary, for the header's RunningNow capsule. */
export function activeSubtasksOf(transcript: Transcript | undefined): ActiveSubtask[] {
  if (!transcript?.turns.length) return []
  const latest = transcript.turns.at(-1)!
  let startAfter = 0
  for (let i = latest.ev.length - 1; i >= 0; i--) {
    if (latest.ev[i]?.[0] === "end") {
      startAfter = i + 1
      break
    }
  }
  if (startAfter >= latest.ev.length) return []
  const childCounts = new Map<string, number>()
  for (const e of latest.ev) {
    const p = toolParent(e)
    if (p) childCounts.set(p, (childCounts.get(p) ?? 0) + 1)
  }
  const out: ActiveSubtask[] = []
  for (let i = startAfter; i < latest.ev.length; i++) {
    const e = latest.ev[i]
    const s = subtaskOf(e)
    if (s && isActiveSubtaskStatus(s.status)) {
      const { started } = subtaskTimes(e)
      out.push({ subtask: s, started, childSteps: childCounts.get(s.id) ?? 0 })
    }
  }
  return out
}

/** Deduplicated session-layer subtasks across all loaded turns in chronological order. */
export function sessionSubtasksOf(transcript: Transcript | undefined): SessionSubtaskSummary[] {
  if (!transcript?.turns.length) return []
  const out: SessionSubtaskSummary[] = []
  const indexById = new Map<string, number>()
  for (const turn of transcript.turns) {
    for (const e of turn.ev) {
      const s = subtaskOf(e)
      if (!s?.id) continue
      const { started, ended, updated } = subtaskTimes(e)
      const prevIdx = indexById.get(s.id)
      const prev = prevIdx != null ? out[prevIdx] : undefined
      const base = prev ? mergeSubtaskView(prev as unknown as RSubtaskView, s) : s
      const mergedUsage = mergeSubtaskUsage(prev?.usage, s.usage)
      const updatedAt = updated ?? ended ?? started ?? prev?.updated_at
      const merged: SessionSubtaskSummary = {
        id: base.id,
        origin: base.origin,
        status: base.status,
        title: base.title,
        ...(base.actor != null ? { actor: base.actor } : {}),
        ...(base.model != null ? { model: base.model } : {}),
        ...(base.progress != null ? { progress: base.progress } : {}),
        ...(base.summary != null ? { summary: base.summary } : {}),
        ...(base.error != null ? { error: base.error } : {}),
        can_cancel: !!base.can_cancel,
        ...(base.duration_ms != null ? { duration_ms: base.duration_ms } : {}),
        ...(prev?.started_at != null || started != null ? { started_at: prev?.started_at ?? started } : {}),
        ...(updatedAt != null ? { updated_at: updatedAt } : {}),
        ...(mergedUsage ? { usage: mergedUsage } : {}),
      }
      if (prevIdx != null) out[prevIdx] = merged
      else {
        indexById.set(s.id, out.length)
        out.push(merged)
      }
    }
  }
  return out
}

function mergeSessionSubtaskEntry(
  prev: SessionSubtaskSummary,
  next: SessionSubtaskSummary,
): SessionSubtaskSummary {
  const base = mergeSubtaskView(prev as unknown as RSubtaskView, next as unknown as RSubtaskView)
  const mergedUsage = mergeSubtaskUsage(prev.usage, next.usage)
  const startedAt =
    prev.started_at != null && next.started_at != null
      ? Math.min(prev.started_at, next.started_at)
      : (prev.started_at ?? next.started_at)
  const updatedAt = next.updated_at ?? prev.updated_at
  return {
    id: base.id,
    origin: base.origin,
    status: base.status,
    title: base.title,
    ...(base.actor != null ? { actor: base.actor } : {}),
    ...(base.model != null ? { model: base.model } : {}),
    ...(base.progress != null ? { progress: base.progress } : {}),
    ...(base.summary != null ? { summary: base.summary } : {}),
    ...(base.error != null ? { error: base.error } : {}),
    can_cancel: !!base.can_cancel,
    ...(base.duration_ms != null ? { duration_ms: base.duration_ms } : {}),
    ...(startedAt != null ? { started_at: startedAt } : {}),
    ...(updatedAt != null ? { updated_at: updatedAt } : {}),
    ...(mergedUsage ? { usage: mergedUsage } : {}),
  }
}

/**
 * Merge persisted item-level subtasks (`GET /api/items/{id}`, covering all turns) with subtasks
 * extracted from the loaded transcript window by `id`.
 *
 * Because session events are append-only, retaining `fallback`-only entries preserves earlier-turn
 * subtasks both when the transcript is paginated (`oldest != null`) and during live SSE startup
 * before the initial page completes. For matching ids:
 * - While `live`, transcript entries supersede persisted rows when `updated_at` is strictly newer,
 *   or equal without regressing a settled persisted status back to an active one.
 * - While `!live`, cached transcript entries supersede persisted rows only when strictly newer
 *   (`updated_at > fallback.updated_at`), preventing same-ms stale `running` caches from winning.
 */
export function mergeSessionBlockSubtasks(
  fallback: SessionSubtaskSummary[],
  transcriptSubtasks: SessionSubtaskSummary[],
  live: boolean,
): SessionSubtaskSummary[] {
  if (!transcriptSubtasks.length) return fallback
  if (!fallback.length) return transcriptSubtasks
  const byId = new Map<string, SessionSubtaskSummary>()
  for (const item of transcriptSubtasks) byId.set(item.id, item)
  const out: SessionSubtaskSummary[] = []
  const seen = new Set<string>()
  for (const persisted of fallback) {
    seen.add(persisted.id)
    const incoming = byId.get(persisted.id)
    if (!incoming) {
      out.push(persisted)
      continue
    }
    const pUpdated = persisted.updated_at ?? 0
    const iUpdated = incoming.updated_at ?? 0
    const shouldTakeIncoming = live
      ? iUpdated > pUpdated || (
        iUpdated === pUpdated &&
        !(isActiveSubtaskStatus(incoming.status) && !isActiveSubtaskStatus(persisted.status))
      )
      : iUpdated > pUpdated
    out.push(shouldTakeIncoming ? mergeSessionSubtaskEntry(persisted, incoming) : persisted)
  }
  for (const incoming of transcriptSubtasks) {
    if (!seen.has(incoming.id)) out.push(incoming)
  }
  return out
}

export function sessionSubtasksEqual(a: SessionSubtaskSummary[], b: SessionSubtaskSummary[]): boolean {
  if (a === b) return true
  if (a.length !== b.length) return false
  for (let idx = 0; idx < a.length; idx++) {
    const x = a[idx], y = b[idx]
    if (
      x.id !== y.id ||
      x.origin !== y.origin ||
      x.status !== y.status ||
      x.title !== y.title ||
      x.actor !== y.actor ||
      x.model !== y.model ||
      x.progress !== y.progress ||
      x.summary !== y.summary ||
      x.error !== y.error ||
      x.can_cancel !== y.can_cancel ||
      x.duration_ms !== y.duration_ms ||
      x.started_at !== y.started_at ||
      x.updated_at !== y.updated_at ||
      (x.usage == null) !== (y.usage == null) ||
      x.usage?.input !== y.usage?.input ||
      x.usage?.output !== y.usage?.output ||
      x.usage?.cache_read !== y.usage?.cache_read ||
      x.usage?.cache_write !== y.usage?.cache_write ||
      x.usage?.reasoning !== y.usage?.reasoning ||
      x.usage?.total_tokens !== y.usage?.total_tokens ||
      x.usage?.context_used !== y.usage?.context_used ||
      x.usage?.context_limit !== y.usage?.context_limit ||
      x.usage?.cost?.decimal !== y.usage?.cost?.decimal ||
      x.usage?.cost?.currency !== y.usage?.cost?.currency
    ) return false
  }
  return true
}

export type WorkPartition = {
  /** Top-level event indices (omitting child tools nested under a known subtask and raw launcher tools duplicated by a subtask with the same id). */
  rootIndices: number[]
  /** Subtask ids present in this work segment. */
  subtaskIds: Set<string>
  /** Child tool event indices grouped by their parent subtask id. */
  childrenBySubtask: Map<string, number[]>
}

/** Separate top-level work steps from child tool calls nested under a subtask, without duplicating launcher tool rows. */
export function partitionWork(evs: readonly Ev[]): WorkPartition {
  const subtaskIds = new Set<string>()
  for (const e of evs) {
    const s = subtaskOf(e)
    if (s) subtaskIds.add(s.id)
  }
  const rootIndices: number[] = []
  const childrenBySubtask = new Map<string, number[]>()
  for (let i = 0; i < evs.length; i++) {
    const e = evs[i]
    if (e[0] === "tool") {
      const id = toolId(e)
      if (id && subtaskIds.has(id)) continue
      const parent = toolParent(e)
      if (parent && subtaskIds.has(parent)) {
        const list = childrenBySubtask.get(parent)
        if (list) list.push(i)
        else childrenBySubtask.set(parent, [i])
        continue
      }
    }
    rootIndices.push(i)
  }
  return { rootIndices, subtaskIds, childrenBySubtask }
}

export function splitTurns(events: readonly REvent[], lastKind?: string): REvent[][] {
  const turns: REvent[][] = [[]]
  for (const event of events) {
    if (event.kind === "user" && lastKind && lastKind !== "user") turns.push([])
    turns.at(-1)!.push(event)
    lastKind = event.kind
  }
  return turns
}
export const mapTurns = (events: readonly REvent[]) => splitTurns(events).filter((turn) => turn.length).map(mapTurn)

export function appendEvents(data: Transcript, events: readonly REvent[]): Transcript {
  const fresh = events.filter((e) => e.seq > data.newest)
  if (!fresh.length) return data
  const last = data.turns.at(-1)
  const [continuation, ...newTurns] = splitTurns(fresh, last?.events.at(-1)?.kind)
  const turns = data.turns.slice()
  if (continuation.length) {
    if (last) {
      turns[turns.length - 1] = appendToTurn(last, continuation)
    } else {
      turns.push(mapTurn(continuation))
    }
  }
  for (const turn of newTurns) turns.push(mapTurn(turn))
  return { ...data, newest: fresh.at(-1)!.seq, turns }
}

/** Fetch the history of one fixed snapshot in independent cursor ranges, including large ranges that span several pages. */
export async function allEvents(
  marks: number[],
  read: (after: number, through: number) => Promise<{ events: REvent[]; next: number | null }>,
): Promise<REvent[]> {
  const chunks: REvent[][] = []
  let job = 0
  await Promise.all(Array.from({ length: Math.min(4, marks.length) }, async () => {
    while (job < marks.length) {
      const i = job++, through = marks[i], events: REvent[] = []
      let after: number | null = marks[i - 1] ?? 0
      while (after !== null) {
        const page = await read(after, through)
        for (const event of page.events) events.push(event)
        after = page.next
      }
      chunks[i] = events
    }
  }))
  return chunks.flat()
}

/** the kinds of work a turn's counts are kept by, in the order they are read out */
export type WorkStatKey = "sub" | "run" | "read" | "changed" | "search" | "other" | "thought" | "failed"
/** what a folded turn names of its work: what it changed, what failed, then what it ran (commands before subtasks),
 * at most WORK_SUMMARY_MAX of them, kept in their usual order; the whole count goes on hover */
export const WORK_SUMMARY_MAX = 2
export const WORK_SUMMARY_RANK: readonly WorkStatKey[] = ["changed", "failed", "run", "sub", "read", "search", "other", "thought"]
export function workSummaryOf<T>(stats: readonly (readonly [WorkStatKey, T])[], max = WORK_SUMMARY_MAX): T[] {
  const keep = new Set(WORK_SUMMARY_RANK.filter((k) => stats.some((x) => x[0] === k)).slice(0, max))
  return stats.filter((x) => keep.has(x[0])).map((x) => x[1])
}
