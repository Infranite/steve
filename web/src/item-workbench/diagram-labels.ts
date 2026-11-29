import type { AgentLoopLabels } from "@/components/affect/agent-loop-clean"
import type { AgentMetroMapLabels } from "@/components/affect/agent-metro-map-clean"
import type { AgentPlanLabels } from "@/components/affect/agent-plan-clean"
import type { HandoffSwimlanesLabels } from "@/components/affect/handoff-swimlanes-clean"
import type { useT } from "@/i18n"

type TFn = ReturnType<typeof useT>

export function metroLabels(t: TFn): Partial<AgentMetroMapLabels> {
  return {
    empty: t("views:item.workbench.diagram.metroEmpty"),
    now: t("views:item.workbench.diagram.now"),
    station: t("views:item.workbench.diagram.station"),
    interchange: t("views:item.workbench.diagram.interchange"),
    stateNow: t("views:item.workbench.diagram.stateNow"),
    stateDone: t("views:item.workbench.diagram.stateDone"),
    stateAhead: t("views:item.workbench.diagram.stateAhead"),
    stateWaiting: t("views:item.workbench.diagram.stateWaiting"),
    stateFailed: t("views:item.workbench.diagram.stateFailed"),
    close: t("common:action.close"),
    linesAria: t("views:item.workbench.diagram.linesAria"),
    toolsAria: t("views:item.workbench.diagram.toolsAria"),
    stopOf: (index, total) => t("views:item.workbench.diagram.stopOf", { index, total }),
    approve: t("core:card.approve"),
    reject: t("core:card.reject"),
  }
}

export function loopLabels(t: TFn): Partial<AgentLoopLabels> {
  return {
    statusQueued: t("views:item.workbench.diagram.queued"),
    statusRunning: t("views:item.workbench.diagram.running"),
    statusDone: t("views:item.workbench.diagram.done"),
    statusFailed: t("views:item.workbench.diagram.stateFailed"),
    badgeFailed: (label) => t("views:item.workbench.diagram.badgeFailed", { label }),
    badgeRunning: (label) => t("views:item.workbench.diagram.badgeRunning", { label }),
    badgeDone: t("views:item.workbench.diagram.done"),
    badgePaused: t("views:item.workbench.diagram.paused"),
    badgeIdle: t("views:item.workbench.diagram.notStarted"),
    iteration: (n) => t("views:item.workbench.diagram.iteration", { n }),
    tokensShort: (n) => t("views:item.workbench.diagram.tokensShort", { n }),
    stepOf: (index, total) => t("views:item.workbench.diagram.stepOf", { index, total }),
    time: t("views:item.workbench.diagram.time"),
    tokens: t("views:item.workbench.diagram.tokens"),
    ran: t("views:item.workbench.diagram.ran"),
    notYet: t("views:item.workbench.diagram.notYet"),
    retry: t("common:action.retry"),
    wentBack: t("views:item.workbench.diagram.wentBack"),
    never: t("views:item.workbench.diagram.never"),
    pending: t("views:item.workbench.diagram.queued"),
    log: t("views:item.workbench.diagram.log"),
    screenshot: t("views:item.workbench.diagram.screenshot"),
    pass: t("views:item.workbench.diagram.pass"),
    fail: t("views:item.workbench.diagram.stateFailed"),
    close: t("common:action.close"),
  }
}

export function swimlanesLabels(t: TFn): Partial<HandoffSwimlanesLabels> {
  return {
    empty: t("views:item.workbench.diagram.swimEmpty"),
    countOf: (done, total) => t("views:item.workbench.diagram.countOf", { done, total }),
    statusQueued: t("views:item.workbench.diagram.queued"),
    statusActive: t("views:item.workbench.diagram.running"),
    statusWaiting: t("views:item.workbench.diagram.waiting"),
    statusDone: t("views:item.workbench.diagram.done"),
    statusFailed: t("views:item.workbench.diagram.stateFailed"),
    statusSkipped: t("views:item.stepSkipped"),
    stateFailed: t("views:item.workbench.diagram.stateFailed"),
    stateWaiting: t("views:item.workbench.diagram.stateWaiting"),
    stateActive: t("views:item.workbench.diagram.running"),
    stateDone: t("views:item.workbench.diagram.done"),
    stateQueued: t("views:item.workbench.diagram.notStarted"),
    kindPerson: t("views:item.workbench.diagram.kindPerson"),
    kindAgent: t("views:item.workbench.diagram.kindAgent"),
    kindTool: t("views:item.workbench.diagram.kindTool"),
    nodeApproval: t("views:item.workbench.diagram.nodeApproval"),
    nodeStart: t("views:item.workbench.diagram.nodeStart"),
    nodeEnd: t("views:item.workbench.diagram.nodeEnd"),
    nodeTask: t("views:item.workbench.diagram.nodeTask"),
    from: t("views:item.workbench.diagram.from"),
    to: t("views:item.workbench.diagram.to"),
    working: t("views:item.workbench.diagram.working"),
    idle: t("views:item.workbench.diagram.idle"),
    tasks: t("views:item.workbench.diagram.tasks"),
    done: t("views:item.workbench.diagram.done"),
    handedIn: t("views:item.workbench.diagram.handedIn"),
    handedOut: t("views:item.workbench.diagram.handedOut"),
    approve: t("core:card.approve"),
    reject: t("core:card.reject"),
    close: t("common:action.close"),
  }
}

export function planLabels(t: TFn): Partial<AgentPlanLabels> {
  return {
    statusPending: t("views:item.workbench.diagram.queued"),
    statusActive: t("views:item.workbench.diagram.running"),
    statusDone: t("views:item.workbench.diagram.done"),
    statusFailed: t("views:item.workbench.diagram.stateFailed"),
    statusSkipped: t("views:item.stepSkipped"),
    planSteps: (count) => t("views:item.workbench.diagram.planSteps", { count }),
    runningProgress: (current, total) => t("views:item.workbench.diagram.planProgress", { current, total }),
    stoppedFailed: (step) => t("views:item.workbench.diagram.planFailed", { step }),
    doneIn: (duration) => t("views:item.workbench.diagram.planDoneIn", { duration }),
    skipped: t("views:item.stepSkipped"),
    retryFromHere: t("common:action.retry"),
    addStep: t("views:item.workbench.diagram.addStep"),
  }
}
