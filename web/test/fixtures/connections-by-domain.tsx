import { useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { IntegrationsRoute } from "../../src/integrations"
import { useStore } from "../../src/store"

document.documentElement.classList.toggle("dark", location.search.includes("dark"))

function Fixture() {
  useStore()
  const [hash, setHash] = useState(location.hash || "#/integrations")
  useEffect(() => {
    const onHash = () => setHash(location.hash || "#/integrations")
    window.addEventListener("hashchange", onHash)
    return () => window.removeEventListener("hashchange", onHash)
  }, [])
  const clean = hash.replace(/^#\/?/, "")
  const parts = clean.split("/")
  const id = parts[0] === "integrations" ? parts[1] : undefined
  const sub = parts[0] === "integrations" ? parts[2] : undefined
  return (
    <SidebarProvider>
      <main className="min-h-svh w-full min-w-0 bg-background">
        <IntegrationsRoute id={id} sub={sub} />
      </main>
    </SidebarProvider>
  )
}

createRoot(document.getElementById("root")!).render(<Fixture />)
