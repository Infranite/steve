import { mountFixture } from "./mount"
import "../../src/index.css"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { TooltipProvider } from "../../src/components/ui/tooltip"
import { PendingContacts } from "../../src/people/pending"
import { OrgView } from "../../src/people/org"
import { ContactView } from "../../src/people/contact"
import { ProposalCard } from "../../src/config-ui"
import { DecisionCard } from "../../src/thread/decision-card"
import { hubSubs, orphans, st, useStore } from "../../src/store"
import { seedDecisionViews } from "./view-data"
import { decisionView } from "./wire-views"

const params = new URLSearchParams(location.search)
const mePartyId = params.get("mePartyId")
if (mePartyId) {
  st.me = { user_id: "usr_me", party_id: mePartyId, name: "Morgan", login: "morgan", role: "owner" }
}
window.addEventListener("fixture-hub-event", (e) => {
  const ev = (e as CustomEvent<Record<string, unknown>>).detail
  hubSubs.forEach((f) => f({ rev: 1, ws: st.workspace?.id ?? "default", ...ev } as never))
})
const proposal = { state: "draft", title: "Update profile", changes: [
  { label: "Project", from: "(empty)", to: "Release tooling" },
  { label: "Obsolete fact", from: "Old role", to: "(empty)" },
  { label: "Original note", from: "I work on reliable release tooling. ".repeat(9), to: "I work on portable reliable release tooling. ".repeat(9) },
], apply: async () => {}, drop: async () => {}, undo: async () => {} }
if (location.search.includes("merge-decision")) {
  st.ready = true
  seedDecisionViews([
    decisionView({
      id: "dec_mp_2",
      ws: "default",
      kind: "propose",
      subject_type: "party_merge",
      subject_id: "mp_2",
      question: {
        kind: "key",
        template: {
          code: "party_merge",
          handle: "alex.work@example.test",
          into_name: "Alex",
          reason: {
            code: "me_name_and_domain",
            name: "Alex",
            domain: "corp.example",
            me_name: "Alex Rivera",
          },
        },
      },
      draft: "",
      options: ["merge", "not_same"],
      status: "open",
      created: Date.now() - 60_000,
    }),
  ])
}
function MergeDecisionView() {
  useStore()
  const current = orphans()[0]
  return current ? <div className="p-4"><DecisionCard i={current.i} showItem={false} /></div> : null
}
void mountFixture(
  <TooltipProvider delay={0}>
    <SidebarProvider>
      <main className="mx-auto h-svh w-full max-w-3xl overflow-hidden">
        {location.search.includes("merge-decision")
          ? <MergeDecisionView />
          : location.search.includes("proposal")
            ? <ProposalCard p={proposal} />
            : location.search.includes("me")
              ? <ContactView id="me" />
              : location.search.includes("org")
                ? <OrgView id="o1" />
                : location.search.includes("contact")
                  ? <ContactView id="c1" />
                  : <PendingContacts />}
      </main>
    </SidebarProvider>
  </TooltipProvider>,
)
