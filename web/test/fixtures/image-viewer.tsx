import { StrictMode, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { ImageViewer, type ImageViewerItem } from "@/components/image-viewer"
import { Markdown } from "@/components/markdown"
import { Toaster } from "@/components/ui/toaster"
import { DeliveryView } from "@/delivery-page"

declare global {
  interface Window {
    __downloadAborted?: number
  }
}

window.__downloadAborted = 0

function svgDataUrl(w: number, h: number, label: string, bg: string): string {
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}"><rect width="${w}" height="${h}" fill="${bg}"/><text x="50%" y="50%" dominant-baseline="middle" text-anchor="middle" fill="#ffffff" font-family="sans-serif" font-size="48">${label}</text></svg>`
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`
}

const LARGE_SRC = svgDataUrl(1920, 1080, "Large 1920x1080", "#1d4ed8")
const TALL_SRC = svgDataUrl(1170, 50_000, "Tall 1170x50000", "#047857")
const STRIP_ITEMS: ImageViewerItem[] = Array.from({ length: 16 }, (_, i) => ({
  key: `strip-${i}`,
  name: `图-${i + 1}.svg`,
  src: svgDataUrl(1200, 800, `Slide ${i + 1}`, i % 2 === 0 ? "#334155" : "#475569"),
  onDownload:
    i === 0
      ? () => Promise.reject(new Error("模拟下载失败"))
      : i === 1
        ? (signal: AbortSignal) =>
            new Promise<void>((_resolve, reject) => {
              signal.addEventListener(
                "abort",
                () => {
                  window.__downloadAborted = (window.__downloadAborted ?? 0) + 1
                  reject(new DOMException("aborted", "AbortError"))
                },
                { once: true },
              )
            })
        : undefined,
}))

function Fixture() {
  const [singleOpen, setSingleOpen] = useState(false)
  const [tallOpen, setTallOpen] = useState(false)
  const [stripIndex, setStripIndex] = useState<number | null>(null)

  return (
    <main className="mx-auto flex max-w-3xl flex-col gap-6 p-4">
      <Toaster />
      <div className="flex flex-wrap gap-2">
        <button type="button" data-open-large onClick={() => setSingleOpen(true)} className="rounded border px-3 py-1.5">
          打开大图
        </button>
        <button type="button" data-open-tall onClick={() => setTallOpen(true)} className="rounded border px-3 py-1.5">
          打开超长图
        </button>
        <button type="button" data-open-strip onClick={() => setStripIndex(0)} className="rounded border px-3 py-1.5">
          打开多图
        </button>
      </div>

      <section data-case="md-gallery">
        <Markdown
          text={[
            "![已加载图](/api/files/md_loaded?ws=default)",
            "",
            "![延迟图](/api/files/md_slow?ws=default)",
            "",
            "![失败图](/api/files/md_fail?ws=default)",
          ].join("\n")}
        />
      </section>

      <section data-case="md-linked">
        <Markdown text="[![徽章](/api/files/md_badge?ws=default)](https://example.com)" />
      </section>

      <section data-case="delivery-image">
        <DeliveryView id="del_img" embedded />
      </section>

      <ImageViewer
        open={singleOpen}
        onOpenChange={setSingleOpen}
        items={[{ key: "large", name: "large.svg", src: LARGE_SRC }]}
        index={0}
        onIndexChange={() => {}}
      />

      <ImageViewer
        open={tallOpen}
        onOpenChange={setTallOpen}
        items={[{ key: "tall", name: "tall.svg", src: TALL_SRC }]}
        index={0}
        onIndexChange={() => {}}
      />

      <ImageViewer
        open={stripIndex !== null}
        onOpenChange={(open) => {
          if (!open) setStripIndex(null)
        }}
        items={STRIP_ITEMS}
        index={stripIndex ?? 0}
        onIndexChange={setStripIndex}
      />
    </main>
  )
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <Fixture />
  </StrictMode>,
)
