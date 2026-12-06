import { useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { AccountsSummarySection } from "../../src/accounts"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { GitHubReposSection } from "../../src/github"
import { IntegrationsRoute } from "../../src/integrations"
import { hubSubs, st, useStore } from "../../src/store"

window.addEventListener("fixture-hub-event", (e) => {
  const ev = (e as CustomEvent<Record<string, unknown>>).detail
  hubSubs.forEach((f) => f({ rev: 1, ws: st.workspace?.id ?? "default", ...ev } as never))
})

document.documentElement.classList.toggle("dark", location.search.includes("dark"))
const withEmbedded = location.search.includes("embedded")

function Fixture() {
  useStore()
  const [hash, setHash] = useState(location.hash || "#/settings/connections")
  useEffect(() => {
    const onHash = () => setHash(location.hash || "#/settings/connections")
    window.addEventListener("hashchange", onHash)
    return () => window.removeEventListener("hashchange", onHash)
  }, [])
  /* `#/settings/connections[/<id>[/<sub>]]`, as App.tsx passes them */
  const clean = hash.replace(/^#\/?/, "")
  const parts = clean.split("/")
  const routed = parts[0] === "settings" && parts[1] === "connections"
  const id = routed ? parts[2] : undefined
  const sub = routed ? parts[3] : undefined
  return (
    <SidebarProvider>
      <main className="min-h-svh w-full min-w-0 bg-background">
        <IntegrationsRoute
          id={id}
          sub={sub}
          repoExtra={withEmbedded ? <GitHubReposSection /> : undefined}
          footerSlot={withEmbedded ? <AccountsSummarySection /> : undefined}
        />
      </main>
    </SidebarProvider>
  )
}

createRoot(document.getElementById("root")!).render(<Fixture />)
