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
  /* `#/settings/connections/accounts/<id>` or `#/settings/connections/<provider>`, as App.tsx passes them */
  const parts = hash.replace(/^#\/?/, "").split("/")
  const isAccount = parts[2] === "accounts"
  return <SidebarProvider><main className="mx-auto h-svh w-full max-w-3xl overflow-hidden">
    {isAccount ? <AccountsRoute route="accounts" id={parts[3]} /> : <IntegrationsRoute id={parts[2]} />}
  </main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<Fixture />)
