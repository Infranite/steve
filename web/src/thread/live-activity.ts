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
import { t } from "../i18n"
import { redactSecrets } from "../lib/redact"
import { steveToolIcon } from "../tool-icons"

const base = (p: string) => String(p || "").split("/").filter(Boolean).pop() ?? ""
const oneLine = (s: unknown) => String(s ?? "").replace(/\s+/g, " ").trim()
const cleanLine = (s: unknown) => redactSecrets(oneLine(s))

export type StepView = { I: LucideIcon; verb: string; subj: string; mono: boolean; full?: string }
export type DoingStep = { text: string; concrete: boolean; isCommand: boolean }

/** icon, verb and subject of one tool call, chosen by unified tool category rather than harness-specific tool names */
export function stepView(e: any[]): StepView {
  const tool = String(e[9] ?? ""), file = e[3] && e[3] !== "Steve" ? String(e[3]) : ""
  if (e[1] === "steve") return { I: steveToolIcon(tool) ?? WrenchIcon, verb: oneLine(e[2]), subj: cleanLine(e[10]), mono: false }
  if (e[1] === "read") return { I: FileTextIcon, verb: t("core:transcript.read"), subj: redactSecrets(base(file) || oneLine(e[2])), mono: true, full: file ? redactSecrets(file) : undefined }
  if (e[1] === "edit") return { I: PencilIcon, verb: t("core:transcript.edit"), subj: redactSecrets(base(file) || oneLine(e[2])), mono: true, full: file ? redactSecrets(file) : undefined }
  if (e[1] === "fetch") return { I: GlobeIcon, verb: t("core:transcript.webSearch"), subj: cleanLine(e[11] ?? e[3]), mono: false, full: e[11] != null ? redactSecrets(String(e[11])) : undefined }
  if (e[1] === "search") return { I: SearchIcon, verb: t("core:transcript.search"), subj: cleanLine(e[11] ?? e[3]), mono: true, full: e[11] != null ? redactSecrets(String(e[11])) : undefined }
  if (e[1] === "run") {
    const cmd = String(e[11] ?? [e[2], e[3]].filter(Boolean).join(" "))
    const safeCmd = redactSecrets(cmd)
    return { I: TerminalIcon, verb: e[10] ? cleanLine(e[10]) : t("core:transcript.run"), subj: oneLine(safeCmd), mono: true, full: safeCmd }
  }
  return {
    I: WrenchIcon,
    verb: oneLine((tool || String(e[2] ?? "")).replace(/^mcp__[^_]+__/, "")),
    subj: cleanLine(e[10] ?? e[11] ?? e[3]),
    mono: !e[10] && !!e[11],
  }
}

/** structured description of what the agent is doing right now on a single line */
export function doingStep(evs: any[]): DoingStep {
  const run = evs.findLast((e) => e[0] === "tool" && e[5] === 1 && !toolParent(e))
  if (run) {
    const v = stepView(run)
    return { text: cleanLine(v.subj ? `${v.verb} ${v.subj}` : v.verb), concrete: true, isCommand: run[1] === "run" }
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
      const childLabel = cleanLine(cv.subj ? `${cv.verb} ${cv.subj}` : cv.verb)
      return { text: cleanLine(`${origin} · ${childLabel}`), concrete: true, isCommand: child[1] === "run" }
    }
    return { text: cleanLine(sub.title ? `${origin} · ${sub.title}` : origin), concrete: true, isCommand: false }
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
  return ev ? cleanLine(ev[1]) : ""
}
