import { useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { AccountsRoute } from "../../src/accounts"
import { IntegrationsRoute } from "../../src/integrations"

function Fixture() {
  const [hash, setHash] = useState(location.hash)
  useEffect(() => {
    const change = () => setHash(location.hash)
    window.addEventListener("hashchange", change)
    return () => window.removeEventListener("hashchange", change)
  }, [])
  const parts = hash.replace(/^#\/?/, "").split("/")
  const isIntegrations = parts[0] === "integrations"
  const accountId = parts[0] === "settings" && parts[1] === "connections" && parts[2] === "accounts" ? parts[3] : parts[1]
  return <SidebarProvider><main className="mx-auto h-svh w-full max-w-3xl overflow-hidden">
    {isIntegrations ? <IntegrationsRoute id={parts[1]} /> : <AccountsRoute route="accounts" id={accountId} />}
  </main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<Fixture />)
