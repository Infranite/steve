import {
  FileTextIcon,
  GlobeIcon,
  PencilIcon,
  SearchIcon,
  TerminalIcon,
  WrenchIcon,
  type LucideIcon,
} from "lucide-react"
import { isActiveSubtaskStatus, subtaskOf, toolParent } from "../data/transcript-model"
import { describeSteveTool, resolveSteveToolLabel, unwrapSteveTool } from "../data/steve-tool-display"
import i18n, { t } from "../i18n"
import { steveToolIcon } from "../tool-icons"
import { summarizeShellCommand } from "./shell-summary"

const base = (p: string) => String(p || "").split("/").filter(Boolean).pop() ?? ""
const oneLine = (s: unknown) => String(s ?? "").replace(/\s+/g, " ").trim()

export type StepView = {
  I: LucideIcon
  verb: string
  subj: string
  mono: boolean
  /** Single-line / path-folded hover text. */
  full?: string
  /** Verbatim command preserving full paths and multiline/heredoc structure. */
  raw?: string
}
export type DoingStep = { text: string; concrete: boolean; isCommand: boolean; full?: string }

/** icon, verb and subject of one tool call, chosen by unified tool category rather than harness-specific tool names */
export function stepView(e: any[]): StepView {
  const rawTool = String(e[9] ?? ""), file = e[3] && e[3] !== "Steve" ? String(e[3]) : ""
  if (e[1] === "steve") {
    const u = unwrapSteveTool(rawTool, e[14])
    const verb = resolveSteveToolLabel(u.tool, (short) => {
      const label = i18n.getResource(i18n.language, "core", "steveTool." + short)
      return typeof label === "string" ? label : undefined
    })
    const subj = oneLine(e[10]) || file || oneLine(describeSteveTool(u.tool, u.args))
    return { I: steveToolIcon(u.tool) ?? WrenchIcon, verb: oneLine(verb || e[2]), subj, mono: false }
  }
  const tool = rawTool
  if (e[1] === "read") return { I: FileTextIcon, verb: t("core:transcript.read"), subj: base(file) || oneLine(e[2]), mono: true, full: file || undefined }
  if (e[1] === "edit") return { I: PencilIcon, verb: t("core:transcript.edit"), subj: base(file) || oneLine(e[2]), mono: true, full: file || undefined }
  if (e[1] === "fetch") return { I: GlobeIcon, verb: t("core:transcript.webSearch"), subj: oneLine(e[11] ?? e[3]), mono: false, full: e[11] != null ? String(e[11]) : undefined }
  if (e[1] === "search") return { I: SearchIcon, verb: t("core:transcript.search"), subj: oneLine(e[11] ?? e[3]), mono: true, full: e[11] != null ? String(e[11]) : undefined }
  if (e[1] === "run") {
    const cmd = String(e[11] ?? [e[2], e[3]].filter(Boolean).join(" "))
    const { summary, foldedFull } = summarizeShellCommand(cmd)
    return {
      I: TerminalIcon,
      verb: e[10] ? oneLine(e[10]) : t("core:transcript.run"),
      subj: summary || oneLine(cmd),
      mono: true,
      full: foldedFull || cmd,
      raw: cmd.trim() || cmd,
    }
  }
  return {
    I: WrenchIcon,
    verb: oneLine((tool || String(e[2] ?? "")).replace(/^mcp__[^_]+__/, "")),
    subj: oneLine(e[10] ?? e[11] ?? e[3]),
    mono: !e[10] && !!e[11],
  }
}

/** structured description of what the agent is doing right now on a single line */
export function doingStep(evs: any[]): DoingStep {
  const run = evs.findLast((e) => e[0] === "tool" && e[5] === 1 && !toolParent(e))
  if (run) {
    const v = stepView(run)
    const isCommand = run[1] === "run"
    const text = oneLine(v.subj ? `${v.verb} ${v.subj}` : v.verb)
    const full = isCommand && v.full ? oneLine(v.verb ? `${v.verb} ${v.full}` : v.full) : undefined
    return { text, concrete: true, isCommand, ...(full && full !== text ? { full } : {}) }
  }
  const runSub = evs.findLast((e) => {
    const s = subtaskOf(e)
    return s && isActiveSubtaskStatus(s.status)
  })
  if (runSub) {
    const sub = subtaskOf(runSub)!
    const origin = t(`core:subtask.origin.${sub.origin}`)
    const child = evs.findLast((e) => e[0] === "tool" && e[5] === 1 && toolParent(e) === sub.id)
    if (child) {
      const cv = stepView(child)
      const isCommand = child[1] === "run"
      const childLabel = oneLine(cv.subj ? `${cv.verb} ${cv.subj}` : cv.verb)
      const text = oneLine(`${origin} · ${childLabel}`)
      const childFull = isCommand && cv.full ? oneLine(cv.verb ? `${cv.verb} ${cv.full}` : cv.full) : ""
      const full = childFull ? oneLine(`${origin} · ${childFull}`) : undefined
      return { text, concrete: true, isCommand, ...(full && full !== text ? { full } : {}) }
    }
    return { text: oneLine(sub.title ? `${origin} · ${sub.title}` : origin), concrete: true, isCommand: false }
  }
  const last = evs[evs.length - 1]
  return {
    text: t(!last ? "core:transcript.preparing" : last[0] === "th" ? "core:transcript.thinking" : last[0] === "a" ? "core:transcript.replying" : last[0] === "ask" ? "core:transcript.awaitingApproval" : "core:transcript.processing"),
    concrete: false,
    isCommand: false,
  }
}

/** what the agent is doing right now, in one single line: "运行 npm test", "正在思考" */
export const doing = (evs: any[]): string => doingStep(evs).text

/** whether a turn's stop reason represents an execution failure rather than normal completion, cancellation, or stall */
export function isFailedStopReason(stopReason: string): boolean {
  const norm = stopReason.trim().toLowerCase()
  if (!norm || norm === "cancelled" || norm === "turn_stall_no_progress" || norm === "turn_stall_repeated_failure") {
    return false
  }
  return norm === "error" || norm === "failed" || norm.endsWith("_failed") || norm.endsWith("_error") || norm.startsWith("error:")
}

/** latest faulted system message on a turn, normalized to a single line */
export function faultedTextOf(evs: any[]): string {
  const ev = evs.findLast((e) => e[0] === "sys" && e[2] === "faulted")
  return ev ? oneLine(ev[1]) : ""
}
