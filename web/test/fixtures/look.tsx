/* 设置 · 外观 with the real store: per-text-kind font sizes live per device in localStorage["steve-appearance"]
 * (web/src/themes), and reduced motion goes to the Hub (the browser test answers /api/settings and /api/shell)
 * and comes back through the state refresh, which puts it on <html>. ?theme=dark switches to dark. */
import { StrictMode } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { applyStoredLook } from "../../src/lib/motion"
import { TooltipProvider } from "../../src/components/ui/tooltip"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { SettingsView } from "../../src/manage"
import { refresh, useStore } from "../../src/store"

if (new URLSearchParams(location.search).get("theme") === "dark") document.documentElement.classList.add("dark")
applyStoredLook()
void refresh()
function Fixture() {
  useStore()
  return <SidebarProvider><main style={{ width: "100%", minWidth: 0 }}>
    <p className="type-title" data-sample-heading>标题 Heading</p>
    <p className="type-body" data-sample-body>正文 Body</p>
    <p className="text-sm" data-sample-sm>text-sm</p>
    <p className="type-footnote" data-sample-meta>次要 Meta</p>
    <p className="type-code" data-sample-code>const x = 1</p>
    <button type="button" data-sample-button>按钮</button>
    <SettingsView />
  </main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<StrictMode><TooltipProvider delay={0}><Fixture /></TooltipProvider></StrictMode>)
