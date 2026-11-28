import { useEffect, useMemo, useState, type ReactNode } from "react"
import { cn } from "cn"
import { AlertCircleIcon, ArrowDownUpIcon, CheckIcon, CopyIcon, FileCodeIcon, GitBranchIcon, MessageSquarePlusIcon } from "lucide-react"
import { CommitTrail, type TrailCommit } from "@/components/affect/commit-trail-clean"
import { diffWords } from "@/components/affect/inline-diff-clean"
import { Button } from "@/components/ui/button"
import type { ItemGitDiffFile, ItemGitResponse } from "@/gen"
import { useT, lang } from "@/i18n"
import { COPY_FEEDBACK_RESET_MS } from "./constants"
import { aggregateSessionFiles } from "./session-files"
import type { ComposerRefAttachment } from "./state"

export { aggregateSessionFiles }

export function renderUnifiedDiffLines(patch: string): ReactNode[] {
  const lines = patch.replace(/\n+$/, "").split("\n")
  const out: ReactNode[] = []
  let i = 0
  while (i < lines.length) {
    const l = lines[i]
    if (l.startsWith("-") && !l.startsWith("---")) {
      const remStart = i
      while (i < lines.length && lines[i].startsWith("-") && !lines[i].startsWith("---")) i++
      const addStart = i
      while (i < lines.length && lines[i].startsWith("+") && !lines[i].startsWith("+++")) i++
      const rem = lines.slice(remStart, addStart)
      const add = lines.slice(addStart, i)
      const pairs = Math.min(rem.length, add.length)
      const segs = Array.from({ length: pairs }, (_, p) => diffWords(rem[p].slice(1), add[p].slice(1)))
      rem.forEach((line, idx) => {
        const s = idx < pairs ? segs[idx] : null
        out.push(
          <div key={`r-${remStart + idx}`} className="bg-destructive/10 px-3 py-0.5 whitespace-pre">
            {s ? (
              <>
                <span className="select-none text-destructive">−</span>
                {s.map((seg, j) =>
                  seg.type === "equal" ? (
                    <span key={j}>{seg.text}</span>
                  ) : seg.remove ? (
                    <del key={j} className="rounded-xs bg-destructive/22 no-underline">
                      {seg.remove}
                    </del>
                  ) : null,
                )}
              </>
            ) : (
              line
            )}
          </div>,
        )
      })
      add.forEach((line, idx) => {
        const s = idx < pairs ? segs[idx] : null
        out.push(
          <div key={`a-${addStart + idx}`} className="bg-success/10 px-3 py-0.5 whitespace-pre">
            {s ? (
              <>
                <span className="select-none text-success">+</span>
                {s.map((seg, j) =>
                  seg.type === "equal" ? (
                    <span key={j}>{seg.text}</span>
                  ) : seg.insert ? (
                    <ins key={j} className="rounded-xs bg-success/22 no-underline">
                      {seg.insert}
                    </ins>
                  ) : null,
                )}
              </>
            ) : (
              line
            )}
          </div>,
        )
      })
      continue
    }
    out.push(
      <div
        key={i}
        className={cn(
          "px-3 py-0.5 whitespace-pre",
          l.startsWith("@@")
            ? "bg-blue/8 text-muted-foreground"
            : l.startsWith("+")
              ? "bg-success/10 text-foreground"
              : "text-foreground/85",
        )}
      >
        {l || " "}
      </div>,
    )
    i++
  }
  return out
}

function splitPath(full: string): { dir: string; name: string } {
  const parts = full.split("/")
  const name = parts.pop() || full
  return { dir: parts.join("/"), name }
}

function inferCommitKind(subject: string): string | undefined {
  const m = /^(feat|fix|docs|refactor|test|perf|chore|ci|build)\b/i.exec(subject.trim())
  return m ? m[1].toLowerCase() : undefined
}

export function GitWorkbenchPane({
  itemId,
  git,
  loading = false,
  error = null,
  onRetry,
  branchFallback,
  sessionIds,
  onOpenDiffTab,
  onAttachRef,
}: {
  itemId?: string
  git: ItemGitResponse | null
  loading?: boolean
  error?: string | null
  onRetry?: () => void
  branchFallback?: string
  sessionIds: string[]
  onOpenDiffTab?: (path: string) => void
  onAttachRef?: (ref: ComposerRefAttachment) => void
}) {
  const t = useT()
  const [sub, setSub] = useState<"diff" | "commits">("diff")
  const [chronoAsc, setChronoAsc] = useState(true)
  const [viewed, setViewed] = useState<string[]>([])
  const [copiedBranch, setCopiedBranch] = useState(false)

  // Reset per-file reviewed checkmarks whenever the user switches to a different item.
  useEffect(() => {
    setViewed([])
  }, [itemId])

  const transcriptFallbackFiles = useMemo(() => aggregateSessionFiles(sessionIds), [sessionIds])
  const liveReady = git?.status === "ready"
  // Distinguish "live git ready & clean" (empty array) from "live git unavailable" (transcript fallback with explicit banner).
  const files = liveReady ? git.files : !loading && !error ? transcriptFallbackFiles : []
  const usingFallback = !liveReady && !loading && !error && transcriptFallbackFiles.length > 0
  const branchName = git?.branch ?? branchFallback ?? null

  const totalAdd = files.reduce((s, f) => s + f.added, 0)
  const totalDel = files.reduce((s, f) => s + f.removed, 0)

  const commitsChrono: TrailCommit[] = useMemo(() => {
    const raw = git?.commits ?? []
    // Backend `git log` returns newest first; chronological (old -> new) reverses it cleanly.
    const ordered = [...raw].reverse()
    return ordered.map((c) => ({
      id: c.abbrev,
      message: c.subject,
      body: c.body ?? undefined,
      author: { name: c.author },
      time: c.at,
      kind: inferCommitKind(c.subject),
    }))
  }, [git?.commits])

  const commitsShown = useMemo(
    () => (chronoAsc ? commitsChrono : [...commitsChrono].reverse()),
    [chronoAsc, commitsChrono],
  )

  const gitStateAttr = loading ? "loading" : error ? "error" : git?.status ?? "idle"

  return (
    <div className="flex flex-col gap-3.5" data-workbench-git={gitStateAttr}>
      {/* Quiet hairline-separated branch summary — zero heavy boxed card */}
      <div className="border-b border-border/60 pb-3">
        <div className="flex flex-wrap items-center gap-2">
          {branchName && (
            <span className="inline-flex items-center gap-1.5 rounded-md bg-blue/10 px-2 py-0.5 font-mono type-footnote font-medium text-blue">
              <GitBranchIcon className="size-3.5" />
              {branchName}
            </span>
          )}
          {git?.base && (
            <span className="type-footnote tabular-nums text-muted-foreground">
              {t("views:item.workbench.git.ahead", { base: git.base, count: git.commits.length })}
            </span>
          )}
          {git && git.dirty_files > 0 && (
            <span className="rounded-md bg-attention/14 px-1.5 py-0.5 type-footnote text-attention">
              {t("views:item.workbench.git.dirty", { count: git.dirty_files })}
            </span>
          )}
          {branchName && (
            <button
              type="button"
              onClick={() => {
                navigator.clipboard?.writeText(branchName).catch(() => {})
                setCopiedBranch(true)
                window.setTimeout(() => setCopiedBranch(false), COPY_FEEDBACK_RESET_MS)
              }}
              className="ml-auto inline-flex cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 type-footnote text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <CopyIcon className="size-3" />
              {copiedBranch ? t("views:item.workbench.git.copiedBranch") : t("views:item.workbench.git.copyBranch")}
            </button>
          )}
        </div>
        {(git?.worktree || files.length > 0) && (
          <div className="mt-1.5 flex flex-wrap items-center gap-2 font-mono type-footnote text-tertiary">
            {git?.worktree && <span className="truncate">{git.worktree}</span>}
            {files.length > 0 && (
              <span className="tabular-nums">
                {t("views:item.workbench.git.filesCount", { count: files.length })}{" "}
                <span className="text-success">+{totalAdd}</span>{" "}
                <span className={totalDel ? "text-destructive" : "text-tertiary"}>−{totalDel}</span>
              </span>
            )}
          </div>
        )}
      </div>

      {/* Sub-navigation: File Changes | Commits */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="inline-flex rounded-lg bg-muted p-0.5 type-footnote">
          <button
            type="button"
            onClick={() => setSub("diff")}
            className={cn(
              "cursor-pointer rounded-md px-2.5 py-1 transition-colors",
              sub === "diff" ? "bg-card font-medium text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
            )}
          >
            {t("views:item.workbench.git.subDiff", { count: files.length })}
          </button>
          <button
            type="button"
            onClick={() => setSub("commits")}
            className={cn(
              "cursor-pointer rounded-md px-2.5 py-1 transition-colors",
              sub === "commits" ? "bg-card font-medium text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
            )}
          >
            {t("views:item.workbench.git.subCommits")}
            {commitsChrono.length > 0 && <span className="ml-1 tabular-nums text-tertiary">{commitsChrono.length}</span>}
          </button>
        </div>

        {sub === "diff" && files.length > 0 && (
          <span className="type-footnote tabular-nums text-tertiary">
            {t("views:item.workbench.git.viewedProgress", { done: viewed.length, total: files.length })}
          </span>
        )}
        {sub === "commits" && commitsChrono.length > 1 && (
          <button
            type="button"
            onClick={() => setChronoAsc((v) => !v)}
            className="inline-flex cursor-pointer items-center gap-1 rounded-md px-2 py-0.5 type-footnote text-muted-foreground hover:bg-accent hover:text-foreground"
            data-git-commit-order={chronoAsc ? "asc" : "desc"}
          >
            <ArrowDownUpIcon className="size-3" />
            {chronoAsc ? t("views:item.workbench.git.orderAsc") : t("views:item.workbench.git.orderDesc")}
          </button>
        )}
      </div>

      {usingFallback && (
        <div className="rounded-lg bg-muted/55 px-3 py-2 type-footnote text-muted-foreground">
          {t("views:item.workbench.git.transcriptFallback")}
        </div>
      )}

      {loading && !git && (
        <div className="py-6 text-center type-callout text-muted-foreground" data-git-loading>
          {t("common:state.loading")}
        </div>
      )}

      {error && !loading && !git && (
        <div className="flex flex-col items-center gap-2 rounded-lg bg-destructive/6 px-3 py-5 text-center" data-git-error>
          <div className="inline-flex items-center gap-1.5 type-callout font-medium text-destructive">
            <AlertCircleIcon className="size-4" />
            <span>{t("views:item.workbench.loadFailed")}</span>
          </div>
          <p className="max-w-full break-words type-footnote text-muted-foreground">{error}</p>
          {onRetry && (
            <Button size="sm" variant="outline" onClick={onRetry} data-workbench-retry="git">
              {t("common:action.retry")}
            </Button>
          )}
        </div>
      )}

      {!loading && !(error && !git) && sub === "diff" && (
        files.length === 0 ? (
          <div className="py-6 text-center type-callout text-muted-foreground" data-git-empty={git?.status ?? "no_workspace"}>
            {git
              ? t(`views:item.workbench.git.empty.${git.status === "ready" ? "clean" : git.status}`)
              : t("views:item.workbench.git.empty.no_workspace")}
          </div>
        ) : (
          <div className="flex flex-col divide-y divide-border/60 rounded-xl border border-border/60">
            {files.map((f) => {
              const isViewed = viewed.includes(f.path)
              const { dir, name } = splitPath(f.path)
              const code = f.status === "added" ? "A" : f.status === "deleted" ? "D" : f.status === "renamed" ? "R" : "M"
              return (
                <div key={f.path} className="overflow-hidden" data-git-file={f.path}>
                  <div className="flex items-center gap-2 bg-muted/35 px-3 py-2">
                    <span
                      className={cn(
                        "flex size-4.5 shrink-0 items-center justify-center rounded font-mono text-[10px] font-semibold",
                        code === "A"
                          ? "bg-success/15 text-success"
                          : code === "D"
                            ? "bg-destructive/14 text-destructive"
                            : "bg-blue/12 text-blue",
                      )}
                    >
                      {code}
                    </span>
                    <span className="min-w-0 flex-1 truncate font-mono type-footnote font-medium text-foreground" title={f.path}>
                      {dir && <span className="hidden text-muted-foreground sm:inline">{dir}/</span>}
                      <span>{name}</span>
                    </span>
                    <span className="shrink-0 font-mono type-footnote tabular-nums">
                      <span className="text-success">+{f.added}</span>{" "}
                      <span className={f.removed ? "text-destructive" : "text-tertiary"}>−{f.removed}</span>
                    </span>
                    <button
                      type="button"
                      onClick={() => setViewed((xs) => (xs.includes(f.path) ? xs.filter((x) => x !== f.path) : [...xs, f.path]))}
                      className={cn(
                        "inline-flex shrink-0 cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 type-footnote",
                        isViewed ? "bg-success/14 text-success" : "text-muted-foreground hover:bg-accent hover:text-foreground",
                      )}
                    >
                      <CheckIcon className="size-3" />
                      {isViewed ? t("views:item.workbench.git.viewed") : t("views:item.workbench.git.markViewed")}
                    </button>
                    {onAttachRef && (
                      <button
                        type="button"
                        onClick={() => onAttachRef({ label: f.path, hint: `+${f.added} −${f.removed}` })}
                        className="shrink-0 cursor-pointer rounded px-1.5 py-0.5 type-footnote text-muted-foreground hover:bg-accent hover:text-foreground"
                      >
                        {t("views:item.workbench.git.quoteComment")}
                      </button>
                    )}
                    {onOpenDiffTab && f.patch && (
                      <button
                        type="button"
                        data-git-open-tab
                        onClick={() => onOpenDiffTab(f.path)}
                        className="hidden shrink-0 cursor-pointer rounded px-1.5 py-0.5 type-footnote text-blue hover:bg-blue/10 sm:inline"
                      >
                        {t("views:item.workbench.git.openTab")}
                      </button>
                    )}
                  </div>
                  {!isViewed && (
                    f.binary ? (
                      <div className="px-3 py-2 type-footnote text-muted-foreground">{t("views:item.workbench.git.binaryDiff")}</div>
                    ) : f.patch ? (
                      <pre className="max-h-72 overflow-auto py-1.5 font-mono text-[11.5px] leading-[18px]">
                        {renderUnifiedDiffLines(f.patch)}
                      </pre>
                    ) : null
                  )}
                </div>
              )
            })}
          </div>
        )
      )}

      {!loading && !(error && !git) && sub === "commits" && (
        commitsShown.length === 0 ? (
          <div className="py-6 text-center type-callout text-muted-foreground" data-git-empty={git?.status ?? "no_workspace"}>
            {git
              ? t(`views:item.workbench.git.empty.${git.status === "ready" ? "clean" : git.status}`)
              : t("views:item.workbench.git.empty.no_workspace")}
          </div>
        ) : (
          <CommitTrail
            key={chronoAsc ? "asc" : "desc"}
            commits={commitsShown}
            branches={branchName ? [branchName, ...(git?.base ? [git.base] : [])] : undefined}
            defaultBranch={branchName ?? undefined}
            locale={lang()}
            labels={{
              title: t("views:item.workbench.git.commitsTitle"),
              committing: t("views:item.workbench.git.committing"),
              copy: t("views:item.workbench.git.copyHash"),
              copied: t("views:item.workbench.git.copiedHash"),
              commits: (n) => t("views:item.workbench.git.commitsCount", { count: n }),
              files: (n) => t("views:item.workbench.git.filesCount", { count: n }),
            }}
          />
        )
      )}

      {git?.truncated && (
        <p className="type-footnote text-muted-foreground">{t("views:item.workbench.git.truncated")}</p>
      )}
    </div>
  )
}

export function DiffTabPreview({
  file,
  branch,
  onAttachRef,
}: {
  file: ItemGitDiffFile
  branch?: string | null
  onAttachRef?: (ref: ComposerRefAttachment) => void
}) {
  const t = useT()
  return (
    <div className="flex flex-col gap-3" data-diff-tab={file.path}>
      <div className="flex flex-wrap items-center gap-2 border-b border-border/60 pb-2.5">
        <FileCodeIcon className="size-4 text-blue" />
        <div className="min-w-0 flex-1">
          <div className="truncate font-mono type-callout font-medium text-foreground">{file.path}</div>
          <div className="font-mono type-footnote text-muted-foreground">
            <span className="text-success">+{file.added}</span>{" "}
            <span className="text-destructive">−{file.removed}</span>
            {branch ? ` · ${branch}` : ""}
          </div>
        </div>
        {onAttachRef && (
          <Button size="xs" variant="outline" onClick={() => onAttachRef({ label: file.path, hint: `+${file.added} −${file.removed}` })}>
            <MessageSquarePlusIcon className="size-3" />
            {t("views:item.workbench.git.quoteComment")}
          </Button>
        )}
      </div>
      {file.binary ? (
        <div className="type-callout text-muted-foreground">{t("views:item.workbench.git.binaryDiff")}</div>
      ) : (
        <pre className="overflow-x-auto rounded-lg border border-border/60 py-2 font-mono text-[12px] leading-[19px]">
          {renderUnifiedDiffLines(file.patch)}
        </pre>
      )}
    </div>
  )
}
