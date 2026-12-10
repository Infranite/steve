import { useEffect, useState } from "react"
import { mountFixture } from "./mount"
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
  const parts = hash.replace(/^#\/?/, "").split("?")[0].split("/")
  const isConnections = parts[0] === "settings" && parts[1] === "connections"
  const isAccount = isConnections && parts[2] === "accounts"
  const accountId = isAccount ? parts[3] : undefined
  const providerId = isConnections && !isAccount ? parts[2] : undefined
  return <SidebarProvider><main className="mx-auto h-svh w-full max-w-3xl overflow-hidden">
    {isAccount ? <AccountsRoute route={hash} id={accountId} /> : <IntegrationsRoute id={providerId} />}
  </main></SidebarProvider>
}
void mountFixture(<Fixture />)
