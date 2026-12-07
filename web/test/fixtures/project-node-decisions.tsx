import { mountFixture } from "./mount"
import "../../src/index.css"
import { Toaster } from "@/components/ui/toaster"
import { useOpenDecisions } from "@/data/sync"
import { api } from "@/api"
import type { DecisionPrompt, DecisionView } from "@/gen"
import { pendingCards, st, useStore } from "@/store"
import { DecisionCard } from "@/thread/decision-card"
import { fixtureBot, fixtureDecisionAnswer, seedDecisionViews } from "./view-data"
import { decisionView } from "./wire-views"

const q = new URLSearchParams(location.search)
document.documentElement.classList.toggle("dark", q.has("dark"))

st.bots.steve = fixtureBot({ id: "steve", n: "Steve" })

const nowMs = Date.now() - 4 * 60_000

function makePromptDecision(
  id: string,
  kind: "fail" | "propose",
  subjectType: string,
  subjectId: string,
  options: string[],
  template: DecisionPrompt,
): DecisionView {
  return decisionView({
    id,
    kind,
    subject_type: subjectType,
    subject_id: subjectId,
    question: { kind: "key", template },
    options,
    requested_by: kind === "propose" ? "bot:steve" : "steve",
    created: nowMs,
    tier: "decide",
  })
}

const views: DecisionView[] = [
  makePromptDecision(
    "dec_pn_proposal",
    "propose",
    "project_node_binding_proposal",
    "prj_pay:local",
    ["confirm", "reject"],
    {
      code: "project_node_binding_proposal",
      project_id: "prj_pay",
      project_name: "Payments API",
      node_id: "local",
      node_name: "local",
      mode: "directory",
      path: "/srv/workspaces/monorepo/services/long-service-package-name-for-wrap-check",
      proposed_by: "bot:steve",
      reason: "Switch this project back to the local monorepo checkout so integration checks can run.",
      last_error: "outside_roots",
    },
  ),
  makePromptDecision(
    "dec_pn_alert_auth",
    "fail",
    "project_node_access_alert",
    "prj_pay:local",
    ["recheck", "unbind"],
    {
      code: "project_node_access_alert",
      project_id: "prj_pay",
      project_name: "Payments API",
      node_id: "local",
      node_name: "local",
      mode: "directory",
      path: "/srv/workspaces/monorepo/services/payments",
      reason: "auth_failed",
      detail: null,
    },
  ),
  makePromptDecision(
    "dec_pn_alert_unauth",
    "fail",
    "project_node_access_alert",
    "prj_build:nod_studio",
    ["recheck", "unbind"],
    {
      code: "project_node_access_alert",
      project_id: "prj_build",
      project_name: "Mobile Shell",
      node_id: "nod_studio",
      node_name: "BuildRunner-01",
      mode: "directory",
      path: "/srv/builds/mobile-shell",
      reason: "node_unauthorized",
      detail: null,
    },
  ),
  makePromptDecision(
    "dec_pn_alert_outdated",
    "fail",
    "project_node_access_alert",
    "prj_core:nod_old",
    ["recheck", "unbind"],
    {
      code: "project_node_access_alert",
      project_id: "prj_core",
      project_name: "Core SDK",
      node_id: "nod_old",
      node_name: "LegacyNode",
      mode: "directory",
      path: "/srv/builds/core-sdk",
      reason: "unsupported_node",
      detail: null,
    },
  ),
  makePromptDecision(
    "dec_pn_alert_drift",
    "fail",
    "project_node_access_alert",
    "prj_docs:local",
    ["recheck", "unbind"],
    {
      code: "project_node_access_alert",
      project_id: "prj_docs",
      project_name: "Docs Portal",
      node_id: "local",
      node_name: "local",
      mode: "directory",
      path: "/srv/workspaces/docs-portal",
      reason: "invalid_target",
      detail: null,
    },
  ),
]

st.ready = true
seedDecisionViews(views)

const calls: Array<{ id: string; choice: string; text?: string }> = ((window as unknown as { __calls?: unknown[] }).__calls = []) as Array<{ id: string; choice: string; text?: string }>
api.decide = async (id, choice, text) => {
  calls.push({ id, choice, text })
  const target = views.find((v) => v.id === id)
  return fixtureDecisionAnswer({
    id,
    kind: target?.kind ?? "propose",
    subject_type: target?.subject_type ?? "item",
    result: { choice },
  })
}

function App() {
  useStore()
  const decisions = useOpenDecisions()
  const cards = pendingCards(decisions)
  return (
    <main className="mx-auto flex max-w-[680px] flex-col gap-4 px-4 py-6">
      {cards.map(({ i, w }) => (
        <DecisionCard key={w.decision} i={i} w={w} showItem={false} />
      ))}
      <Toaster />
    </main>
  )
}

void mountFixture(<App />)
