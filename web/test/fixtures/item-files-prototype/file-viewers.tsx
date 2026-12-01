import { useEffect, useMemo, useState } from "react"
import { cn } from "cn"
import {
  ChevronLeftIcon,
  ChevronRightIcon,
  DownloadIcon,
  FileArchiveIcon,
  FileSpreadsheetIcon,
  FileTextIcon,
  InfoIcon,
  MessageSquarePlusIcon,
  MonitorIcon,
  PresentationIcon,
  RefreshCwIcon,
  SmartphoneIcon,
  ZoomInIcon,
} from "lucide-react"
import { Breadcrumb } from "@/components/affect/breadcrumb-clean"
import { CodeBlock } from "@/components/affect/code-block-clean"
import { Markdown } from "@/components/markdown"
import { renderUnifiedDiffLines } from "@/components/unified-diff"
import { Button } from "@/components/ui/button"
import { toast } from "@/store"
import { Segmented } from "@/ui"
import type { ProtoFile } from "./data"

function sessionNumber(sessionId?: string): string {
  if (!sessionId) return ""
  const m = /(\d+)$/.exec(sessionId)
  return m ? `#${m[1]}` : sessionId
}

function downloadProtoFile(file: ProtoFile) {
  const text =
    file.code ??
    file.markdown ??
    file.htmlDoc ??
    (file.wordSections
      ? file.wordSections.map((s) => `${s.heading}\n\n${s.paragraphs.join("\n")}`).join("\n\n")
      : file.pptSlides
        ? file.pptSlides.map((s) => `Slide ${s.page}: ${s.title}\n${s.bullets.join("\n")}`).join("\n\n")
        : `File: ${file.path} (${file.sizeLabel})`)
  const blob = new Blob([text], { type: "text/plain;charset=utf-8" })
  const url = URL.createObjectURL(blob)
  const a = document.createElement("a")
  a.href = url
  a.download = file.path.split("/").pop() || "file.txt"
  a.click()
  window.setTimeout(() => URL.revokeObjectURL(url), 0)
  toast(`已下载 ${a.download}`)
}

/**
 * Renders the 8 file-type previews (plus binary fallback) with the shared quiet
 * breadcrumb header, per-viewer mode switches, and structured "Quote to #n" action.
 */
export function FilePreviewPane({
  file,
  isDark,
  targetSessionId,
  targetSessionNo,
  editingActive,
  refreshed,
  onRefreshUpdated,
  onQuoteToSession,
}: {
  file: ProtoFile
  isDark: boolean
  targetSessionId: string
  targetSessionNo: number
  editingActive: boolean
  refreshed: boolean
  onRefreshUpdated: (path: string) => void
  onQuoteToSession: (sessionId: string, refLabel: string) => void
}) {
  const showUpdateNotice = editingActive && !!file.updatedByAgent && !refreshed
  const useUpdatedContent = editingActive && !!file.updatedByAgent && refreshed

  const initialMode = useMemo(() => {
    if (file.kind === "code") return file.changed && file.diffLines?.length ? "diff" : "source"
    if (file.kind === "markdown") return "preview"
    if (file.kind === "html") return "preview"
    if (file.kind === "ppt") return "slides"
    return "preview"
  }, [file.path, file.kind, file.changed, file.diffLines?.length])

  const [mode, setMode] = useState<string>(initialMode)
  const [selectedLines, setSelectedLines] = useState<[number, number]>([40, 44])
  const [mdAnchor, setMdAnchor] = useState<string>("§3.2")
  const [imgZoom, setImgZoom] = useState<"fit" | "100">("fit")
  const [htmlViewport, setHtmlViewport] = useState<"desktop" | "mobile">("desktop")
  const [pdfPage, setPdfPage] = useState<number>(4)
  const [pdfZoom, setPdfZoom] = useState<"fit" | "100">("fit")
  const [sheetIdx, setSheetIdx] = useState<number>(0)
  const [sheetSelection, setSheetSelection] = useState<{ startRow: number; endRow: number; colRange: string }>({
    startRow: 3,
    endRow: 4,
    colRange: "B3:D4",
  })
  const [wordSectionIdx, setWordSectionIdx] = useState<number>(2)
  const [pptPage, setPptPage] = useState<number>(6)

  useEffect(() => {
    setMode(initialMode)
    setSelectedLines([40, 44])
    setMdAnchor("§3.2")
    setImgZoom("fit")
    setHtmlViewport("desktop")
    setPdfPage(Math.min(4, file.pdfPages?.length ?? 1))
    setPdfZoom("fit")
    setSheetIdx(0)
    setSheetSelection({ startRow: 3, endRow: 4, colRange: "B3:D4" })
    setWordSectionIdx(Math.min(2, (file.wordSections?.length ?? 1) - 1))
    setPptPage(Math.min(6, file.pptSlides?.length ?? 1))
  }, [file.path, initialMode, file.pdfPages?.length, file.wordSections?.length, file.pptSlides?.length])

  const pathParts = file.path.split("/")
  const breadcrumbItems = pathParts.map((seg, idx) => ({
    label: seg,
    ...(idx < pathParts.length - 1 ? { onClick: () => undefined } : {}),
  }))

  const activeDiffLines =
    useUpdatedContent && file.updatedByAgent?.updatedDiffLines ? file.updatedByAgent.updatedDiffLines : file.diffLines
  const activeCode =
    useUpdatedContent && file.updatedByAgent?.updatedCode ? file.updatedByAgent.updatedCode : file.code

  const currentQuoteLabel = useMemo(() => {
    switch (file.kind) {
      case "code": {
        const [a, b] = selectedLines
        return a === b ? `${file.path}:${a}` : `${file.path}:${a}-${b}`
      }
      case "markdown":
        return mode === "source" ? `${file.path}:L12-18` : `${file.path} ${mdAnchor}`
      case "image":
        return file.path
      case "html":
        return mode === "source" ? `${file.path}:L24-42` : file.path
      case "pdf":
        return `${file.path} · 第 ${pdfPage} 页`
      case "sheet": {
        const sheetName = file.sheets?.[sheetIdx]?.name ?? "Sheet1"
        return `${file.path} · ${sheetName}!${sheetSelection.colRange}`
      }
      case "word": {
        const sec = file.wordSections?.[wordSectionIdx]
        return sec ? `${file.path} · "${sec.anchor}"` : file.path
      }
      case "ppt":
        return `${file.path} · 第 ${pptPage} 页`
      default:
        return file.path
    }
  }, [file, mode, selectedLines, mdAnchor, pdfPage, sheetIdx, sheetSelection, wordSectionIdx, pptPage])

  const modeOptions = useMemo(() => {
    if (file.kind === "code") {
      return file.changed && activeDiffLines?.length
        ? ([
            ["diff", "Diff"],
            ["source", "源码"],
          ] as const)
        : ([["source", "源码"]] as const)
    }
    if (file.kind === "markdown") {
      return file.changed && activeDiffLines?.length
        ? ([
            ["preview", "预览"],
            ["diff", "Diff"],
            ["source", "源码"],
          ] as const)
        : ([
            ["preview", "预览"],
            ["source", "源码"],
          ] as const)
    }
    if (file.kind === "html") {
      return [
        ["preview", "预览"],
        ["source", "源码"],
      ] as const
    }
    if (file.kind === "ppt") {
      return [
        ["slides", "伴随图"],
        ["outline", "逐页大纲"],
      ] as const
    }
    return null
  }, [file.kind, file.changed, activeDiffLines?.length])

  const themedHtml = useMemo(() => {
    if (!file.htmlDoc) return ""
    if (!isDark) return file.htmlDoc
    return file.htmlDoc.replace('<html lang="zh">', '<html lang="zh" class="dark">')
  }, [file.htmlDoc, isDark])

  const ownerSess = sessionNumber(file.sessionId)
  const effectiveAdd = (file.added ?? 0) + (useUpdatedContent && file.updatedByAgent ? file.updatedByAgent.added : 0)
  const effectiveDel = (file.removed ?? 0) + (useUpdatedContent && file.updatedByAgent ? file.updatedByAgent.removed : 0)

  return (
    <div className="flex h-full min-h-0 flex-col bg-background" data-file-viewer={file.path} data-file-kind={file.kind}>
      {/* Unified quiet top bar */}
      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border bg-background/95 px-3 py-2 sm:px-4">
        <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 gap-y-1">
          <Breadcrumb items={breadcrumbItems} separator="slash" className="steve-crumbs type-callout font-mono" />
          {ownerSess && (
            <span className="shrink-0 type-footnote text-muted-foreground">
              由 {ownerSess}{" "}
              {file.changeLabel === "A" || file.changeLabel === "新"
                ? "新建"
                : file.changeLabel === "D" || file.changeLabel === "删"
                  ? "删除"
                  : file.changeLabel?.includes("交付")
                    ? "交付"
                    : "修改"}
            </span>
          )}
          {(effectiveAdd > 0 || effectiveDel > 0) && (
            <span className="shrink-0 font-mono type-footnote tabular-nums">
              {effectiveAdd > 0 && <span className="text-success">+{effectiveAdd}</span>}
              {effectiveDel > 0 && <span className="ml-1 text-destructive">−{effectiveDel}</span>}
            </span>
          )}
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-1.5">
          {modeOptions && modeOptions.length > 1 && (
            <Segmented
              size="sm"
              value={mode}
              onChange={setMode}
              options={modeOptions}
              label="文件预览视角"
            />
          )}
          {file.kind === "html" && mode === "preview" && (
            <div className="inline-flex items-center rounded-lg border border-border bg-muted/45 p-0.5" data-html-viewport-toggle>
              <button
                type="button"
                aria-label="桌面视口"
                onClick={() => setHtmlViewport("desktop")}
                className={cn(
                  "flex size-6 cursor-pointer items-center justify-center rounded-md transition-colors",
                  htmlViewport === "desktop" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
                )}
              >
                <MonitorIcon className="size-3.5" />
              </button>
              <button
                type="button"
                aria-label="手机视口"
                onClick={() => setHtmlViewport("mobile")}
                className={cn(
                  "flex size-6 cursor-pointer items-center justify-center rounded-md transition-colors",
                  htmlViewport === "mobile" ? "bg-card text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
                )}
              >
                <SmartphoneIcon className="size-3.5" />
              </button>
            </div>
          )}
          <Button
            size="xs"
            variant="outline"
            onClick={() => onQuoteToSession(targetSessionId, currentQuoteLabel)}
            data-quote-to-session={targetSessionId}
          >
            <MessageSquarePlusIcon className="size-3.5" />
            <span>引用到 #{targetSessionNo}</span>
          </Button>
          <Button
            size="icon-xs"
            variant="ghost"
            className="text-muted-foreground"
            aria-label="下载原文件"
            title="下载原文件"
            onClick={() => downloadProtoFile(file)}
          >
            <DownloadIcon className="size-3.5" />
          </Button>
        </div>
      </div>

      {/* Quiet non-jumping update banner when an Agent updates the open file */}
      {showUpdateNotice && file.updatedByAgent && (
        <div
          role="status"
          data-file-updated-banner={file.path}
          className="flex shrink-0 items-center gap-2 border-b border-blue/20 bg-blue/[0.06] px-4 py-1.5 type-footnote text-foreground"
        >
          <InfoIcon className="size-3.5 shrink-0 text-blue" />
          <span className="min-w-0 flex-1 truncate">
            {sessionNumber(file.updatedByAgent.sessionId)} 刚刚更新了此文件 (+{file.updatedByAgent.added} −{file.updatedByAgent.removed})
          </span>
          <Button size="xs" variant="outline" onClick={() => onRefreshUpdated(file.path)} data-file-refresh={file.path}>
            <RefreshCwIcon className="size-3" />
            <span>刷新</span>
          </Button>
        </div>
      )}

      {/* Viewer body */}
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain p-4">
        {file.kind === "code" && mode === "diff" && activeDiffLines && (
          <div className="flex flex-col gap-3" data-code-diff-viewer>
            <div className="flex flex-wrap items-center justify-between gap-2 type-footnote text-muted-foreground">
              <span>点击任意行可选定引用行范围（当前选区：{currentQuoteLabel}）</span>
              <div className="flex items-center gap-1">
                <button
                  type="button"
                  onClick={() => setSelectedLines([40, 44])}
                  className={cn(
                    "cursor-pointer rounded-md px-2 py-0.5 transition-colors",
                    selectedLines[0] === 40 && selectedLines[1] === 44 ? "bg-blue/12 text-blue" : "hover:bg-accent",
                  )}
                >
                  L40-44
                </button>
                <button
                  type="button"
                  onClick={() => setSelectedLines([45, 48])}
                  className={cn(
                    "cursor-pointer rounded-md px-2 py-0.5 transition-colors",
                    selectedLines[0] === 45 && selectedLines[1] === 48 ? "bg-blue/12 text-blue" : "hover:bg-accent",
                  )}
                >
                  L45-48
                </button>
              </div>
            </div>
            <pre className="overflow-x-auto rounded-xl border border-border/75 bg-card py-2 font-mono text-[12px] leading-[20px]">
              {activeDiffLines.map((line, idx) => {
                const lineNo = 34 + idx
                const isSelected = lineNo >= selectedLines[0] && lineNo <= selectedLines[1]
                const isHunk = line.startsWith("@@")
                return (
                  <div
                    key={idx}
                    onClick={() => {
                      if (!isHunk) setSelectedLines([lineNo, Math.min(lineNo + 3, 34 + activeDiffLines.length - 1)])
                    }}
                    className={cn(
                      "flex items-stretch transition-colors",
                      !isHunk && "cursor-pointer",
                      isSelected && "ring-1 ring-inset ring-blue/40 bg-blue/[0.06]",
                    )}
                  >
                    <span className="w-11 shrink-0 select-none border-r border-border/50 px-2 py-0.5 text-right text-[11px] tabular-nums text-tertiary">
                      {isHunk ? "···" : lineNo}
                    </span>
                    <div className="min-w-0 flex-1">{renderUnifiedDiffLines([line])}</div>
                  </div>
                )
              })}
            </pre>
          </div>
        )}

        {file.kind === "code" && (mode === "source" || !activeDiffLines?.length) && activeCode && (
          <div className="flex flex-col gap-3" data-code-source-viewer>
            <CodeBlock
              code={activeCode}
              language={file.lang}
              filename={file.path}
              showLineNumbers
              highlightLines={Array.from({ length: selectedLines[1] - selectedLines[0] + 1 }, (_, i) => i + 8)}
              labels={{ copy: "复制", copied: "已复制" }}
            />
          </div>
        )}

        {file.kind === "markdown" && (
          <div className="mx-auto max-w-[720px]" data-markdown-viewer>
            {mode === "diff" && activeDiffLines ? (
              <pre className="overflow-x-auto rounded-xl border border-border/75 bg-card py-2 font-mono text-[12px] leading-[20px]">
                {renderUnifiedDiffLines(activeDiffLines)}
              </pre>
            ) : mode === "source" ? (
              <CodeBlock
                code={file.code ?? file.markdown ?? ""}
                language="markdown"
                filename={file.path}
                showLineNumbers
                labels={{ copy: "复制", copied: "已复制" }}
              />
            ) : (
              <div className="flex flex-col gap-3">
                <div className="flex flex-wrap items-center gap-1.5 type-footnote text-muted-foreground">
                  <span>段落锚点：</span>
                  {["§1", "§2", "§3.2"].map((anchor) => (
                    <button
                      key={anchor}
                      type="button"
                      onClick={() => setMdAnchor(anchor)}
                      className={cn(
                        "cursor-pointer rounded-md px-2 py-0.5 transition-colors",
                        mdAnchor === anchor ? "bg-blue/12 font-medium text-blue" : "bg-muted/60 hover:bg-accent",
                      )}
                    >
                      {anchor}
                    </button>
                  ))}
                </div>
                <div className="rounded-xl border border-border/75 bg-card px-5 py-4 shadow-[var(--lift)]">
                  <Markdown text={file.markdown ?? ""} className="type-body" />
                </div>
              </div>
            )}
          </div>
        )}

        {file.kind === "image" && file.imageDataUri && (
          <div className="flex h-full flex-col items-center justify-center gap-3" data-image-viewer>
            <div className="flex w-full items-center justify-between type-footnote text-muted-foreground">
              <span>{file.imageMeta}</span>
              <Segmented
                size="sm"
                value={imgZoom}
                onChange={(v) => setImgZoom(v as "fit" | "100")}
                options={[
                  ["fit", "适应窗口"],
                  ["100", "100%"],
                ]}
              />
            </div>
            <div className="flex w-full flex-1 items-center justify-center overflow-auto rounded-xl border border-border/75 bg-muted/35 p-4">
              {/* SVG and raster images always render via <img> rather than inline DOM */}
              <img
                src={file.imageDataUri}
                alt={file.path}
                className={cn("rounded-lg shadow-xs", imgZoom === "fit" ? "max-h-[520px] w-auto max-w-full object-contain" : "max-w-none")}
              />
            </div>
          </div>
        )}

        {file.kind === "html" && (
          <div className="flex h-full flex-col gap-2" data-html-viewer>
            {mode === "source" ? (
              <CodeBlock code={file.code ?? file.htmlDoc ?? ""} language="html" filename={file.path} showLineNumbers />
            ) : (
              <div className="flex flex-1 flex-col items-center justify-start overflow-auto rounded-xl border border-border/75 bg-muted/30 p-3">
                <div
                  className={cn(
                    "overflow-hidden rounded-xl border border-border bg-background shadow-[var(--lift)] transition-[width] duration-180",
                    htmlViewport === "mobile" ? "w-[360px]" : "w-full",
                  )}
                >
                  <div className="flex items-center justify-between border-b border-border bg-muted/40 px-3 py-1.5 type-footnote text-muted-foreground">
                    <span>隔离沙箱预览 · allow-scripts · 无凭证与 Steve API 访问</span>
                    <span>{htmlViewport === "mobile" ? "360px 手机" : "自适应桌面"}</span>
                  </div>
                  <iframe
                    title={file.path}
                    sandbox="allow-scripts"
                    referrerPolicy="no-referrer"
                    srcDoc={themedHtml}
                    className="block h-[420px] w-full border-0 bg-background"
                    data-html-sandbox-frame
                  />
                </div>
              </div>
            )}
          </div>
        )}

        {file.kind === "pdf" && file.pdfPages && (
          <div className="mx-auto flex max-w-[740px] flex-col gap-3" data-pdf-viewer>
            <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border/75 bg-muted/35 px-3 py-1.5 type-footnote">
              <div className="flex items-center gap-1.5">
                <Button
                  size="icon-xs"
                  variant="ghost"
                  disabled={pdfPage <= 1}
                  aria-label="上一页"
                  onClick={() => setPdfPage((p) => Math.max(1, p - 1))}
                >
                  <ChevronLeftIcon className="size-3.5" />
                </Button>
                <span className="tabular-nums text-foreground">
                  第 {pdfPage} / {file.pdfPages.length} 页
                </span>
                <Button
                  size="icon-xs"
                  variant="ghost"
                  disabled={pdfPage >= file.pdfPages.length}
                  aria-label="下一页"
                  onClick={() => setPdfPage((p) => Math.min(file.pdfPages!.length, p + 1))}
                >
                  <ChevronRightIcon className="size-3.5" />
                </Button>
              </div>
              <div className="flex items-center gap-2 text-muted-foreground">
                <ZoomInIcon className="size-3.5" />
                <button
                  type="button"
                  onClick={() => setPdfZoom((z) => (z === "fit" ? "100" : "fit"))}
                  className="cursor-pointer rounded px-1.5 py-0.5 hover:bg-accent hover:text-foreground"
                >
                  {pdfZoom === "fit" ? "适应页宽" : "100%"}
                </button>
              </div>
            </div>

            {(() => {
              const page = file.pdfPages[pdfPage - 1] ?? file.pdfPages[0]
              return (
                <article
                  className={cn(
                    "mx-auto flex w-full flex-col gap-4 rounded-xl border border-border bg-card p-6 shadow-[var(--lift)]",
                    pdfZoom === "fit" ? "max-w-[660px]" : "max-w-none",
                  )}
                  data-pdf-page={page.page}
                >
                  <div className="flex items-baseline justify-between border-b border-border/60 pb-3">
                    <div>
                      <div className="type-label text-tertiary">PDF PAGE {page.page}</div>
                      <h3 className="mt-1 type-title text-foreground">{page.title}</h3>
                      <p className="mt-0.5 type-callout text-muted-foreground">{page.subtitle}</p>
                    </div>
                  </div>
                  <div className="flex flex-col gap-3 type-body leading-relaxed text-foreground/90">
                    {page.body.map((p, i) => (
                      <p key={i}>{p}</p>
                    ))}
                  </div>
                  {page.callout && (
                    <div className="rounded-lg border border-blue/25 bg-blue/[0.06] px-4 py-3 type-callout text-foreground">
                      {page.callout}
                    </div>
                  )}
                  <div className="mt-4 flex items-center justify-between border-t border-border/60 pt-3 type-footnote text-tertiary">
                    <span>{file.pdfFooter ?? "Acme Demo · 示例文档"}</span>
                    <span className="tabular-nums">
                      {page.page} / {file.pdfPages.length}
                    </span>
                  </div>
                </article>
              )
            })()}
          </div>
        )}

        {file.kind === "sheet" && file.sheets && (
          <div className="flex h-full flex-col gap-3" data-sheet-viewer>
            {(() => {
              const sheet = file.sheets[sheetIdx] ?? file.sheets[0]
              return (
                <>
                  <div className="flex flex-wrap items-center justify-between gap-2 type-footnote text-muted-foreground">
                    <span className="inline-flex items-center gap-1.5">
                      <FileSpreadsheetIcon className="size-3.5 text-tertiary" />
                      <span>已选区域：{sheet.name}!{sheetSelection.colRange}（点击任意数据行可切换引用范围，悬停单元格查看公式）</span>
                    </span>
                  </div>
                  <div className="overflow-auto rounded-xl border border-border bg-card shadow-[var(--lift)]">
                    <table className="w-full border-collapse text-left type-footnote">
                      <thead className="sticky top-0 z-10 bg-muted/85 backdrop-blur-sm">
                        <tr>
                          <th className="w-10 border-b border-r border-border px-2 py-2 text-center font-mono text-tertiary">#</th>
                          {sheet.columns.map((col, ci) => (
                            <th key={ci} className="border-b border-r border-border/70 px-3 py-2 font-medium text-foreground last:border-r-0">
                              <span className="mr-1.5 font-mono text-[11px] text-tertiary">{String.fromCharCode(65 + ci)}</span>
                              {col}
                            </th>
                          ))}
                        </tr>
                      </thead>
                      <tbody>
                        {sheet.rows.map((row, ri) => {
                          const excelRow = ri + 2
                          const selected = excelRow >= sheetSelection.startRow && excelRow <= sheetSelection.endRow
                          return (
                            <tr
                              key={ri}
                              onClick={() =>
                                setSheetSelection({
                                  startRow: excelRow,
                                  endRow: excelRow,
                                  colRange: `B${excelRow}:D${excelRow}`,
                                })
                              }
                              className={cn(
                                "cursor-pointer transition-colors",
                                selected ? "bg-blue/[0.08]" : "hover:bg-accent/50",
                              )}
                              data-sheet-row={excelRow}
                            >
                              <td className="border-b border-r border-border/70 px-2 py-2 text-center font-mono tabular-nums text-tertiary">
                                {excelRow}
                              </td>
                              {row.cells.map((cell, ci) => (
                                <td
                                  key={ci}
                                  title={cell.formula ? `公式: ${cell.formula}` : undefined}
                                  className={cn(
                                    "border-b border-r border-border/60 px-3 py-2 tabular-nums last:border-r-0",
                                    cell.align === "right" && "text-right font-mono",
                                    selected && ci >= 1 && ci <= 3 && "font-medium text-blue",
                                  )}
                                >
                                  {cell.value}
                                </td>
                              ))}
                            </tr>
                          )
                        })}
                      </tbody>
                    </table>
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5" role="tablist" data-sheet-tabs>
                    {file.sheets.map((s, idx) => (
                      <button
                        key={s.name}
                        type="button"
                        role="tab"
                        aria-selected={sheetIdx === idx}
                        onClick={() => {
                          setSheetIdx(idx)
                          setSheetSelection({ startRow: 2, endRow: 3, colRange: "B2:D3" })
                        }}
                        className={cn(
                          "cursor-pointer rounded-lg px-2.5 py-1 type-footnote transition-colors",
                          sheetIdx === idx
                            ? "bg-card font-medium text-foreground shadow-xs ring-1 ring-border"
                            : "bg-muted/60 text-muted-foreground hover:text-foreground",
                        )}
                      >
                        {s.name}
                      </button>
                    ))}
                  </div>
                </>
              )
            })()}
          </div>
        )}

        {file.kind === "word" && file.wordSections && (
          <div className="mx-auto flex max-w-[700px] flex-col gap-3" data-word-viewer>
            <div className="flex items-center justify-between rounded-lg bg-muted/55 px-3 py-1.5 type-footnote text-muted-foreground">
              <span>结构预览 · 原版式请下载</span>
              <span>点击章节可选定引用</span>
            </div>
            <div className="flex flex-col gap-4 rounded-xl border border-border bg-card p-6 shadow-[var(--lift)]">
              {file.wordSections.map((sec, idx) => {
                const selected = wordSectionIdx === idx
                return (
                  <section
                    key={sec.heading}
                    onClick={() => setWordSectionIdx(idx)}
                    className={cn(
                      "cursor-pointer rounded-lg border p-3.5 transition-colors",
                      selected ? "border-blue/35 bg-blue/[0.04]" : "border-transparent hover:bg-accent/40",
                    )}
                  >
                    <h3 className="type-headline text-foreground">{sec.heading}</h3>
                    {sec.paragraphs.map((p, i) => (
                      <p key={i} className="mt-2 type-body text-foreground/85">
                        {p}
                      </p>
                    ))}
                    {sec.bullets && (
                      <ul className="mt-2 list-disc space-y-1 pl-5 type-callout text-foreground/85">
                        {sec.bullets.map((b, i) => (
                          <li key={i}>{b}</li>
                        ))}
                      </ul>
                    )}
                    {sec.table && (
                      <table className="mt-3 w-full border-collapse rounded-lg border border-border text-left type-footnote">
                        <thead className="bg-muted/60">
                          <tr>
                            {sec.table.headers.map((h) => (
                              <th key={h} className="border-b border-border px-3 py-1.5 font-medium">
                                {h}
                              </th>
                            ))}
                          </tr>
                        </thead>
                        <tbody>
                          {sec.table.rows.map((r, ri) => (
                            <tr key={ri}>
                              {r.map((cell, ci) => (
                                <td key={ci} className="border-b border-border/60 px-3 py-1.5">
                                  {cell}
                                </td>
                              ))}
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    )}
                  </section>
                )
              })}
            </div>
          </div>
        )}

        {file.kind === "ppt" && file.pptSlides && (
          <div className="flex h-full flex-col gap-3" data-ppt-viewer>
            {mode === "outline" ? (
              <div className="mx-auto flex w-full max-w-[720px] flex-col gap-3" data-ppt-outline>
                {file.pptSlides.map((sl) => (
                  <div
                    key={sl.page}
                    onClick={() => setPptPage(sl.page)}
                    className={cn(
                      "cursor-pointer rounded-xl border bg-card p-4 transition-colors",
                      pptPage === sl.page ? "border-blue/40 ring-1 ring-blue/20" : "border-border/80 hover:bg-accent/35",
                    )}
                  >
                    <div className="flex items-center gap-2 type-footnote text-muted-foreground">
                      <PresentationIcon className="size-3.5" />
                      <span className="font-mono">Slide {sl.page}</span>
                    </div>
                    <h4 className="mt-1 type-headline text-foreground">{sl.title}</h4>
                    <ul className="mt-2 list-disc space-y-1 pl-5 type-callout text-foreground/85">
                      {sl.bullets.map((b) => (
                        <li key={b}>{b}</li>
                      ))}
                    </ul>
                    <p className="mt-2 border-t border-border/50 pt-2 type-footnote text-muted-foreground">备注：{sl.notes}</p>
                  </div>
                ))}
              </div>
            ) : (
              <div className="flex min-h-0 flex-1 flex-col gap-3 sm:flex-row" data-ppt-slides>
                {/* Left thumbnail rail */}
                <div className="flex shrink-0 gap-2 overflow-x-auto sm:w-36 sm:flex-col sm:overflow-y-auto">
                  {file.pptSlides.map((sl) => {
                    const active = pptPage === sl.page
                    return (
                      <button
                        key={sl.page}
                        type="button"
                        onClick={() => setPptPage(sl.page)}
                        className={cn(
                          "flex shrink-0 cursor-pointer flex-col gap-1 rounded-lg border p-2 text-left transition-colors sm:w-full",
                          active
                            ? "border-blue/45 bg-blue/[0.06] ring-1 ring-blue/20"
                            : "border-border/75 bg-card hover:bg-accent/50",
                        )}
                      >
                        <div className="flex items-center justify-between font-mono text-[10px] text-tertiary">
                          <span>#{sl.page}</span>
                        </div>
                        <span className="line-clamp-2 text-[11px] font-medium leading-snug text-foreground">{sl.title}</span>
                      </button>
                    )
                  })}
                </div>

                {/* Main slide stage + speaker notes */}
                {(() => {
                  const sl = file.pptSlides[pptPage - 1] ?? file.pptSlides[0]
                  return (
                    <div className="flex min-w-0 flex-1 flex-col gap-3">
                      <div className="flex aspect-video w-full flex-col justify-between rounded-xl border border-border bg-card p-6 shadow-[var(--lift)]">
                        <div>
                          <div className="type-label text-tertiary">
                            SLIDE {sl.page} / {file.pptSlides!.length}
                          </div>
                          <h3 className="mt-1.5 type-title text-foreground">{sl.title}</h3>
                          <p className="mt-1 type-callout text-muted-foreground">{sl.subtitle}</p>
                        </div>

                        <div className="flex flex-col gap-4 sm:flex-row sm:items-end sm:justify-between">
                          <ul className="space-y-2 type-body text-foreground/90">
                            {sl.bullets.map((b) => (
                              <li key={b} className="flex items-start gap-2">
                                <span className="mt-2 size-1.5 shrink-0 rounded-full bg-foreground/60" />
                                <span>{b}</span>
                              </li>
                            ))}
                          </ul>
                          {sl.metric && (
                            <div className="shrink-0 rounded-xl border border-border bg-muted/45 px-4 py-3">
                              <div className="type-footnote text-muted-foreground">{sl.metric.label}</div>
                              <div className="mt-0.5 type-title tabular-nums text-foreground">{sl.metric.value}</div>
                              <div className="mt-0.5 type-footnote font-medium text-success">{sl.metric.delta}</div>
                            </div>
                          )}
                        </div>
                      </div>

                      <div className="rounded-xl border border-border/75 bg-muted/35 px-4 py-2.5 type-footnote text-muted-foreground">
                        <span className="font-medium text-foreground/85">演讲者备注（第 {sl.page} 页）：</span>
                        {sl.notes}
                      </div>
                    </div>
                  )
                })()}
              </div>
            )}
          </div>
        )}

        {file.kind === "binary" && (
          <div className="mx-auto mt-6 max-w-md rounded-xl border border-border bg-card p-6 text-center shadow-[var(--lift)]">
            <div className="mx-auto flex size-11 items-center justify-center rounded-xl bg-muted text-muted-foreground">
              <FileArchiveIcon className="size-5" />
            </div>
            <h3 className="mt-3 type-headline text-foreground">{file.path.split("/").pop()}</h3>
            <p className="mt-1 type-footnote text-muted-foreground">
              {file.sizeLabel} · 更新于 {file.updatedLabel}
            </p>
            <p className="mt-3 type-callout text-muted-foreground">{file.binaryNote}</p>
            <div className="mt-4 flex justify-center gap-2">
              <Button size="sm" variant="outline" onClick={() => onQuoteToSession(targetSessionId, file.path)}>
                <FileTextIcon className="size-3.5" />
                <span>引用到 #{targetSessionNo}</span>
              </Button>
              <Button size="sm" onClick={() => downloadProtoFile(file)}>
                <DownloadIcon className="size-3.5" />
                <span>下载原文件</span>
              </Button>
            </div>
          </div>
        )}
      </div>
    </div>
  )
}
