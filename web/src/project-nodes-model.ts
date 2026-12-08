/* Pure view model for Project <-> Node bindings, remote Node project creation,
 * and typed repository-access refusal repair guidance. Loaded directly by node --test. */
import type { RNode, RProject } from "./api.ts"
import type { ProjectNodeAccessReason } from "./gen/ProjectNodeAccessReason.ts"
import type { ProjectNodeAccessStatus } from "./gen/ProjectNodeAccessStatus.ts"
import type { ProjectNodeBinding } from "./gen/ProjectNodeBinding.ts"
import type { ProjectNodeBindingMode } from "./gen/ProjectNodeBindingMode.ts"
import type { ProjectNodeBindingsResponse } from "./gen/ProjectNodeBindingsResponse.ts"
import type { ProjectNodeCandidate } from "./gen/ProjectNodeCandidate.ts"

/** Maximum auto-derived project name length (matches Hub `MAX_PROJECT_NAME_LEN`). */
const MAX_PROJECT_NAME_LEN = 40

/** Canonical hash route to the user's Devices & Nodes list. */
export const NODES_LIST_HREF = "#/settings/mydevices"

const NODE_HASH_BASE = "#/settings/mydevices/nodes/"

export type RepairActionKind =
  | "node_access"
  | "node_overview"
  | "node_version"
  | "edit_path"
  | "edit_remote"
  | "recheck"

export type AccessReasonRepair = {
  reason: ProjectNodeAccessReason
  /** i18n key under `pages:projects.accessReasons.*` */
  labelKey: ProjectNodeAccessReason
  /** i18n key under `pages:projects.accessHints.*` */
  hintKey: ProjectNodeAccessReason
  action: {
    kind: RepairActionKind
    /** Target hash route for Node-level repairs, omitted for in-place project actions. */
    href?: string
  }
}

export type StructuredAccessFailure = {
  message: string
  status?: number
  accessStatus?: ProjectNodeAccessStatus
  accessReason?: ProjectNodeAccessReason
  accessDetail?: string | null
}

export type BrowseRepair = {
  kind: "node_access" | "node_version" | "node_overview"
  href: string
}

export type CreateNodeUnavailableReason =
  | "pending"
  | "paused"
  | "offline"
  | "upgrade_only"
  | "exec_disabled"
  | "not_in_workspace"

export type CreateNodeAvailability =
  | { selectable: true }
  | { selectable: false; reason: CreateNodeUnavailableReason; repairHref?: string }

export type ProjectBindingsSummary = {
  active: ProjectNodeCandidate[]
  invalid: ProjectNodeCandidate[]
  proposed: ProjectNodeCandidate[]
  stale: ProjectNodeBinding[]
  attentionCount: number
  unavailableCount: number
}

/** Link to a Node's 3-tab detail page (`#/settings/mydevices/nodes/<id>[/settings]`). */
export function projectNodeHref(nodeId: string, tab: "overview" | "settings" = "overview"): string {
  const id = nodeId === "hub" ? "local" : nodeId
  const base = NODE_HASH_BASE + encodeURIComponent(id)
  return tab === "overview" ? base : `${base}/${tab}`
}

const REPAIR_KIND_BY_REASON = {
  auth_failed: "recheck",
  repo_not_found: "edit_path",
  dir_missing: "edit_path",
  outside_roots: "edit_path",
  node_exec_disabled: "node_access",
  node_offline: "node_overview",
  node_unauthorized: "node_access",
  git_unavailable: "recheck",
  network_error: "recheck",
  timeout: "recheck",
  remote_missing: "edit_remote",
  unsupported_node: "node_version",
  invalid_target: "edit_path",
  unknown: "recheck",
} as const satisfies Record<ProjectNodeAccessReason, RepairActionKind>

/** Exhaustive typed repair guidance for every `ProjectNodeAccessReason` returned by the Hub. */
export function accessReasonRepair(
  reason: ProjectNodeAccessReason,
  nodeId: string,
  mode?: ProjectNodeBindingMode,
): AccessReasonRepair {
  // For remote_git bindings, repo_not_found / invalid_target are repaired via the remote URL/branch.
  const kind: RepairActionKind =
    (reason === "repo_not_found" || reason === "invalid_target") && mode === "remote_git"
      ? "edit_remote"
      : REPAIR_KIND_BY_REASON[reason]
  const href =
    kind === "node_access" || kind === "node_version"
      ? projectNodeHref(nodeId, "settings")
      : kind === "node_overview"
        ? projectNodeHref(nodeId, "overview")
        : undefined
  return {
    reason,
    labelKey: reason,
    hintKey: reason,
    action: href ? { kind, href } : { kind },
  }
}

/** Task-priority sort for a project's visible Nodes:
 *  1) invalid bindings (need repair first)
 *  2) proposed bindings (need owner decision)
 *  3) active bindings (where work runs today)
 *  4) online unbound Nodes (ready to add)
 *  5) offline unbound Nodes
 *  Within each tier: local Node first, then alphabetical by display name/id. */
export function orderProjectNodeCandidates(
  candidates: readonly ProjectNodeCandidate[],
): ProjectNodeCandidate[] {
  const rank = (c: ProjectNodeCandidate): number => {
    const status = c.binding?.status
    if (status === "invalid") return 0
    if (status === "proposed") return 1
    if (status === "active") return 2
    return c.online ? 3 : 4
  }
  const label = (c: ProjectNodeCandidate) => (c.name || c.id).toLowerCase()
  return [...candidates].sort((a, b) => {
    const r = rank(a) - rank(b)
    if (r !== 0) return r
    if (a.local !== b.local) return a.local ? -1 : 1
    return label(a).localeCompare(label(b))
  })
}

/** Summarizes a project's binding health for overview banners and summary rows. */
export function summarizeProjectBindings(
  resp: ProjectNodeBindingsResponse | undefined,
): ProjectBindingsSummary {
  const rawCandidates = Array.isArray(resp?.candidates) ? resp.candidates : []
  const ordered = orderProjectNodeCandidates(rawCandidates)
  const invalid = ordered.filter((c) => c.binding?.status === "invalid")
  const proposed = ordered.filter((c) => c.binding?.status === "proposed")
  const active = ordered.filter((c) => c.binding?.status === "active")
  const stale = Array.isArray(resp?.stale_bindings) ? resp.stale_bindings : []
  return {
    active,
    invalid,
    proposed,
    stale,
    attentionCount: invalid.length + proposed.length,
    unavailableCount: typeof resp?.unavailable_bindings === "number" ? resp.unavailable_bindings : stale.length,
  }
}

/** Extracts structured repository-access refusal fields from `ProjectAccessError` or generic errors. */
export function extractProjectAccessFailure(err: unknown): StructuredAccessFailure {
  if (err && typeof err === "object") {
    const e = err as {
      message?: unknown
      status?: unknown
      accessStatus?: unknown
      accessReason?: unknown
      accessDetail?: unknown
    }
    const message = typeof e.message === "string" && e.message ? e.message : String(err)
    if (typeof e.accessReason === "string" && e.accessReason in REPAIR_KIND_BY_REASON) {
      return {
        message,
        status: typeof e.status === "number" ? e.status : undefined,
        accessStatus: typeof e.accessStatus === "string" ? (e.accessStatus as ProjectNodeAccessStatus) : "denied",
        accessReason: e.accessReason as ProjectNodeAccessReason,
        accessDetail: typeof e.accessDetail === "string" ? e.accessDetail : null,
      }
    }
    return {
      message,
      status: typeof e.status === "number" ? e.status : undefined,
    }
  }
  return { message: String(err) }
}

/** Maps remote directory-browser HTTP errors (403 exec=false, 409 upgrade needed, 503 offline)
 *  to a direct repair link on the Node's settings/overview page. Other statuses return null. */
export function browseErrorRepair(err: unknown, nodeId: string): BrowseRepair | null {
  if (!nodeId || nodeId === "hub" || nodeId === "local") return null
  const status =
    err && typeof err === "object" && typeof (err as { status?: unknown }).status === "number"
      ? (err as { status: number }).status
      : 0
  if (status === 403) return { kind: "node_access", href: projectNodeHref(nodeId, "settings") }
  if (status === 409) return { kind: "node_version", href: projectNodeHref(nodeId, "settings") }
  if (status === 503) return { kind: "node_overview", href: projectNodeHref(nodeId, "overview") }
  return null
}

/** Whether a paired Node can currently be selected when creating or setting up a project directory.
 *  When `admittedIds` (from `GET /api/dispatch-nodes`) is supplied, active remote Nodes outside
 *  the current workspace (e.g. a shared workspace) are marked `not_in_workspace` explicitly. */
export function nodeSelectableForCreate(
  node: RNode,
  admittedIds?: ReadonlySet<string>,
): CreateNodeAvailability {
  if (node.local) return { selectable: true }
  if (node.state === "pending") {
    return { selectable: false, reason: "pending", repairHref: projectNodeHref(node.node_id, "overview") }
  }
  if (node.state === "paused") {
    return { selectable: false, reason: "paused", repairHref: projectNodeHref(node.node_id, "overview") }
  }
  if (!node.linked) {
    return { selectable: false, reason: "offline", repairHref: projectNodeHref(node.node_id, "overview") }
  }
  if (node.link_mode === "upgrade_only" || node.upgrade?.link_mode === "upgrade_only") {
    return { selectable: false, reason: "upgrade_only", repairHref: projectNodeHref(node.node_id, "settings") }
  }
  const execAllowed = node.host?.policy?.policy?.exec
  if (execAllowed === false) {
    return { selectable: false, reason: "exec_disabled", repairHref: projectNodeHref(node.node_id, "settings") }
  }
  if (admittedIds && !admittedIds.has(node.node_id)) {
    return { selectable: false, reason: "not_in_workspace" }
  }
  return { selectable: true }
}

/** Whether the caller is authorized to browse, register, or provision a directory on `nodeId`.
 *  Matches Hub `resolve_project_node`: local Hub Node requires the instance owner (`st.owner`);
 *  paired remote Nodes require workspace ownership (plus H1 solo-workspace admission). */
export function canCreateOnNode(
  nodeId: string,
  isInstanceOwner: boolean,
  isWsOwner: boolean,
): boolean {
  if (!nodeId || nodeId === "hub" || nodeId === "local") return isInstanceOwner
  return isWsOwner
}

/** Deterministic RFC 3986 authority check (no regex) matching backend `has_http_userinfo`:
 *  returns true when an `http://` or `https://` URL embeds `@` (userinfo credentials) before the path. */
export function hasHttpUrlUserinfo(raw: string): boolean {
  const trimmed = raw.trim()
  const lower = trimmed.toLowerCase()
  const prefixLen = lower.startsWith("https://") ? 8 : lower.startsWith("http://") ? 7 : 0
  if (prefixLen === 0) return false
  const rest = trimmed.slice(prefixLen)
  let end = rest.length
  for (const sep of ["/", "?", "#", "\\"]) {
    const idx = rest.indexOf(sep)
    if (idx !== -1 && idx < end) end = idx
  }
  return rest.slice(0, end).includes("@")
}

/** Chooses the initial binding mode when opening the bind editor for a Node on `project`. */
export function defaultBindMode(
  project: Pick<RProject, "path" | "remote_url">,
  local: boolean,
  existingMode?: ProjectNodeBindingMode | null,
): ProjectNodeBindingMode {
  if (existingMode) return existingMode
  if (!local && !project.path.trim() && !!project.remote_url?.trim()) return "remote_git"
  return "directory"
}

/** Derives a default project name from a Git remote URL (e.g. `https://github.com/org/demo.git` -> `demo`). */
export function nameFromRemoteUrl(remoteUrl: string): string {
  const cleaned = remoteUrl.trim().replace(/\/+$/, "").replace(/\.git$/i, "")
  if (!cleaned) return ""
  const slash = cleaned.lastIndexOf("/")
  const colon = cleaned.lastIndexOf(":")
  const cut = Math.max(slash, colon)
  const seg = cut >= 0 ? cleaned.slice(cut + 1) : cleaned
  return seg.slice(0, MAX_PROJECT_NAME_LEN)
}

/** Formats internal `proposed_by` identifiers (`bot:steve`, etc.) for human display. */
export function formatProposedBy(raw: string, resolveBot?: (id: string) => string | undefined): string {
  const trimmed = raw.trim()
  if (trimmed.startsWith("bot:")) {
    const id = trimmed.slice(4)
    if (id.toLowerCase() === "steve") return "Steve"
    return resolveBot?.(id) || id
  }
  return trimmed
}
