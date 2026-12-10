import { StrictMode, useEffect, useState } from "react"
import { mountFixture } from "./mount"
import "../../src/index.css"
import ImPage from "../../src/channels/im"
import { SpaceView } from "../../src/channels/space"
import { SidebarProvider } from "../../src/components/ui/sidebar"
function Fixture() {
  const [space, setSpace] = useState("space")
  useEffect(() => { const switchSpace = () => setSpace("other"); window.addEventListener("fixture-switch", switchSpace); return () => window.removeEventListener("fixture-switch", switchSpace) }, [])
  return <SidebarProvider><main style={{ height: "100vh", width: "100%" }}>{location.search.includes("recent") ? <SpaceView id={space} /> : <ImPage key={space} space={space} />}</main></SidebarProvider>
}
void mountFixture(<StrictMode><Fixture /></StrictMode>)
