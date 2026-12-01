import { useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { SidebarInset, SidebarProvider } from "../../src/components/ui/sidebar"
import { Toaster } from "../../src/components/ui/toaster"
import { TooltipProvider } from "../../src/components/ui/tooltip"
import { languageReady } from "../../src/i18n"
import { MobileTabs, Sidebar } from "../../src/shell"
import { useStore } from "../../src/store"
import { resolvedTheme, Segmented, setTheme } from "../../src/ui"
import { ItemView } from "../../src/views"
import { initPrototypeFixtures, SCENARIOS, updateSeededEditingTranscript, type ScenarioId } from "./item-files-prototype/data"
import { FilesWorkspace } from "./item-files-prototype/files-workspace"

const params = new URLSearchParams(location.search)
const initialMode = (params.get("mode") as "baseline" | "overview" | "files") || "overview"
const initialScenario: ScenarioId = params.get("scenario") === "deliverables" ? "deliverables" : "git"
const initialLayout = params.get("layout") === "split-sessions" ? "split-sessions" : "default"
const initialEditing = params.get("editing") === "1"
const initialQuoted = params.get("quoted") === "1"
const initialDrawerOpen = params.get("drawer") === "1"
const initialWithDecision = params.get("decision") === "1" || initialLayout === "split-sessions"
const cleanMode = params.get("clean") === "1"
const previewParam = params.get("preview")

const PREVIEW_PATHS: Record<string, string> = {
  code: "src/limiter/window.rs",
  markdown: "outputs/demo-report.md",
  image: "assets/demo-chart.png",
  html: "outputs/demo-prototype.html",
  pdf: "docs/demo-research.pdf",
  sheet: "data/demo-budget.xlsx",
  word: "docs/demo-spec.docx",
  ppt: "outputs/demo-review.pptx",
}

if (params.has("dark")) {
  setTheme(params.get("dark") === "0" ? "light" : "dark")
} else {
  setTheme("light")
}

initPrototypeFixtures({ editing: initialEditing, withDecision: initialWithDecision })

function PrototypeApp() {
  useStore()
  const [mode, setMode] = useState<"baseline" | "overview" | "files">(initialMode)
  const [scenarioId, setScenarioId] = useState<ScenarioId>(initialScenario)
  const [editingActive, setEditingActive] = useState<boolean>(initialEditing)
  const [sidebarOpen, setSidebarOpen] = useState<boolean>(initialMode !== "files")
  const [controlsOpen, setControlsOpen] = useState<boolean>(false)

  const scenario = SCENARIOS[scenarioId]
  const isDark = resolvedTheme() === "dark"

  useEffect(() => {
    setSidebarOpen(mode !== "files")
  }, [mode])

  const toggleEditing = () => {
    const next = !editingActive
    setEditingActive(next)
    updateSeededEditingTranscript(next, initialWithDecision)
  }

  const switchControl =
    mode === "baseline" ? undefined : (
      <Segmented
        size="sm"
        value={mode === "files" ? "files" : "overview"}
        onChange={(next) => setMode(next as "overview" | "files")}
        options={[
          ["overview", "概览"],
          ["files", "文件"],
        ]}
        label="事项视图切换"
      />
    )

  return (
    <TooltipProvider delay={400}>
      <SidebarProvider
        open={sidebarOpen}
        onOpenChange={setSidebarOpen}
        className="h-[100dvh] min-h-0! bg-background text-foreground [--sidebar-width:15rem]"
      >
        <Sidebar route="items" />
        <SidebarInset className="relative min-w-0 overflow-hidden">
          <div className="min-h-0 flex-1">
            {mode === "files" ? (
              <FilesWorkspace
                scenario={scenario}
                isDark={isDark}
                layout={initialLayout}
                editingActive={editingActive}
                initialPreviewPath={previewParam ? PREVIEW_PATHS[previewParam] : undefined}
                initialQuoted={initialQuoted}
                initialDrawerOpen={initialDrawerOpen}
                headerExtra={switchControl}
                onSwitchToOverview={() => setMode("overview")}
                onToggleEditing={toggleEditing}
              />
            ) : (
              <ItemView id={scenario.itemId} headerExtra={switchControl} />
            )}
          </div>
        </SidebarInset>
        <MobileTabs route="items" />
        <Toaster />
      </SidebarProvider>

      {!cleanMode && mode !== "baseline" && (
        <div className="fixed bottom-4 right-4 z-50 hidden sm:block" data-demo-controls>
          {controlsOpen ? (
            <div className="flex flex-col gap-2 rounded-xl border border-border bg-popover/95 p-3 type-footnote shadow-[var(--sh-lg)] backdrop-blur-xl">
              <div className="flex items-center justify-between gap-4">
                <span className="font-medium text-foreground">原型演示控制</span>
                <button
                  type="button"
                  onClick={() => setControlsOpen(false)}
                  className="cursor-pointer text-muted-foreground hover:text-foreground"
                >
                  收起
                </button>
              </div>
              <div className="flex flex-wrap gap-1.5">
                <button
                  type="button"
                  onClick={() => setScenarioId("git")}
                  className={`cursor-pointer rounded-md px-2 py-1 ${scenarioId === "git" ? "bg-primary text-primary-foreground" : "bg-muted text-foreground"}`}
                >
                  场景 A：Git 代码 (MOCK-1)
                </button>
                <button
                  type="button"
                  onClick={() => setScenarioId("deliverables")}
                  className={`cursor-pointer rounded-md px-2 py-1 ${scenarioId === "deliverables" ? "bg-primary text-primary-foreground" : "bg-muted text-foreground"}`}
                >
                  场景 B：综合产出 (MOCK-2)
                </button>
              </div>
              <div className="flex flex-wrap gap-1.5">
                <button
                  type="button"
                  onClick={toggleEditing}
                  className="cursor-pointer rounded-md bg-muted px-2 py-1 text-foreground hover:bg-accent"
                >
                  {editingActive ? "停止模拟 Agent 正在改" : "模拟 Agent 正在改"}
                </button>
                <button
                  type="button"
                  onClick={() => setTheme(isDark ? "light" : "dark")}
                  className="cursor-pointer rounded-md bg-muted px-2 py-1 text-foreground hover:bg-accent"
                >
                  {isDark ? "切换亮色" : "切换暗色"}
                </button>
              </div>
            </div>
          ) : (
            <button
              type="button"
              onClick={() => setControlsOpen(true)}
              className="cursor-pointer rounded-full border border-border bg-popover/90 px-3 py-1.5 type-footnote text-muted-foreground shadow-[var(--lift)] backdrop-blur-xl hover:text-foreground"
            >
              演示控制 ▾
            </button>
          )}
        </div>
      )}
    </TooltipProvider>
  )
}

void languageReady.then(() => {
  createRoot(document.getElementById("root")!).render(<PrototypeApp />)
})
