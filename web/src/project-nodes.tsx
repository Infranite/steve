/* Project <-> Node binding UI and reusable local/remote Node directory browser.
 * Organizes around the owner's tasks: surface broken/proposed bindings first,
 * answer where a project can run now, and give one-click repair paths for refusals. */
import { Fragment, useEffect, useRef, useState } from "react"
import {
  AlertTriangleIcon,
  CheckIcon,
  ChevronRightIcon,
  CornerLeftUpIcon,
  ExternalLinkIcon,
  FolderGit2Icon,
  FolderIcon,
  GitBranchIcon,
  PencilIcon,
  PlusIcon,
  RefreshCwIcon,
  ServerIcon,
  Trash2Icon,
  XIcon,
} from "lucide-react"
import { cn } from "cn"
import { api, type ModuleScope, type RBrowse, type RProject } from "@/api"
import { projectNodesApi } from "@/api/project-nodes"
import { Badge } from "@/components/affect/badge-clean"
import { Button as AffectButton } from "@/components/affect/button-clean"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { TextField } from "@/components/affect/text-field-clean"
import { Button } from "@/components/ui/button"
import { FieldDescription } from "@/components/ui/field"
import { Spinner } from "@/components/ui/spinner"
import { useHubQuery, type HubQuery } from "@/data/use-hub-query"
import { crumbs, emptyNote, lookUp, narrowed } from "@/dir-browse"
import type {
  ProjectNodeAccessReason,
  ProjectNodeBinding,
  ProjectNodeBindingMode,
  ProjectNodeBindingsResponse,
  ProjectNodeCandidate,
} from "@/gen"
import { hubBase } from "@/hub"
import { useT } from "@/i18n"
import { homeTilde } from "@/lib/path"
import {
  accessReasonRepair,
  browseErrorRepair,
  defaultBindMode,
  extractProjectAccessFailure,
  orderProjectNodeCandidates,
  summarizeProjectBindings,
  type StructuredAccessFailure,
} from "@/project-nodes-model"
import { patchProject, refresh, st, tm, toast } from "@/store"
import { Blank, Card, Fact, go, Loading, Meta, Section } from "@/ui"

const PROJECT_NODES_POLL_MS = 15_000
const DIR_BROWSE_DEBOUNCE_MS = 150

const activeScope = (): ModuleScope => ({ workspace: st.workspace?.id ?? "", hub: hubBase() })

export function useProjectNodes(projectId: string | undefined): HubQuery<ProjectNodeBindingsResponse> {
  const scope = activeScope()
  return useHubQuery<ProjectNodeBindingsResponse>(
    ["project-nodes", projectId ?? "", scope.workspace, scope.hub],
    (signal) => projectNodesApi.list(projectId!, scope, signal),
    {
      enabled: !!projectId,
      events: ["project", "node", "decision"],
      pollMs: PROJECT_NODES_POLL_MS,
    },
  )
}

function candidateName(t: ReturnType<typeof useT>, c: ProjectNodeCandidate): string {
  return c.name || (c.local ? t("pages:projects.nodes.localLabel") : c.id)
}

/** Reusable directory browser for both the Hub local Node and paired remote Nodes.
 *  Surfaces actionable repair links when a remote Node refuses browsing (exec off, upgrade needed, offline). */
export function DirBrowser({
  path,
  node,
  onPick,
  onSeen,
  onNavigate,
}: {
  path: string
  node: string
  onPick: (p: string) => void
  onSeen?: (git: boolean | null) => void
  onNavigate?: () => void
}) {
  const t = useT()
  const browseNode = node === "local" ? "hub" : node
  const [at, setAt] = useState<RBrowse | null>(null)
  const [typed, setTyped] = useState("")
  const [err, setErr] = useState<{ message: string; repair: ReturnType<typeof browseErrorRepair> } | null>(null)
  const [loadedNode, setLoadedNode] = useState(browseNode)
  const clicked = useRef(false)
  const onSeenRef = useRef(onSeen)
  onSeenRef.current = onSeen
  const pickDir = (p: string) => {
    clicked.current = true
    onPick(p)
  }

  useEffect(() => {
    let live = true
    if (loadedNode !== browseNode) {
      setAt(null)
      setTyped("")
      setErr(null)
      setLoadedNode(browseNode)
    }
    const waitMs = at && loadedNode === browseNode && !clicked.current ? DIR_BROWSE_DEBOUNCE_MS : 0
    const timer = setTimeout(async () => {
      try {
        const seen = await lookUp((p) => api.browse(p, browseNode), path)
        if (!live) return
        setAt(seen.at)
        setTyped(seen.typed)
        setErr(null)
        onSeenRef.current?.(seen.git)
      } catch (e) {
        if (!live) return
        setAt(null)
        setErr({
          message: e instanceof Error ? e.message : String(e),
          repair: browseErrorRepair(e, browseNode),
        })
      }
    }, waitMs)
    clicked.current = false
    return () => {
      live = false
      clearTimeout(timer)
    }
  }, [path, browseNode])

  if (err) {
    return (
      <div className="flex flex-col gap-1.5 rounded-lg border border-border/80 bg-muted/30 p-3" data-dir-browser-error>
        <FieldDescription className="type-footnote text-destructive">{err.message}</FieldDescription>
        {err.repair && (
          <div>
            <button
              type="button"
              className="type-footnote font-medium text-foreground underline underline-offset-2 hover:text-primary"
              data-dir-browser-repair={err.repair.kind}
              onClick={() => {
                onNavigate?.()
                go(err.repair!.href)
              }}
            >
              {t(`pages:projects.repairActions.${err.repair.kind}`)}
            </button>
          </div>
        )}
      </div>
    )
  }

  if (!at) {
    return (
      <div className="flex h-24 items-center justify-center rounded-lg border border-border">
        <Spinner className="size-4" />
      </div>
    )
  }

  const cs = crumbs(at.path)
  const abs = at.path.startsWith("/")
  const shown = narrowed(at, typed)
  const why = emptyNote(at, typed)
  const note = why ? t(`pages:projects.${why}`, { text: typed }) : ""

  return (
    <div className="overflow-hidden rounded-lg border border-border" data-dir-browser data-dir-browser-node={browseNode}>
      <div className="flex items-center gap-1 border-b border-border bg-muted/40 py-1 pr-2.5 pl-1">
        <Button
          type="button"
          size="icon-xs"
          variant="ghost"
          className="shrink-0 text-muted-foreground"
          disabled={at.parent == null}
          onClick={() => at.parent != null && pickDir(at.parent)}
          title={t("pages:projects.browseUp")}
          data-dir-up
        >
          <CornerLeftUpIcon />
        </Button>
        <div className="flex min-w-0 flex-1 items-center overflow-x-auto whitespace-nowrap type-code text-muted-foreground">
          {cs.map((c, i) => (
            <Fragment key={c.path}>
              {i > (abs ? 1 : 0) && <span className="px-0.5 text-tertiary">/</span>}
              <button
                type="button"
                onClick={() => pickDir(c.path)}
                className={cn(
                  "rounded-md px-1 py-0.5 hover:bg-accent hover:text-foreground",
                  i === cs.length - 1 && !typed && "text-foreground",
                )}
              >
                {c.name}
              </button>
            </Fragment>
          ))}
        </div>
        {at.git && !typed && (
          <span className="shrink-0 rounded-md bg-background px-1.5 py-0.5 type-label text-muted-foreground">git</span>
        )}
      </div>
      <div className="h-44 overflow-y-auto p-1">
        {note ? (
          <div className="px-3 py-4 text-center type-footnote text-muted-foreground">{note}</div>
        ) : (
          shown.map((x) => {
            const Icon = x.git ? FolderGit2Icon : FolderIcon
            return (
              <button
                key={x.path}
                type="button"
                onClick={() => pickDir(x.path)}
                className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left type-callout hover:bg-accent"
                data-dir={x.name}
              >
                <Icon className="size-4 shrink-0 text-muted-foreground" strokeWidth={1.5} />
                <span className="min-w-0 flex-1 truncate">{x.name}</span>
                {x.git && <span className="type-footnote text-muted-foreground">git</span>}
                <ChevronRightIcon className="size-3.5 shrink-0 text-tertiary" />
              </button>
            )
          })
        )}
        {at.more && !note && (
          <div className="px-3 py-1.5 type-footnote text-muted-foreground">
            {t("pages:projects.browseMore", { count: at.dirs.length })}
          </div>
        )}
      </div>
    </div>
  )
}

/** Structured refusal/invalidation notice with human-readable reason, hint, and direct repair button. */
function AccessRefusalNotice({
  nodeId,
  mode,
  reason,
  detail,
  fallbackMessage,
  busy,
  onRecheck,
  onEditPath,
  onEditRemote,
}: {
  nodeId: string
  mode?: ProjectNodeBindingMode
  reason?: ProjectNodeAccessReason | null
  detail?: string | null
  fallbackMessage?: string
  busy?: boolean
  onRecheck?: () => void
  onEditPath?: () => void
  onEditRemote?: () => void
}) {
  const t = useT()
  if (!reason) {
    if (!fallbackMessage) return null
    return (
      <div role="alert" className="rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 type-footnote text-destructive" data-access-refusal>
        {fallbackMessage}
      </div>
    )
  }

  const repair = accessReasonRepair(reason, nodeId, mode)
  const triggerRepair = () => {
    if (repair.action.href) {
      go(repair.action.href)
      return
    }
    if (repair.action.kind === "edit_path") onEditPath?.()
    else if (repair.action.kind === "edit_remote") onEditRemote?.()
    else if (repair.action.kind === "recheck") onRecheck?.()
  }
  const canTrigger =
    !!repair.action.href ||
    (repair.action.kind === "edit_path" && !!onEditPath) ||
    (repair.action.kind === "edit_remote" && !!onEditRemote) ||
    (repair.action.kind === "recheck" && !!onRecheck)

  return (
    <div
      role="alert"
      className="flex flex-col gap-1.5 rounded-lg border border-destructive/30 bg-destructive/5 p-3"
      data-access-refusal={reason}
    >
      <div className="flex items-start gap-2">
        <AlertTriangleIcon className="mt-0.5 size-4 shrink-0 text-destructive" />
        <div className="min-w-0 flex-1">
          <p className="type-callout font-medium text-destructive">
            {t(`pages:projects.accessReasons.${repair.labelKey}`)}
          </p>
          <p className="mt-0.5 type-footnote text-muted-foreground">
            {t(`pages:projects.accessHints.${repair.hintKey}`)}
          </p>
          {detail && (
            <p className="mt-1 break-all font-mono text-[12px] text-muted-foreground" data-access-detail>
              {detail}
            </p>
          )}
        </div>
      </div>
      {canTrigger && (
        <div className="pl-6">
          <AffectButton
            size="sm"
            variant="secondary"
            disabled={busy}
            data-repair-action={repair.action.kind}
            iconRight={repair.action.href ? <ExternalLinkIcon className="size-3.5" /> : undefined}
            onClick={triggerRepair}
          >
            {t(`pages:projects.repairActions.${repair.action.kind}`)}
          </AffectButton>
        </div>
      )}
    </div>
  )
}

/** First-screen attention banner on Project Overview: appears ONLY when at least one binding
 *  lost access (`invalid`) or awaits owner confirmation (`proposed`). */
export function ProjectBindingsBanner({
  project,
  query,
  onManageNode,
}: {
  project: RProject
  query: HubQuery<ProjectNodeBindingsResponse>
  onManageNode: (nodeId?: string) => void
}) {
  const t = useT()
  const [busyNode, setBusyNode] = useState("")
  const [cardErrors, setCardErrors] = useState<Record<string, StructuredAccessFailure>>({})
  const summary = summarizeProjectBindings(query.data)
  if (!query.data || summary.attentionCount === 0) return null

  const editable = query.data.editable && !project.archived
  const scope = activeScope()
  const items = [...summary.invalid, ...summary.proposed]

  const recheck = async (c: ProjectNodeCandidate) => {
    setBusyNode(c.id)
    setCardErrors((prev) => {
      const next = { ...prev }
      delete next[c.id]
      return next
    })
    try {
      const updated = await projectNodesApi.verify(project.id, c.id, scope)
      await query.reload()
      toast(
        t(
          updated.status === "active"
            ? "pages:projects.nodes.toast.verified"
            : "pages:projects.nodes.toast.stillInvalid",
          { node: candidateName(t, c) },
        ),
      )
    } catch (e) {
      setCardErrors((prev) => ({ ...prev, [c.id]: extractProjectAccessFailure(e) }))
    } finally {
      setBusyNode("")
    }
  }

  const settleProposal = async (c: ProjectNodeCandidate, choice: "confirm" | "reject") => {
    const b = c.binding
    if (!b) return
    setBusyNode(c.id)
    setCardErrors((prev) => {
      const next = { ...prev }
      delete next[c.id]
      return next
    })
    try {
      if (b.decision_id) {
        await api.decide(b.decision_id, choice)
      } else if (choice === "confirm") {
        await projectNodesApi.bind(project.id, c.id, { mode: b.mode, path: b.path ?? undefined }, scope)
      } else {
        await projectNodesApi.unbind(project.id, c.id, scope)
      }
      await Promise.all([query.reload(), refresh()])
      toast(
        t(
          choice === "confirm"
            ? "pages:projects.nodes.toast.confirmed"
            : "pages:projects.nodes.toast.rejected",
          { node: candidateName(t, c) },
        ),
      )
    } catch (e) {
      setCardErrors((prev) => ({ ...prev, [c.id]: extractProjectAccessFailure(e) }))
    } finally {
      setBusyNode("")
    }
  }

  const unbind = async (c: ProjectNodeCandidate) => {
    setBusyNode(c.id)
    try {
      await projectNodesApi.unbind(project.id, c.id, scope)
      await Promise.all([query.reload(), refresh()])
      toast(t("pages:projects.nodes.toast.unbound", { node: candidateName(t, c) }))
    } catch (e) {
      toast(extractProjectAccessFailure(e).message)
    } finally {
      setBusyNode("")
    }
  }

  return (
    <Section
      label={t("pages:projects.nodes.attentionTitle")}
      note={t("pages:projects.nodes.attentionSub", { count: summary.attentionCount })}
      right={
        <button
          type="button"
          className="type-footnote font-normal text-muted-foreground hover:text-foreground"
          onClick={() => onManageNode()}
          data-proj-nodes-manage
        >
          {t("pages:projects.nodes.manage")}
        </button>
      }
      data-proj-nodes-banner
    >
      <div className="flex flex-col gap-3">
        {items.map((c) => {
          const b = c.binding!
          const name = candidateName(t, c)
          const busy = busyNode === c.id
          const err = cardErrors[c.id]
          const isProposal = b.status === "proposed"
          return (
            <Card key={c.id} className="flex flex-col gap-3 p-4" data-proj-node-alert={c.id}>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex min-w-0 flex-wrap items-center gap-2">
                  <ServerIcon className="size-4 shrink-0 text-muted-foreground" />
                  <span className="type-body font-medium">{name}</span>
                  <Badge tone={isProposal ? "warning" : "danger"} dot>
                    {t(`pages:projects.nodes.status.${b.status}`)}
                  </Badge>
                  <Badge tone="neutral">{t(`pages:projects.nodes.mode.${b.mode}`)}</Badge>
                </div>
                {editable && (
                  <div className="flex flex-wrap items-center gap-1.5">
                    {isProposal ? (
                      <>
                        <AffectButton
                          size="sm"
                          variant="ghost"
                          disabled={busy}
                          onClick={() => void settleProposal(c, "reject")}
                          data-proposal-reject={c.id}
                        >
                          {t("pages:projects.nodes.actions.rejectProposal")}
                        </AffectButton>
                        <AffectButton
                          size="sm"
                          variant="primary"
                          loading={busy}
                          onClick={() => void settleProposal(c, "confirm")}
                          data-proposal-confirm={c.id}
                        >
                          {t("pages:projects.nodes.actions.confirmProposal")}
                        </AffectButton>
                      </>
                    ) : (
                      <>
                        <AffectButton
                          size="sm"
                          variant="secondary"
                          loading={busy}
                          icon={<RefreshCwIcon className="size-3.5" />}
                          onClick={() => void recheck(c)}
                          data-node-recheck={c.id}
                        >
                          {t("pages:projects.nodes.actions.verify")}
                        </AffectButton>
                        <AffectButton
                          size="sm"
                          variant="ghost"
                          disabled={busy}
                          onClick={() => void unbind(c)}
                          data-node-unbind={c.id}
                        >
                          {t("pages:projects.nodes.actions.unbind")}
                        </AffectButton>
                      </>
                    )}
                  </div>
                )}
              </div>

              {b.path && (
                <p className="font-mono text-[12px] text-muted-foreground break-all">{homeTilde(b.path)}</p>
              )}

              {isProposal && (b.proposed_by || b.proposed_reason) && (
                <div className="flex flex-col gap-0.5 type-footnote text-muted-foreground">
                  {b.proposed_by && <span>{t("pages:projects.nodes.proposedBy", { who: b.proposed_by })}</span>}
                  {b.proposed_reason && (
                    <span>{t("pages:projects.nodes.proposedReason", { reason: b.proposed_reason })}</span>
                  )}
                </div>
              )}

              {!isProposal && (
                <AccessRefusalNotice
                  nodeId={c.id}
                  mode={b.mode}
                  reason={err?.accessReason ?? b.access_reason ?? "unknown"}
                  detail={err?.accessDetail ?? b.access_detail}
                  fallbackMessage={err?.message}
                  busy={busy}
                  onRecheck={editable ? () => void recheck(c) : undefined}
                  onEditPath={editable ? () => onManageNode(c.id) : undefined}
                  onEditRemote={editable ? () => onManageNode(c.id) : undefined}
                />
              )}

              {isProposal && err && (
                <AccessRefusalNotice
                  nodeId={c.id}
                  mode={b.mode}
                  reason={err.accessReason}
                  detail={err.accessDetail}
                  fallbackMessage={err.message}
                  busy={busy}
                  onRecheck={editable ? () => void settleProposal(c, "confirm") : undefined}
                  onEditPath={editable ? () => onManageNode(c.id) : undefined}
                  onEditRemote={editable ? () => onManageNode(c.id) : undefined}
                />
              )}
            </Card>
          )
        })}
      </div>
    </Section>
  )
}

/** Concise "Execution nodes" fact row inside Project Overview's `Where` panel. */
export function ProjectNodesSummaryFact({
  project,
  query,
  onManage,
}: {
  project: RProject
  query: HubQuery<ProjectNodeBindingsResponse>
  onManage: () => void
}) {
  const t = useT()
  const summary = summarizeProjectBindings(query.data)
  return (
    <Fact label={t("pages:projects.nodes.title")} testId="nodes" onClick={onManage}>
      {query.loading ? (
        <Spinner className="size-3.5" />
      ) : query.error ? (
        <span className="text-destructive">{query.error.message}</span>
      ) : summary.active.length > 0 ? (
        <div className="flex flex-col gap-1.5" data-proj-nodes-summary>
          {summary.active.map((c) => {
            const b = c.binding!
            const target = b.mode === "directory" ? homeTilde(b.path ?? project.path) : project.remote_url ?? ""
            return (
              <div key={c.id} className="flex flex-wrap items-center gap-x-2 gap-y-1">
                <span className="font-medium text-foreground">{candidateName(t, c)}</span>
                <Badge tone={c.online ? "success" : "neutral"} dot>
                  {t(c.online ? "pages:projects.nodes.online" : "pages:projects.nodes.offline")}
                </Badge>
                <Badge tone="neutral">{t(`pages:projects.nodes.mode.${b.mode}`)}</Badge>
                {target && <span className="font-mono text-[12px] text-muted-foreground break-all">{target}</span>}
              </div>
            )
          })}
          {summary.unavailableCount > 0 && (
            <span className="type-footnote text-muted-foreground">
              {t("pages:projects.nodes.hiddenBindings", { count: summary.unavailableCount })}
            </span>
          )}
        </div>
      ) : (
        <div className="flex flex-wrap items-center gap-2" data-proj-nodes-none>
          <span className="text-attention">{t("pages:projects.nodes.noneActive")}</span>
          <span className="type-footnote font-medium text-foreground underline underline-offset-2">
            {t("pages:projects.nodes.bindFirst")}
          </span>
        </div>
      )}
    </Fact>
  )
}

/** Inline editor for binding or editing one Node on a project (directory + remote_git modes). */
function NodeBindEditor({
  project,
  candidate,
  existing,
  onDone,
  onCancel,
}: {
  project: RProject
  candidate: ProjectNodeCandidate
  existing?: ProjectNodeBinding | null
  onDone: () => Promise<void>
  onCancel: () => void
}) {
  const t = useT()
  const scope = activeScope()
  const [mode, setMode] = useState<ProjectNodeBindingMode>(() =>
    defaultBindMode(project, candidate.local, existing?.mode),
  )
  const [path, setPath] = useState(
    existing?.mode === "directory" && existing.path
      ? existing.path
      : candidate.local && project.device_id === "hub"
        ? project.path
        : "",
  )
  const [remoteUrlDraft, setRemoteUrlDraft] = useState(project.remote_url ?? "")
  const [branchDraft, setBranchDraft] = useState(project.default_branch ?? "")
  const [savingRemote, setSavingRemote] = useState(false)
  const [submitting, setSubmitting] = useState(false)
  const [failure, setFailure] = useState<StructuredAccessFailure | null>(null)
  const hasRemoteUrl = !!project.remote_url?.trim()

  const saveRemoteFirst = async (): Promise<boolean> => {
    const url = remoteUrlDraft.trim()
    if (!url || savingRemote) return false
    setSavingRemote(true)
    setFailure(null)
    try {
      const updated = await patchProject(project.id, {
        remote_url: url,
        default_branch: branchDraft.trim() || null,
      })
      return !!updated
    } catch (e) {
      setFailure(extractProjectAccessFailure(e))
      return false
    } finally {
      setSavingRemote(false)
    }
  }

  const submit = async () => {
    if (submitting) return
    if (mode === "directory" && !path.trim()) return
    if (mode === "remote_git" && !project.remote_url?.trim()) {
      if (remoteUrlDraft.trim()) {
        const saved = await saveRemoteFirst()
        if (!saved) return
      } else {
        setFailure({
          message: t("pages:projects.accessReasons.remote_missing"),
          accessReason: "remote_missing",
          accessStatus: "denied",
        })
        return
      }
    }
    setSubmitting(true)
    setFailure(null)
    try {
      await projectNodesApi.bind(
        project.id,
        candidate.id,
        mode === "directory" ? { mode: "directory", path: path.trim() } : { mode: "remote_git" },
        scope,
      )
      await Promise.all([onDone(), refresh()])
      toast(t("pages:projects.nodes.toast.bound", { node: candidateName(t, candidate) }))
    } catch (e) {
      setFailure(extractProjectAccessFailure(e))
    } finally {
      setSubmitting(false)
    }
  }

  const canSubmit =
    mode === "directory" ? !!path.trim() : !!project.remote_url?.trim() || !!remoteUrlDraft.trim()

  return (
    <div className="mt-3 flex flex-col gap-3 rounded-xl border border-border bg-muted/20 p-3.5" data-node-bind-editor={candidate.id}>
      <div className="flex flex-col gap-1.5">
        <span className="type-label text-tertiary">{t("pages:projects.nodes.modeLabel")}</span>
        <SegmentedControl
          variant="tray"
          fullWidth
          value={mode}
          onChange={(v) => {
            setMode(v)
            setFailure(null)
          }}
          options={[
            { value: "directory", label: t("pages:projects.nodes.mode.directory"), data: { "data-bind-mode": "directory" } },
            { value: "remote_git", label: t("pages:projects.nodes.mode.remote_git"), data: { "data-bind-mode": "remote_git" } },
          ]}
        />
      </div>

      {mode === "directory" ? (
        <div className="flex flex-col gap-2">
          <TextField
            label={t("pages:projects.nodes.dirPathLabel")}
            hint={t("pages:projects.nodes.dirPathHint")}
            placeholder={t("pages:projects.nodes.dirPathPh")}
            inputClassName="font-mono text-[13px]"
            value={path}
            onChange={(e) => {
              setPath(e.target.value)
              setFailure(null)
            }}
            data-bind-path-input
          />
          <DirBrowser
            path={path}
            node={candidate.local ? "hub" : candidate.id}
            onPick={(next) => {
              setPath(next)
              setFailure(null)
            }}
          />
        </div>
      ) : (
        <div className="flex flex-col gap-2.5">
          {hasRemoteUrl ? (
            <div className="flex items-start gap-2 rounded-lg border border-border bg-background px-3 py-2.5 type-footnote">
              <GitBranchIcon className="mt-0.5 size-4 shrink-0 text-muted-foreground" />
              <span className="break-all text-foreground">
                {t("pages:projects.nodes.remoteGitReady", {
                  url: project.remote_url,
                  branch: project.default_branch || t("pages:projects.nodes.remoteGitDefaultBranch"),
                })}
              </span>
            </div>
          ) : (
            <div className="flex flex-col gap-2.5 rounded-lg border border-border bg-background p-3">
              <p className="type-footnote text-muted-foreground">{t("pages:projects.nodes.remoteGitNeedUrl")}</p>
              <TextField
                label={t("pages:projects.remoteUrl")}
                placeholder={t("pages:projects.remoteUrlPh")}
                inputClassName="font-mono text-[13px]"
                value={remoteUrlDraft}
                onChange={(e) => {
                  setRemoteUrlDraft(e.target.value)
                  setFailure(null)
                }}
                data-inline-remote-url
              />
              <TextField
                label={t("pages:projects.defaultBranch")}
                placeholder={t("pages:projects.defaultBranchPh")}
                inputClassName="font-mono text-[13px]"
                value={branchDraft}
                onChange={(e) => setBranchDraft(e.target.value)}
              />
              <div>
                <AffectButton
                  size="sm"
                  variant="secondary"
                  loading={savingRemote}
                  disabled={!remoteUrlDraft.trim()}
                  onClick={() => void saveRemoteFirst()}
                >
                  {t("pages:projects.nodes.remoteUrlInlineSave")}
                </AffectButton>
              </div>
            </div>
          )}
        </div>
      )}

      {failure && (
        <AccessRefusalNotice
          nodeId={candidate.id}
          mode={mode}
          reason={failure.accessReason}
          detail={failure.accessDetail}
          fallbackMessage={failure.message}
          busy={submitting}
          onRecheck={() => void submit()}
          onEditPath={mode === "remote_git" ? () => setMode("directory") : undefined}
          onEditRemote={mode === "directory" ? () => setMode("remote_git") : undefined}
        />
      )}

      <div className="flex flex-wrap items-center gap-2">
        <AffectButton
          size="sm"
          variant="primary"
          loading={submitting}
          disabled={!canSubmit || savingRemote}
          icon={<CheckIcon className="size-3.5" />}
          onClick={() => void submit()}
          data-bind-save
        >
          {t("pages:projects.nodes.actions.saveBind")}
        </AffectButton>
        <AffectButton size="sm" variant="ghost" disabled={submitting} onClick={onCancel}>
          {t("pages:projects.nodes.actions.cancel")}
        </AffectButton>
      </div>
    </div>
  )
}

/** Full Execution Nodes management section in Project Settings. */
export function ProjectNodesSection({
  project,
  query,
  initialFocusNodeId,
  onClearFocus,
}: {
  project: RProject
  query: HubQuery<ProjectNodeBindingsResponse>
  initialFocusNodeId?: string | null
  onClearFocus?: () => void
}) {
  const t = useT()
  const scope = activeScope()
  const [editingNode, setEditingNode] = useState<string | null>(null)
  const [busyNode, setBusyNode] = useState("")
  const [rowErrors, setRowErrors] = useState<Record<string, StructuredAccessFailure>>({})

  useEffect(() => {
    if (initialFocusNodeId) {
      setEditingNode(initialFocusNodeId)
      onClearFocus?.()
    }
  }, [initialFocusNodeId, onClearFocus])

  const resp = query.data
  const editable = !!resp?.editable && !project.archived
  const ordered = orderProjectNodeCandidates(resp?.candidates ?? [])

  const verify = async (c: ProjectNodeCandidate) => {
    setBusyNode(c.id)
    setRowErrors((prev) => {
      const next = { ...prev }
      delete next[c.id]
      return next
    })
    try {
      const updated = await projectNodesApi.verify(project.id, c.id, scope)
      await query.reload()
      toast(
        t(
          updated.status === "active"
            ? "pages:projects.nodes.toast.verified"
            : "pages:projects.nodes.toast.stillInvalid",
          { node: candidateName(t, c) },
        ),
      )
    } catch (e) {
      setRowErrors((prev) => ({ ...prev, [c.id]: extractProjectAccessFailure(e) }))
    } finally {
      setBusyNode("")
    }
  }

  const unbind = async (c: ProjectNodeCandidate) => {
    setBusyNode(c.id)
    setRowErrors((prev) => {
      const next = { ...prev }
      delete next[c.id]
      return next
    })
    try {
      await projectNodesApi.unbind(project.id, c.id, scope)
      if (editingNode === c.id) setEditingNode(null)
      await Promise.all([query.reload(), refresh()])
      toast(t("pages:projects.nodes.toast.unbound", { node: candidateName(t, c) }))
    } catch (e) {
      setRowErrors((prev) => ({ ...prev, [c.id]: extractProjectAccessFailure(e) }))
    } finally {
      setBusyNode("")
    }
  }

  const settleProposal = async (c: ProjectNodeCandidate, choice: "confirm" | "reject") => {
    const b = c.binding
    if (!b) return
    setBusyNode(c.id)
    setRowErrors((prev) => {
      const next = { ...prev }
      delete next[c.id]
      return next
    })
    try {
      if (b.decision_id) {
        await api.decide(b.decision_id, choice)
      } else if (choice === "confirm") {
        await projectNodesApi.bind(project.id, c.id, { mode: b.mode, path: b.path ?? undefined }, scope)
      } else {
        await projectNodesApi.unbind(project.id, c.id, scope)
      }
      await Promise.all([query.reload(), refresh()])
      toast(
        t(
          choice === "confirm"
            ? "pages:projects.nodes.toast.confirmed"
            : "pages:projects.nodes.toast.rejected",
          { node: candidateName(t, c) },
        ),
      )
    } catch (e) {
      setRowErrors((prev) => ({ ...prev, [c.id]: extractProjectAccessFailure(e) }))
    } finally {
      setBusyNode("")
    }
  }

  return (
    <Section
      label={t("pages:projects.nodes.title")}
      note={t("pages:projects.nodes.subtitle")}
      right={
        <Button
          size="xs"
          variant="ghost"
          disabled={query.loading}
          onClick={() => void query.reload()}
          aria-label={t("pages:projects.nodes.actions.refresh")}
          data-proj-nodes-refresh
        >
          <RefreshCwIcon />
        </Button>
      }
      data-proj-nodes-section
    >
      {query.loading ? (
        <Loading className="py-6" />
      ) : query.error ? (
        <Blank>{query.error.message}</Blank>
      ) : !ordered.length ? (
        <Card className="flex flex-col gap-2 p-4">
          <p className="type-callout text-muted-foreground">{t("pages:projects.nodes.empty")}</p>
          <div>
            <a href="#/devices/nodes" className="type-footnote underline">
              {t("pages:projects.nodes.openNodesPage")}
            </a>
          </div>
        </Card>
      ) : (
        <Card className="flex flex-col divide-y divide-border/70 p-0" data-proj-nodes-list>
          {(project.archived || !resp?.editable || (resp?.unavailable_bindings ?? 0) > 0) && (
            <div className="flex flex-col gap-1 px-4 py-3 type-footnote text-muted-foreground">
              {project.archived && <p className="text-attention">{t("pages:projects.nodes.archivedHint")}</p>}
              {!project.archived && !resp?.editable && <p>{t("pages:projects.nodes.ownerOnlyHint")}</p>}
              {(resp?.unavailable_bindings ?? 0) > 0 && (
                <p className="text-attention">
                  {t("pages:projects.nodes.hiddenBindings", { count: resp!.unavailable_bindings })}
                </p>
              )}
            </div>
          )}

          {ordered.map((c) => {
            const b = c.binding ?? null
            const name = candidateName(t, c)
            const busy = busyNode === c.id
            const editing = editingNode === c.id
            const err = rowErrors[c.id]
            const statusTone = !b
              ? "neutral"
              : b.status === "active"
                ? "success"
                : b.status === "proposed"
                  ? "warning"
                  : "danger"
            const statusKey = b ? b.status : "unbound"
            const targetDisplay = b
              ? b.mode === "directory"
                ? b.path
                  ? homeTilde(b.path)
                  : ""
                : project.remote_url ?? ""
              : ""

            return (
              <div key={c.id} className="flex flex-col gap-2.5 p-4" data-proj-node-row={c.id}>
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="type-body font-medium">{name}</span>
                      <Badge tone={statusTone} dot={!!b}>
                        {t(`pages:projects.nodes.status.${statusKey}`)}
                      </Badge>
                      <Badge tone={c.online ? "info" : "neutral"}>
                        {t(c.online ? "pages:projects.nodes.online" : "pages:projects.nodes.offline")}
                      </Badge>
                      {b && <Badge tone="neutral">{t(`pages:projects.nodes.mode.${b.mode}`)}</Badge>}
                    </div>

                    {b && (
                      <div className="mt-1 flex flex-col gap-0.5">
                        {targetDisplay && (
                          <span className="font-mono text-[12px] text-muted-foreground break-all">{targetDisplay}</span>
                        )}
                        <Meta inline>
                          <span>{t(`pages:projects.nodes.access.${b.access_status}`)}</span>
                          {b.verified_at != null && (
                            <span>{t("pages:projects.nodes.verifiedAt", { at: tm(b.verified_at) })}</span>
                          )}
                          {b.status === "proposed" && b.proposed_by && (
                            <span>{t("pages:projects.nodes.proposedBy", { who: b.proposed_by })}</span>
                          )}
                        </Meta>
                        {b.status === "proposed" && b.proposed_reason && (
                          <span className="type-footnote text-muted-foreground">
                            {t("pages:projects.nodes.proposedReason", { reason: b.proposed_reason })}
                          </span>
                        )}
                      </div>
                    )}
                  </div>

                  {editable && (
                    <div className="flex flex-wrap items-center gap-1.5">
                      {!b && !editing && (
                        <AffectButton
                          size="sm"
                          variant="secondary"
                          icon={<PlusIcon className="size-3.5" />}
                          onClick={() => setEditingNode(c.id)}
                          data-proj-node-bind={c.id}
                        >
                          {t("pages:projects.nodes.actions.bind")}
                        </AffectButton>
                      )}
                      {b && b.status === "proposed" && (
                        <>
                          <AffectButton
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            icon={<XIcon className="size-3.5" />}
                            onClick={() => void settleProposal(c, "reject")}
                            data-proj-node-reject={c.id}
                          >
                            {t("pages:projects.nodes.actions.rejectProposal")}
                          </AffectButton>
                          <AffectButton
                            size="sm"
                            variant="primary"
                            loading={busy}
                            icon={<CheckIcon className="size-3.5" />}
                            onClick={() => void settleProposal(c, "confirm")}
                            data-proj-node-confirm={c.id}
                          >
                            {t("pages:projects.nodes.actions.confirmProposal")}
                          </AffectButton>
                        </>
                      )}
                      {b && b.status !== "proposed" && (
                        <>
                          <AffectButton
                            size="sm"
                            variant="secondary"
                            loading={busy}
                            icon={<RefreshCwIcon className="size-3.5" />}
                            onClick={() => void verify(c)}
                            data-proj-node-verify={c.id}
                          >
                            {t("pages:projects.nodes.actions.verify")}
                          </AffectButton>
                          <AffectButton
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            icon={<PencilIcon className="size-3.5" />}
                            onClick={() => setEditingNode(editing ? null : c.id)}
                            data-proj-node-edit={c.id}
                          >
                            {t("pages:projects.nodes.actions.edit")}
                          </AffectButton>
                          <AffectButton
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            icon={<Trash2Icon className="size-3.5" />}
                            onClick={() => void unbind(c)}
                            data-proj-node-unbind={c.id}
                          >
                            {t("pages:projects.nodes.actions.unbind")}
                          </AffectButton>
                        </>
                      )}
                    </div>
                  )}
                </div>

                {b && b.status === "invalid" && !editing && (
                  <AccessRefusalNotice
                    nodeId={c.id}
                    mode={b.mode}
                    reason={err?.accessReason ?? b.access_reason ?? "unknown"}
                    detail={err?.accessDetail ?? b.access_detail}
                    fallbackMessage={err?.message}
                    busy={busy}
                    onRecheck={editable ? () => void verify(c) : undefined}
                    onEditPath={editable ? () => setEditingNode(c.id) : undefined}
                    onEditRemote={editable ? () => setEditingNode(c.id) : undefined}
                  />
                )}

                {(!b || b.status !== "invalid") && err && !editing && (
                  <AccessRefusalNotice
                    nodeId={c.id}
                    mode={b?.mode}
                    reason={err.accessReason}
                    detail={err.accessDetail}
                    fallbackMessage={err.message}
                    busy={busy}
                    onRecheck={
                      editable && b
                        ? () => void (b.status === "proposed" ? settleProposal(c, "confirm") : verify(c))
                        : undefined
                    }
                    onEditPath={editable ? () => setEditingNode(c.id) : undefined}
                    onEditRemote={editable ? () => setEditingNode(c.id) : undefined}
                  />
                )}

                {editable && editing && (
                  <NodeBindEditor
                    project={project}
                    candidate={c}
                    existing={b}
                    onDone={async () => {
                      setEditingNode(null)
                      await query.reload()
                    }}
                    onCancel={() => setEditingNode(null)}
                  />
                )}
              </div>
            )
          })}
        </Card>
      )}
    </Section>
  )
}
