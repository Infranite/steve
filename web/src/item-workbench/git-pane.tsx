import { useEffect, useMemo, useState } from "react"
import { cn } from "cn"
import {
  AlertCircleIcon,
  ArrowDownUpIcon,
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CopyIcon,
  FileCodeIcon,
  GitBranchIcon,
  MessageSquarePlusIcon,
} from "lucide-react"
import { CommitTrail, type TrailCommit } from "@/components/affect/commit-trail-clean"
import { renderUnifiedDiffLines } from "@/components/unified-diff"
import { Button } from "@/components/ui/button"
import type { ItemGitDiffFile, ItemGitResponse } from "@/gen"
import { useT, lang } from "@/i18n"
import { COPY_FEEDBACK_RESET_MS } from "./constants"
import { copyText } from "@/lib/clipboard"
import { toast } from "@/store"
import { aggregateSessionFiles, getSessionFilePatch } from "./session-files"
import { useItemGitDiff, type ComposerRefAttachment } from "./state"

export { aggregateSessionFiles, renderUnifiedDiffLines }

function splitPath(full: string): { dir: string; name: string } {
  const parts = full.split("/")
  const name = parts.pop() || full
  return { dir: parts.join("/"), name }
}

function inferCommitKind(subject: string): string | undefined {
  const m = /^(feat|fix|docs|refactor|test|perf|chore|ci|build)\b/i.exec(subject.trim())
  return m ? m[1].toLowerCase() : undefined
}

function canAttemptLiveDiff(gitStatus?: ItemGitResponse["status"] | null, itemId?: string | null): boolean {
  if (!itemId) return false
  return gitStatus == null || gitStatus === "ready" || gitStatus === "no_branch"
}

function FileDiffBody({
  itemId,
  path,
  file,
  head,
  gitStatus,
  sessionIds,
  compact = false,
}: {
  itemId?: string | null
  path: string
  file?: ItemGitDiffFile | null
  head?: string | null
  gitStatus?: ItemGitResponse["status"] | null
  sessionIds: string[]
  compact?: boolean
}) {
  const t = useT()
  const canTryLive = canAttemptLiveDiff(gitStatus, itemId)
  const isBinaryKnown = !!file?.binary
  const diffQuery = useItemGitDiff(itemId, path, {
    oldPath: file?.old_path ?? null,
    head: head ?? null,
    enabled: canTryLive && !isBinaryKnown,
  })
  const diff = diffQuery.data ?? null
  const transcriptPatch = useMemo(() => getSessionFilePatch(sessionIds, path), [path, sessionIds])

  if (isBinaryKnown || diff?.binary) {
    return (
      <div className={cn(compact ? "px-3 py-2 type-footnote" : "type-callout", "text-muted-foreground")}>
        {t("views:item.workbench.git.binaryDiff")}
      </div>
    )
  }

  if (canTryLive && diffQuery.loading && !diff) {
    return (
      <div
        className={cn(compact ? "px-3 py-3 type-footnote" : "py-4 type-callout", "text-muted-foreground")}
        data-diff-loading={path}
      >
        {t("views:item.workbench.git.diffLoading")}
      </div>
    )
  }

  if (diff?.status === "ready") {
    return (
      <div className="flex flex-col gap-1.5">
        {diff.truncated && (
          <div
            className="bg-attention/10 px-3 py-1.5 type-footnote text-attention"
            data-diff-truncated={path}
          >
            {t("views:item.workbench.git.diffTruncated")}
          </div>
        )}
        {diff.patch ? (
          <pre
            className={cn(
              "overflow-auto font-mono",
              compact
                ? "max-h-80 py-1.5 text-[11.5px] leading-[18px]"
                : "overflow-x-auto rounded-lg border border-border/60 py-2 text-[12px] leading-[19px]",
            )}
          >
            {renderUnifiedDiffLines(diff.patch)}
          </pre>
        ) : (
          <div className={cn(compact ? "px-3 py-2 type-footnote" : "py-2 type-callout", "text-muted-foreground")}>
            {t("views:item.workbench.git.diffEmpty")}
          </div>
        )}
      </div>
    )
  }

  if (transcriptPatch) {
    return (
      <div className="flex flex-col gap-1.5">
        <div
          className="bg-muted/55 px-3 py-1.5 type-footnote text-muted-foreground"
          data-diff-transcript-fallback={path}
        >
          {t("views:item.workbench.git.diffTranscriptFallback")}
        </div>
        <pre
          className={cn(
            "overflow-auto font-mono",
            compact
              ? "max-h-80 py-1.5 text-[11.5px] leading-[18px]"
              : "overflow-x-auto rounded-lg border border-border/60 py-2 text-[12px] leading-[19px]",
          )}
        >
          {renderUnifiedDiffLines(transcriptPatch)}
        </pre>
      </div>
    )
  }

  const isFailure =
    !!diffQuery.error ||
    diff?.status === "offline" ||
    diff?.status === "unavailable" ||
    diff?.status === "node_outdated"
  if (isFailure) {
    const detail =
      diffQuery.error?.message ||
      diff?.reason ||
      (diff?.status === "node_outdated"
        ? t("views:item.workbench.git.empty.node_outdated")
        : t("views:item.workbench.git.diffFailed"))
    return (
      <div
        className="flex flex-col items-start gap-2 rounded-lg bg-destructive/6 px-3 py-3"
        data-diff-error={path}
      >
        <div className="inline-flex items-center gap-1.5 type-footnote font-medium text-destructive">
          <AlertCircleIcon className="size-3.5" />
          <span>{detail}</span>
        </div>
        <Button size="xs" variant="outline" onClick={() => void diffQuery.reload()}>
          {t("common:action.retry")}
        </Button>
      </div>
    )
  }

  return (
    <div
      className={cn(compact ? "px-3 py-2 type-footnote" : "py-3 type-callout", "text-muted-foreground")}
      data-diff-empty={path}
    >
      {t("views:item.workbench.git.diffNotFound")}
    </div>
  )
}

export function GitWorkbenchPane({
  itemId,
  resetKey,
  git,
  loading = false,
  error = null,
  onRetry,
  branchFallback,
  sessionIds,
  onOpenDiffTab,
  onAttachRef,
}: {
  itemId?: string | null
  resetKey?: string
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
  const [expanded, setExpanded] = useState<Record<string, boolean>>({})
  const [copiedBranch, setCopiedBranch] = useState(false)

  const effectiveResetKey = resetKey ?? itemId ?? ""
  // Reset per-file reviewed & expanded UI state whenever the user switches to a different item/session.
  useEffect(() => {
    setViewed([])
    setExpanded({})
  }, [effectiveResetKey])

  const transcriptFallbackFiles = useMemo(() => aggregateSessionFiles(sessionIds), [sessionIds])
  const liveReady = git?.status === "ready"
  // Distinguish "live git ready & clean/merged" from "live git unavailable" (transcript fallback with explicit banner).
  const files = liveReady ? git.files : !loading && !error ? transcriptFallbackFiles : []
  const usingFallback = !liveReady && !loading && !error && transcriptFallbackFiles.length > 0
  const branchName = git?.branch ?? branchFallback ?? null

  const totalFilesCount = liveReady ? git.total_files : files.length
  const totalCommitsCount = liveReady ? git.total_commits : (git?.commits.length ?? 0)
  const totalAdd = liveReady ? git.total_added : files.reduce((s, f) => s + f.added, 0)
  const totalDel = liveReady ? git.total_removed : files.reduce((s, f) => s + f.removed, 0)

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

  const gitStateAttr = loading && !git ? "loading" : error && !git ? "error" : git?.status ?? "idle"
  const canRetryStatus =
    !!onRetry &&
    (git?.status === "offline" || git?.status === "unavailable" || git?.status === "node_outdated")
  const emptyKey: Exclude<ItemGitResponse["status"], "ready"> | "merged" | "clean" = liveReady
    ? git.merged
      ? "merged"
      : "clean"
    : git && git.status !== "ready"
      ? git.status
      : "no_workspace"
  const emptyDataAttr = liveReady && git.merged ? "merged" : git?.status ?? "no_workspace"
  const emptyText: string =
    emptyKey === "merged"
      ? t("views:item.workbench.git.empty.merged")
      : emptyKey === "clean"
        ? t("views:item.workbench.git.empty.clean")
        : t(`views:item.workbench.git.empty.${emptyKey}`)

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
          {liveReady && git.merged ? (
            <span
              className="rounded-md bg-success/14 px-1.5 py-0.5 type-footnote font-medium text-success"
              data-git-merged
            >
              {t("views:item.workbench.git.mergedBadge")}
            </span>
          ) : git?.base ? (
            <span className="type-footnote tabular-nums text-muted-foreground">
              {t("views:item.workbench.git.ahead", { base: git.base, count: totalCommitsCount })}
            </span>
          ) : null}
          {git && git.dirty_files > 0 && (
            <span className="rounded-md bg-attention/14 px-1.5 py-0.5 type-footnote text-attention">
              {t("views:item.workbench.git.dirty", { count: git.dirty_files })}
            </span>
          )}
          {branchName && (
            <button
              type="button"
              onClick={async () => {
                const res = await copyText(branchName)
                if (!res.ok) {
                  console.warn("branch name copy failed", res.error)
                  toast(t("common:action.copyFailed"))
                  return
                }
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
        {(git?.worktree || totalFilesCount > 0) && (
          <div className="mt-1.5 flex flex-wrap items-center gap-2 font-mono type-footnote text-tertiary">
            {git?.worktree && <span className="truncate">{git.worktree}</span>}
            {totalFilesCount > 0 && (
              <span className="tabular-nums">
                {t("views:item.workbench.git.filesCount", { count: totalFilesCount })}{" "}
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
            {loading && !git
              ? t("views:item.workbench.git.subDiffLoading")
              : t("views:item.workbench.git.subDiff", { count: totalFilesCount })}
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
            {totalCommitsCount > 0 && <span className="ml-1 tabular-nums text-tertiary">{totalCommitsCount}</span>}
          </button>
        </div>

        {sub === "diff" && files.length > 0 && (
          <span className="type-footnote tabular-nums text-tertiary">
            {t("views:item.workbench.git.viewedProgress", { done: viewed.length, total: files.length })}
          </span>
        )}
        {sub === "commits" && commitsShown.length > 1 && (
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
        <div
          className="flex flex-col gap-1.5 rounded-lg bg-muted/55 px-3 py-2 type-footnote text-muted-foreground"
          data-git-fallback={git?.status ?? "no_workspace"}
        >
          <div>{t("views:item.workbench.git.transcriptFallback")}</div>
          {git && <div>{emptyText}</div>}
          {git?.reason && <div className="break-words font-mono text-[11px] opacity-85">{git.reason}</div>}
          {canRetryStatus && (
            <div>
              <Button size="xs" variant="outline" onClick={onRetry} data-workbench-retry="git">
                {t("common:action.retry")}
              </Button>
            </div>
          )}
        </div>
      )}

      {liveReady && git.truncated && (
        <div
          className="flex flex-col gap-1 rounded-lg border border-attention/30 bg-attention/10 px-3 py-2 type-footnote text-foreground"
          data-git-truncated
        >
          {git.omitted_files > 0 && (
            <div>
              {t("views:item.workbench.git.truncatedFiles", {
                shown: files.length,
                total: git.total_files,
                omitted: git.omitted_files,
              })}
            </div>
          )}
          {git.omitted_commits > 0 && (
            <div>
              {t("views:item.workbench.git.truncatedCommits", {
                shown: commitsChrono.length,
                total: git.total_commits,
                omitted: git.omitted_commits,
              })}
            </div>
          )}
          {git.omitted_files === 0 && git.omitted_commits === 0 && (
            <div>{t("views:item.workbench.git.truncated")}</div>
          )}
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

      {!(loading && !git) && !(error && !git) && sub === "diff" && (
        files.length === 0 ? (
          <div className="flex flex-col items-center gap-2 py-6 text-center" data-git-empty={emptyDataAttr}>
            <div className="type-callout text-muted-foreground">{emptyText}</div>
            {git?.reason && (
              <p className="max-w-full break-words font-mono type-footnote text-tertiary">{git.reason}</p>
            )}
            {canRetryStatus && (
              <Button size="sm" variant="outline" onClick={onRetry} data-workbench-retry="git">
                {t("common:action.retry")}
              </Button>
            )}
          </div>
        ) : (
          <div className="flex flex-col divide-y divide-border/60 rounded-xl border border-border/60">
            {files.map((f) => {
              const isViewed = viewed.includes(f.path)
              const isExpanded = !!expanded[f.path]
              const { dir, name } = splitPath(f.path)
              const code = f.status === "added" ? "A" : f.status === "deleted" ? "D" : f.status === "renamed" ? "R" : "M"
              return (
                <div key={f.path} className="overflow-hidden" data-git-file={f.path}>
                  <div className="flex items-center gap-2 bg-muted/35 px-3 py-2">
                    <button
                      type="button"
                      data-git-file-toggle
                      aria-expanded={isExpanded}
                      onClick={() => setExpanded((prev) => ({ ...prev, [f.path]: !prev[f.path] }))}
                      className="flex min-w-0 flex-1 cursor-pointer items-center gap-2 text-left"
                      title={
                        f.status === "renamed" && f.old_path
                          ? `${f.path} (${t("views:item.workbench.git.renamedFrom", { oldPath: f.old_path })})`
                          : f.path
                      }
                    >
                      {isExpanded ? (
                        <ChevronDownIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      ) : (
                        <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground" />
                      )}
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
                      <span className="min-w-0 flex-1 truncate font-mono type-footnote font-medium text-foreground">
                        {dir && <span className="hidden text-muted-foreground sm:inline">{dir}/</span>}
                        <span>{name}</span>
                      </span>
                    </button>
                    <span className="shrink-0 font-mono type-footnote tabular-nums">
                      <span className="text-success">+{f.added}</span>{" "}
                      <span className={f.removed ? "text-destructive" : "text-tertiary"}>−{f.removed}</span>
                    </span>
                    <button
                      type="button"
                      onClick={() => {
                        setViewed((xs) => (xs.includes(f.path) ? xs.filter((x) => x !== f.path) : [...xs, f.path]))
                        if (!isViewed) {
                          setExpanded((prev) => ({ ...prev, [f.path]: false }))
                        }
                      }}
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
                    {onOpenDiffTab && (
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
                  {isExpanded && (
                    <div className="border-t border-border/45">
                      <FileDiffBody
                        itemId={itemId}
                        path={f.path}
                        file={f}
                        head={git?.head ?? null}
                        gitStatus={git?.status ?? null}
                        sessionIds={sessionIds}
                        compact
                      />
                    </div>
                  )}
                </div>
              )
            })}
          </div>
        )
      )}

      {!(loading && !git) && !(error && !git) && sub === "commits" && (
        commitsShown.length === 0 ? (
          <div className="flex flex-col items-center gap-2 py-6 text-center" data-git-empty={emptyDataAttr}>
            <div className="type-callout text-muted-foreground">{emptyText}</div>
            {git?.reason && (
              <p className="max-w-full break-words font-mono type-footnote text-tertiary">{git.reason}</p>
            )}
            {canRetryStatus && (
              <Button size="sm" variant="outline" onClick={onRetry} data-workbench-retry="git">
                {t("common:action.retry")}
              </Button>
            )}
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
    </div>
  )
}

export function DiffTabPreview({
  itemId,
  path,
  file,
  head,
  branch,
  gitStatus,
  sessionIds,
  onAttachRef,
}: {
  itemId?: string | null
  path: string
  file?: ItemGitDiffFile | null
  head?: string | null
  branch?: string | null
  gitStatus?: ItemGitResponse["status"] | null
  sessionIds: string[]
  onAttachRef?: (ref: ComposerRefAttachment) => void
}) {
  const t = useT()
  const added = file?.added ?? 0
  const removed = file?.removed ?? 0
  return (
    <div className="flex flex-col gap-3" data-diff-tab={path}>
      <div className="flex flex-wrap items-center gap-2 border-b border-border/60 pb-2.5">
        <FileCodeIcon className="size-4 text-blue" />
        <div className="min-w-0 flex-1">
          <div className="truncate font-mono type-callout font-medium text-foreground">{path}</div>
          <div className="font-mono type-footnote text-muted-foreground">
            <span className="text-success">+{added}</span>{" "}
            <span className="text-destructive">−{removed}</span>
            {file?.status === "renamed" && file.old_path ? ` · ${t("views:item.workbench.git.renamedFrom", { oldPath: file.old_path })}` : ""}
            {branch ? ` · ${branch}` : ""}
          </div>
        </div>
        {onAttachRef && (
          <Button size="xs" variant="outline" onClick={() => onAttachRef({ label: path, hint: `+${added} −${removed}` })}>
            <MessageSquarePlusIcon className="size-3" />
            {t("views:item.workbench.git.quoteComment")}
          </Button>
        )}
      </div>
      <FileDiffBody
        itemId={itemId}
        path={path}
        file={file}
        head={head}
        gitStatus={gitStatus}
        sessionIds={sessionIds}
      />
    </div>
  )
}
