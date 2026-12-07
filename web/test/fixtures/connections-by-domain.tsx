import { useEffect, useState } from "react"
import { mountFixture } from "./mount"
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
const withSections = location.search.includes("sections")

function Fixture() {
  useStore()
  const [hash, setHash] = useState(location.hash || "#/settings/connections")
  useEffect(() => {
    const onHash = () => setHash(location.hash || "#/settings/connections")
    window.addEventListener("hashchange", onHash)
    return () => window.removeEventListener("hashchange", onHash)
  }, [])
  const clean = hash.replace(/^#\/?/, "")
  const parts = clean.split("/")
  const isSettingsConn = parts[0] === "settings" && parts[1] === "connections"
  const id = isSettingsConn ? parts[2] : undefined
  const sub = isSettingsConn ? parts[3] : undefined
  return (
    <SidebarProvider>
      <main className="min-h-svh w-full min-w-0 bg-background">
        <IntegrationsRoute
          id={id}
          sub={sub}
          repoExtra={withSections ? <GitHubReposSection /> : undefined}
          footerSlot={withSections ? <AccountsSummarySection /> : undefined}
        />
      </main>
    </SidebarProvider>
  )
}

void mountFixture(<Fixture />)
