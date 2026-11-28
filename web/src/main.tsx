import { StrictMode } from "react"
import { createRoot } from "react-dom/client"
import { languageReady } from "./i18n/index.ts"
import "@fontsource-variable/geist"
import "@fontsource-variable/geist-mono"
import "./index.css"
import App from "./App.tsx"
import "@/themes" /* the theme and per-kind font sizes chosen on this device, on <html> before the first paint */
import { applyStoredLook } from "@/lib/motion"
import { deliveryRoute } from "@/delivery"
import { lazyView } from "@/lazy"
import { bindPageHub } from "@/hub"
import { setPageWorkspace } from "@/api"
import { systemApi } from "@/api/system"
import { startPerf } from "@/perf"
import { QueryClientProvider } from "@tanstack/react-query"
import { qc, takePatchTimes, takeSnapshotTimes } from "@/data/sync"

/* the type size and reduced motion this device saw last, until the Hub's settings arrive */
applyStoredLook()

const DeliveryPage = lazyView(() => import("@/delivery-page").then((m) => ({ default: m.DeliveryPage })))
const delivery = deliveryRoute(location.pathname)
const workspace = new URLSearchParams(location.search).get("ws")
if (delivery || workspace) {
  bindPageHub("")
  if (!delivery?.shared && workspace) setPageWorkspace(workspace)
}
// Share pages must not start the authenticated application, its state requests or its event stream.
if (!delivery?.shared) startPerf((r) => systemApi.webPerf(r), 60_000, takePatchTimes, takeSnapshotTimes)
// Wait to render instead of blocking module evaluation: the locale chunk can share code with the entry.
void languageReady.then(() => {
  createRoot(document.getElementById("root")!).render(<StrictMode>{delivery?.shared ? <DeliveryPage id={delivery.id} shared /> : <QueryClientProvider client={qc}><App deliveryId={delivery?.id} /></QueryClientProvider>}</StrictMode>)
})
