import type { MessageView } from "@/gen"
import type {
  AdapterCapabilities,
  AdminNodeAction,
  AdminNodeLifecycle,
  AdminNodeOwnerKind,
  AdminNodePauseReason,
  AdminNodesResponse,
  AdminNodeView,
  BackgroundTaskCapability,
  Code,
  CreateNodePolicyRequest,
  EffortMapping,
  EffortMode,
  FileAccessReport,
  InstallNodeHarnessResponse,
  ItemGitFileDiffResponse,
  ItemGitResponse,
  ItemRelation,
  ItemRelationDirection,
  ItemRelationInput,
  ItemRelationKind,
  ItemReleaseStatus,
  ItemWorkflowResponse,
  LocalNodeUpdating,
  MissingCommandDiagnostic,
  NodeDispatchEligibilityView,
  NodeHarnessRefreshResponse,
  NodeHarnessReportView,
  NodeHarnessesResponse,
  NodeHarnessView,
  NodeLinkMode,
  NodeMaintenanceLogResponse,
  NodeOffline,
  NodePolicyChange,
  NodePolicyKey,
  NodePolicyPermission,
  NodePolicyRequestStatus,
  NodePolicyRequestView,
  NodePolicyState,
  NodePolicyView,
  NodeProtocolOlder,
  NodeUpgradeFailure,
  NodeUpgradeFailureCode,
  NodeUpgradeStep,
  NodeUpgradeTransferPath,
  NodeUpgradeTransientError,
  Params,
  PreMergeCheckRule,
  ProjectNodeAccessReason,
  ProjectNodeAccessStatus,
  Reason,
  ReasoningEffort,
  ResumeCapability,
  SessionSubtaskSummary,
  SetNodeBotBinding,
  SetNodeHarnessState,
  SubagentCapability,
  ThreadRef,
  ThreadRouteAction,
  ThreadRouteActionResponse,
  UpgradeCapability,
  UsageAttribution,
  UserTimezone,
} from "./gen"
export type {
  AdminNodeAction,
  AdminNodeLifecycle,
  AdminNodeOwnerKind,
  AdminNodePauseReason,
  AdminNodesResponse,
  AdminNodeView,
  CreateNodePolicyRequest,
  NodePolicyChange,
  NodePolicyKey,
  NodePolicyPermission,
  NodePolicyRequestStatus,
  NodePolicyRequestView,
  NodePolicyState,
  NodePolicyView,
  NodeUpgradeFailure,
  NodeUpgradeFailureCode,
  NodeUpgradeStep,
  NodeUpgradeTransferPath,
  NodeUpgradeTransientError,
}
import type { BusEvent, Envelope, StreamControl, ById, DecisionView, PageOf, Snapshot, ItemView, SessionView, OptionalModules, BotAccessory, BotProposal, PlacementBlocked, MemberIdentity, ThreadLiveSnapshot } from "./gen"
/* Hub API: raw shapes (as the Hub's store returns them) and calls. store.ts maps them onto the view model. */
import { lang, t } from "@/i18n"
import { reasonText } from "./i18n/reason.ts"
import { recordSseReconnect } from "./perf"
import { resumableStream } from "./stream-cursor"
import { clientInfo, hello, hubBase, hubUrl, signedIn } from "./hub"
import type { ItemDispatch } from "./bot-dispatch"
import type { Delivery, DeliveryShare } from "./delivery"
import type { Reclaimed } from "./disk"
export type OfferOverrideReq = { bot?: string; node?: string | null; node_tags?: string[]; project?: string | null }
export type OfferActionReq = {
  take: boolean
  park?: boolean
  why_parked?: string
  offer_id?: string
  bot?: string
  node?: string | null
  node_tags?: string[]
  project?: string | null
  items?: Array<{ offer_id: string } & OfferOverrideReq>
}
export type PlanStep = { step: string; done: boolean; left?: boolean }
export type DependencyWait = {
  item_id: string; phase: string; cycle: number
  dependencies: { id: string; outcome: "completed" | "cancelled" | "failed" | null; phase: string | null }[]; open_dependencies: string[]
  resume_mode: "automatic" | "notify"; resume_source: "workspace" | "item" | "fallback"
  resume_override: "workspace" | "automatic" | "notify"; resume_enabled: boolean
  resume_blocker: string | null; resume_fallback_reason: string | null
  waiting: boolean; wait_state: string | null; reason: string | null; active_turn: boolean
  can_register: boolean; register_blocker: string | null
}
export type ItemDiskUsage = { bytes: number; cache_bytes: number; caches: string[]; warn_bytes: number; exceeds_warn: boolean; measured_at: number }
export type RItemDetail = { id: string; source?: [string, string]; cwd?: string | null; branch?: string | null; plan: PlanStep[]; goalsList: { version: number; text: string; created: number; has_untrusted?: boolean; editable_text?: string; untrusted_context?: string }[]; planRounds?: { round: number; steps: PlanStep[]; end: "done" | "replaced"; created: number }[]; timeline: { id: number; ts: number; actor: string; kind: string; text: string; session_id: string | null; files?: RFile[]; via?: string }[]; artifacts: { id: string; kind: string; title: string; location: string | null; created: number; delivery_id: string | null }[]; decisions: DecisionView[]; dependents: string[]; relations?: ItemRelation[]
  dependency_wait?: DependencyWait | null
  dispatch?: ItemDispatch
  disk_usage?: ItemDiskUsage | null
  /** outputs delivered as records of the work (self-check screenshots, logs): `{artifact id: "record"}` */
  artifactRoles?: Record<string, string>
  /** the user's notes on the outputs, drafts and sent (ST-38) */
  annotations?: RAnnotation[]
  /** the item came from the main conversation (thread-routing §5): whether it reports back there */
  thread?: { follow: boolean; origin_msg: string } | null
  origin_view?: import("@/gen").ItemOriginView | null
  digest_rollup?: import("@/gen").DigestRollup | null
  digest_batch?: import("@/gen").DigestBatchSummary | null
  /** session-layer subagents / background tasks grouped by session id */
  sessionSubtasks?: Record<string, SessionSubtaskSummary[]> }
/** a message waiting for the session's next turn */
export type RQueued = { id: string; session_id?: string; text: string; via: string; created: number; files?: RFile[] }
export type SendNowResult = { result: "interrupted" | "sent" | "waiting"; reason?: string }
export type RExecutionSurface = { harness: string; model?: string | null; reasoning_effort?: ReasoningEffort | null }
export type RBot = { selection_validation?: "supported" | "unsupported" | "unknown" | "default"; id: string; owner?: string | null; name: string; role: string; specialties?: string[]; main: boolean; harness: string; model: string | null; reasoning_effort?: ReasoningEffort | null; fallback_surfaces?: RExecutionSurface[]; rules: string; persona: string; proactive: number; accept_mode: string; perm_mode: string; avatar: { color?: string; round?: number; accessory?: BotAccessory | null }; default_project: string | null; prompt: string | null; device: string | null; enabled: boolean; revision: number; updated: number; workspaces: string[] }
/** GET /sessions/:id/resume: the harness's own session, how to resume it there, and whether its transcript is on the Hub's machine */
export type RResume = { harness: string; id: string | null; cwd: string; cwd_exists: boolean; command: string | null; fork_command?: string | null; transcript_checked?: boolean; transcript: { path: string; updated: number | null; id: string | null; cwd: string | null; matches: boolean } | null }
export type RProject = { id: string; workspace_id: string; name: string; description: string; device_id: string; path: string; kind: "git" | "dir"; worktree: boolean; default_bot: string | null; remote_url?: string | null; default_branch?: string | null; release: { kind: string; cmd: string } | null; build_artifact_paths?: string[]; review_skill_id?: string | null; pre_merge_checks?: PreMergeCheckRule[]; archived: boolean; created: number; updated: number }
export type NewProjectInput = { name: string; path?: string; description?: string; worktree?: boolean; default_bot?: string | null; node?: string; remote_url?: string; default_branch?: string; build_artifact_paths?: string[] }
export type ProjectDestination = { parent: string; directory: string; node: string }
export type ProjectSetup = Omit<NewProjectInput, "path"> & ProjectDestination & { preview: string } & (
  { mode: "empty" } | { mode: "clone"; remote: string; branch?: string }
)
export type CloneProgress = { phase: "connecting" | "receiving" | "resolving" | "checkout" | "registering"; percent?: number }
export type RWorkspace = { id: string; name: string; description: string; item_prefix: string; sort: number; created: number; role?: string }
export type RTag = { id: string; name: string; cat: string; description: string; created_by: string; created: number }
export type ConversationMessage = { id: string; author: "me" | "steve"; text: string; item_id: string | null; meta: any; created: number }
/** a device's room for sessions as the Hub keeps to it: running now, at most `max` (its saved concurrent-turn limit, 1–256), the rest waiting */
/** the most a device may be set to run at once */
export const SESSIONS_MAX = 256
/** Lower bound for per-Node Hub-enforced upgrade download rate limit (64 KB/s). */
export const NODE_UPGRADE_RATE_LIMIT_MIN_BPS = 64 * 1024
/** Upper bound for per-Node Hub-enforced upgrade download rate limit (1 GB/s). */
export const NODE_UPGRADE_RATE_LIMIT_MAX_BPS = 1024 * 1024 * 1024
export type RDevice = { id: string; name: string; roles: string[]; os: string; version: string; status: string; max_sessions: number; seen: number; created: number; revision?: number; node_id?: string | null; can_configure?: boolean; connected?: boolean | null; config_reason?: string; eligibility?: { state: "eligible" | "ineligible" | "unknown"; reason: string }; occupancy?: number | null; running?: number; waiting?: number }
/** one directory of a Node's machine, for choosing a project's directory: `path` and `parent` show the home directory as `~`;
 *  `denied`: it exists but the Hub is not allowed to read it */
export type RBrowse = { path: string; parent: string | null; exists: boolean; denied: boolean; git: boolean; dirs: { name: string; path: string; git: boolean }[]; more: boolean }
export type RBuild = { version: string; commit: string; target: string }
export type RUpgradePolicy = "auto" | "notify" | "off"
export type RUpgradeDefault = { policy: RUpgradePolicy; hub?: RBuild | null; drain_secs?: number | null; health_secs?: number | null }
/** one Hub-managed upgrade of a Node, as the Hub records it */
export type RNodeUpgradeRun = {
  operation_id: string
  version: string
  from_version?: string | null
  phase: string
  cancelled_from?: string | null
  error?: string | null
  failure?: NodeUpgradeFailure | null
  requested_by: string
  requested_by_name?: string | null
  requested_by_self?: boolean
  force: boolean
  created: number
  updated: number
}
/** live archive transfer progress during `staging`, kept in memory on the Hub */
export type RNodeUpgradeTransfer = { done: number; total: number; rate: number | null; last_byte_at: number | null; path: NodeUpgradeTransferPath | null; restarts: number }
/** automatic retry progress for failed staging transfers targeting the Hub's current build */
export type RNodeUpgradeAutoRetry = { attempts: number; max_attempts: number; will_retry: boolean }
/** what the Hub knows of a Node's build and whether it can upgrade it (`reason`: outdated | current | manual | unknown | hub_dev_build) */
export type RNodeUpgrade = { build?: RBuild | null; checked_at?: number | null; stale?: boolean; policy: RUpgradePolicy; own_policy?: RUpgradePolicy | null; rate_limit_bps?: number | null; auto_retry?: RNodeUpgradeAutoRetry | null; can: boolean; reason: string; link_mode?: NodeLinkMode; protocol_older?: NodeProtocolOlder | null; latest?: RNodeUpgradeRun | null; transfer?: RNodeUpgradeTransfer | null }
/** how a Node's latest link reached the Hub, as the Hub saw it arrive (kept while it is away; `linked` says whether it is up):
 * `route` where its machine is, `via` what it came through, `latency_ms` the latest round trip of a call while it is linked */
export type RNodeLink = { route: "loopback" | "lan" | "tailnet" | "public" | "unknown"; tls: boolean; via: "direct" | "proxy" | "tailcat"; peer?: string; since: number; latency_ms: number | null; latency_at: number | null }
export type ConfinementStatus =
  | { state: "confined"; backend: string }
  | { state: "unconfined"; reason: string }
/** what a Node's machine is, as the Node last said (`node.host`); `os`/`arch` as Rust names them (`macos`, `aarch64`) */
export type RNodeHost = { hostname?: string; os: string; os_name?: string; os_version?: string; arch: string; cpus?: number; mem_total?: number; file_access?: FileAccessReport; confinement?: ConfinementStatus | null; policy?: NodePolicyState | null }
/** one removal of a Node from its machine, as the Hub records it: `requested` | `draining` | `cancelling` | `ready` |
 * `confirming`, then `removed` (unpaired), `unconfirmed` (it did not confirm), `failed` or `manual` (it cannot remove itself) */
export type RNodeRemovalRun = { operation_id: string; phase: string; error?: string | null; requested_by: string; grace_secs: number; created: number; updated: number }
/** whether the Hub can ask a Node to remove itself from its machine (`reason`: ok | offline | manual | unknown | local |
 * unpaired), its latest removal, and the command to run on its machine instead */
export type RNodeRemoval = { reason: string; latest?: RNodeRemovalRun | null; command: string; grace_secs?: number }
export type RNodeBoundBot = { id: string; name: string; harness: string; model?: string | null }
export type RNode = { node_id: string; name: string; fingerprint: string; state: "pending" | "active" | "paused" | "revoked"; linked: boolean; local: boolean; link_mode?: NodeLinkMode; protocol?: number | null; protocol_older?: NodeProtocolOlder | null; node_version?: string | null; hub_version?: string | null; local_updating?: RLocalNodeUpdating | null; last_seen?: number | null; offline?: NodeOffline | null; link_error?: { at: number; error: string }; max_sessions?: number; running?: number; waiting?: number; owner_context?: boolean | null; upgrade?: RNodeUpgrade; removal?: RNodeRemoval; link?: RNodeLink | null; host?: RNodeHost | null; auto_archived?: boolean; sessions_30d?: number; queued_sessions?: number; exclusive_bot_count?: number; bound_bots?: RNodeBoundBot[] }
/** A Node's latest sample and day of vitals. Network rates are bytes per second. */
export type RVitals = import("./gen/NodeVitalsDay").NodeVitalsDay
export type RPairing = { code: string; expires: number; pin: string | null; hub_id: string }
/** remote Nodes over tailcat: `hub_url` is `tailcat:<address>:<port>` once it runs */
/** a remote install over tailcat's SSH: the command for the target, then its steps */
export type RInstall = { id: string; state: "waiting" | "running" | "done" | "failed"; command: string; steps: RInstallStep[]; node_id: string | null; error: string | null; failed_step?: RInstallKind | null; address?: string | null; created?: number; transfer_route?: "direct_observed" | "derp_observed" | null }
export type RInstallKind = "probe" | "fetch" | "send" | "setup" | "done"
/** fetch: download, cached (a copy fetched before, checked again) or verify; send: send; setup: install, pair, adapters, start */
export type RInstallProgress = { phase: string; done: number; total: number | null; rate: number | null; eta_secs?: number }
/** a step of a remote install: `elapsed_ms` is up to now while it runs */
export type RInstallStep = { kind: RInstallKind; at: number; text: string; ended?: number | null; elapsed_ms?: number; progress?: RInstallProgress | null; transfer_ms?: number; unpack_ms?: number }
export type RTailcat = { available: boolean; enabled: boolean; running?: boolean; address?: string | null; hub_url?: string | null; port?: number; error?: string | null }
/** Strongly-typed adapter properties accepted by `POST /api/system/harnesses` (`steve-harness-spec::PropertiesPatch`). */
export type AddHarnessModes = Partial<Record<"plan" | "ask" | "accept_edits" | "auto" | "full_access", string>>
export type AddHarnessProperties = {
  modes?: AddHarnessModes
  nested_sandbox?: boolean
  resume_cli?: string | null
  probe_initialize?: boolean
}
export type AddHarnessInput = {
  id: string
  name?: string
  command: string
  args?: string[]
  properties?: AddHarnessProperties
}
/** `custom`: an adapter declared by the Hub's harness manifest, with `error` and `install_hint` when it has them */
/** a harness adapter as the Hub knows it: what its Node's probe said (modes are Steve's: plan, ask, accept_edits, auto, full_access) */
export type RRuntime = {
  id: string; name: string; ok: boolean; version: string; path: string; models: string[]; note: string; custom?: boolean; builtin?: boolean; error?: string | null; install_hint?: string | null
  brand_mark?: string; model_strip_prefixes?: string[]
  adapter_version?: string | null; default_model?: string | null; efforts?: string[]; effort_mode?: EffortMode; effort_map?: EffortMapping[]; modes?: string[] | null
  /** its adapter declares where it reads skills, so a Bot's skills reach its sessions (absent: not said) */
  skills?: boolean
  caps?: { sessions: boolean; jobs: boolean; images: boolean; resume: boolean; history: boolean; mcp_http: boolean; system_prompt: boolean; fork?: boolean } | null
  auth?: { id: string; name: string; description?: string | null }[]
  resume_command?: string | null; fork_command?: string | null
  /** Registry-managed components and the local Node's setup result (absent: the harness has no managed components). */
  setup?: {
    state: "not_installed" | "installing" | "ready" | "unavailable" | "unknown"
    components: {
      id: string; name: string; package: string; version?: string | null; path?: string | null
      /** Evidence for the expected component target. */
      status: "installed" | "missing" | "unknown"
      /** Another discovered executable; does not establish that the expected target is complete. */
      detected?: { path: string; version?: string | null } | null
    }[]
    can_install: boolean; reason?: string | null; help?: string | null; error?: string | null
  }
}
export type RSubagentCapability = SubagentCapability
export type RBackgroundTaskCapability = BackgroundTaskCapability
export type RUsageAttribution = UsageAttribution
export type RResumeCapability = ResumeCapability
export type RAdapterUpgradeCapability = UpgradeCapability
export type RAdapterCapabilities = AdapterCapabilities
export type RSubtaskOrigin = "subagent" | "background_task" | "native_workflow"
export type RSubtaskStatus = "queued" | "running" | "needs_you" | "done" | "failed" | "cancelled"
export type RSubtaskUsage = {
  input?: number | null
  output?: number | null
  cache_read?: number | null
  cache_write?: number | null
  reasoning?: number | null
  total_tokens?: number | null
  context_used?: number | null
  context_limit?: number | null
  cost?: { decimal: string; currency: string } | null
}
export type RSubtaskView = {
  id: string
  parent?: string | null
  external_id?: string | null
  origin: RSubtaskOrigin
  status: RSubtaskStatus
  title: string
  actor?: string | null
  model?: string | null
  progress?: string | null
  summary?: string | null
  error?: string | null
  can_cancel?: boolean
  duration_ms?: number | null
  usage?: RSubtaskUsage | null
}
/** Read-only report from one particular Node, never the Hub's merged model catalogue. */
export type RNodeHarness = NodeHarnessView
export type RNodeHarnessReport = NodeHarnessReportView
export type RMissingCommandDiagnostic = MissingCommandDiagnostic
export type RTranscriptPage = { events: REvent[]; next: number | null }
export type REvent = { seq: number; ts: number; kind: string; data: any }
export type Proposal = { id: string; title: string; target: { kind: string; id?: string }; href: string; changes: { label: string; from: string; to: string }[]; created_by?: string; patch?: Record<string, unknown> }
export type LocalSession = { key: string; harness: string; title: string; cwd: string; when: number; size: number; imported: boolean }
/** a newer Steve release the Hub's last version check found (`owner`: this user may install it) */
export type StateUpdate = { version: string; owner: boolean }
export type Shell = {
  modules: OptionalModules
  version: string; web_version: string; build_commit?: string | null; build_channel?: string | null; /** the user is the instance's owner */ owner?: boolean; update?: StateUpdate | null
  me?: MemberIdentity | null; members?: MemberIdentity[]; timezone?: UserTimezone
  workspace: RWorkspace; workspaces: RWorkspace[]; bots: RBot[]; allBots: { id: string; name: string; owner?: string | null; workspaces: string[] }[]
  projects: RProject[]; tags: RTag[]; settings: Record<string, string>
  harnessNames?: Record<string, string>
  notifySeen?: number
  dismissedAlerts?: string[]
}
export type Summary = { ws: string; workspace_name: string; thinking: boolean; live?: ThreadLiveSnapshot | null; hold: RHold | null; local_node_updating?: RLocalNodeUpdating | null }
export type RHold = { item: string; running: number; since: number }
export type RLocalNodeUpdating = LocalNodeUpdating
export type RNotice = { id: string; kind: "release" | "archive" | "system"; level: "info" | "success" | "fail"; text: string; item_id: string | null; created: number; closed?: boolean }
export type HubEvent = Envelope<BusEvent> | StreamControl

/** an A2UI action as the page sends it (A2UI v0.9.1 `action` plus where it came from); `data`: the surface's data model then */
export type A2uiSubmit = { block: string; surfaceId: string; sourceComponentId: string; name: string; label: string; context: Record<string, unknown>; data: unknown; timestamp: string }
/** what the Hub kept of it on the reply (`meta.a2ui[block:surface]`) */
export type A2uiRecord = { name: string; label?: string; sourceComponentId: string; context: Record<string, unknown>; data?: unknown; at: number; message?: string }
/** an uploaded attachment, as messages, comments and session events carry it */
export type RFile = { id: string; name: string; mime: string; size: number }
/** where on an output a note is: a region of an image (fractions of it), selected text, a PDF page, or the whole file;
 * `at` names the part it is in (a sheet, a slide) */
export type RAnchor = ({ type: "region"; x: number; y: number; w: number; h: number } | { type: "text"; quote: string; prefix?: string; suffix?: string; line?: number } | { type: "page"; page: number } | { type: "file" }) & { at?: string }
/** a note on one output as delivered (`artifact_id` is its version); `path`: a file inside a folder output */
export type RAnnotation = { id: string; item_id: string; artifact_id: string; path: string; anchor: RAnchor; note: string; status: "draft" | "sending" | "sent"; send_key: string | null; timeline_id: number | null; created: number; updated: number; sent: number | null }
/** what an item's output holds (`/items/:id/artifacts/:art/preview`); `path` is an entry inside a folder output */
export type ROutFile = { name: string; path: string; size?: number; modified?: number | null }
export type ROutCommit = { hash: string; subject: string; author: string; at: number | null }
export type ROutPreview =
  | ({ type: "text"; lang: string; text: string; truncated: boolean; from?: string } & ROutFile)
  | ({ type: "image" | "pdf" | "video" | "audio"; mime: string; large: boolean } & ROutFile)
  | ({ type: "binary" } & ROutFile)
  | ({ type: "office"; mime: string; large: boolean } & ROutFile)
  | { type: "dir"; path: string; truncated: boolean; entries: { name: string; dir: boolean; size: number | null; modified: number | null; form: "image" | "pdf" | "video" | "audio" | null }[] }
  | { type: "commit"; hash: string; author: string; at: number | null; message: string; stat: string; diff: string; truncated: boolean }
  | { type: "branch"; branch: string; base: string | null; worktree: string | null; commits: ROutCommit[]; stat: string; diff: string; truncated: boolean }
  | { type: "link"; url: string }
  | { type: "missing"; reason: string }
export const outRawUrl = (item: string, art: string, path?: string, download = false) =>
  withWs(`/api/items/${encodeURIComponent(item)}/artifacts/${encodeURIComponent(art)}/raw${qs({ path, download: download ? 1 : undefined })}`)
export const fileUrl = (id: string, download = false) => withWs(`/api/files/${encodeURIComponent(id)}${download ? "?download=1" : ""}`)

/* the workspace this page shows, sent with every request: the workspace cookie is shared by all tabs, so a tab
 * switching workspace must never redirect another page's requests (the Hub refuses a browser write without it) */
let pageWs = ""
export const setPageWorkspace = (id: string) => { pageWs = id }
/* and the UI language, so the Hub answers errors and labels in it (the Hub falls back to zh-CN) */
export const wsHeaders = (h: Record<string, string> = {}): Record<string, string> => ({ ...h, "accept-language": lang(), ...(pageWs ? { "x-steve-ws": pageWs } : {}) })
/** the same for what can't carry a header (an EventSource, an <img>, a download link): `?ws=` */
export const withWs = (path: string) => { const url = hubUrl(path); return pageWs ? `${url}${url.includes("?") ? "&" : "?"}ws=${encodeURIComponent(pageWs)}` : url }

/** what the Hub's last 401 offered: its sign-in page (`link`: OIDC or the local development login) and/or signing in
 * with a user's name and an access token (`token`, A1) */
export const signIn: { link: string | null; token: boolean; /** the Hub does not let this page's origin in yet (it says so on a 401, or refuses the call outright, below): a
   * browser sign-in could not come back here, signing in by token lets the origin in */ refused: boolean } = { link: null, token: false, refused: false }
export class Unauthenticated extends Error { login: string | null; constructor(login: string | null, token?: boolean) { super("unauthenticated"); this.login = login; signIn.link = login; if (token !== undefined) signIn.token = token } }
/** A Hub on another origin refuses a page it has not let in yet before the call is made (its preflight answers 403),
 * and the page sees only a failed fetch, never the 401. When the Hub still answers `hello` (open to any origin), the
 * page is not signed in there rather than cut off: it is shown how to sign in, by token, which lets its origin in. */
async function refused(e: unknown): Promise<never> {
  if (typeof hubBase === "function" && hubBase() && e instanceof TypeError) {
    const h = await hello(hubBase(), 4000).catch(() => null)
    if (h) { signIn.refused = true; throw new Unauthenticated(null, h.login.token) }
  }
  throw e
}
async function apiFetch(method: string, path: string, body?: unknown, signal?: AbortSignal, scope?: ModuleScope, keepalive?: boolean): Promise<Response> {
  /* a read that stalls (proxy, dropped connection) must fail, not leave a view loading forever; a delete (no body) is
   * keepalive so one sent as the page goes away, like a forget whose Undo ran out, still reaches the Hub */
  const headers = { ...wsHeaders(body !== undefined ? { "content-type": "application/json" } : {}), ...(scope ? { "x-steve-ws": scope.workspace } : {}) }
  const p = fetch(scope ? scope.hub + "/api" + path : hubUrl("/api" + path), {
    method,
    headers,
    body: body !== undefined ? JSON.stringify(body) : undefined,
    credentials: "include",
    cache: "no-store",
    signal: signal ?? (method === "GET" ? AbortSignal.timeout(30_000) : undefined),
    keepalive: keepalive ?? (method === "DELETE" && body === undefined),
  })
  return scope ? p : p.catch(refused)
}
/** what a command on a decision answers: the decision as it now stands */
export type DecisionAnswer = {
  id: string
  revision: number
  status: string
  kind: string
  subject_type: string
  release_status?: ItemReleaseStatus
  result?: any
  undo?: { operation: string } | null
}
/* the newest revision a command committed (`x-steve-rev`), by its answer: the views catch up to it (data/sync.ts) */
const writeRevs = new WeakMap<object, number>()
export const revOf = (answer: unknown): number => (answer && typeof answer === "object" ? writeRevs.get(answer) ?? 0 : 0)
/** `GET /api/snapshot`: `null` when it did not change since `etag` (304) */
async function snapshot(kinds: string, etag?: string): Promise<{ snapshot: Snapshot; etag: string } | null> {
  const r = await fetch(hubUrl(`/api/snapshot?kinds=${kinds}`), { headers: wsHeaders(etag ? { "if-none-match": etag } : {}), credentials: "include", cache: "no-store", signal: AbortSignal.timeout(30_000) }).catch(refused)
  if (r.status === 401) { const j = await r.json().catch(() => ({})); throw new Unauthenticated(j.login ?? null, j.token === true) }
  if (r.status === 304) return null
  if (!r.ok) throw new Error(t("shell:http.failed", { status: r.status }))
  return { snapshot: await r.json(), etag: r.headers.get("etag") ?? "" }
}
async function setupProject(p: ProjectSetup, progress: (p: CloneProgress) => void): Promise<RProject> {
  const interrupted = () => new Error(t("pages:projects.setupInterrupted"))
  const r = await apiFetch("POST", "/projects/setup", p, AbortSignal.timeout(660_000))
    .catch((e) => { throw e instanceof Unauthenticated ? e : interrupted() })
  if (r.status === 401) {
    const j = await r.json().catch(() => ({}))
    if (r.headers.get("x-steve-origin") === "refused") signIn.refused = true
    throw new Unauthenticated(j.login ?? null, j.token === true)
  }
  if (!r.ok) {
    const answer = await r.json().catch(() => ({}))
    throw new Error(answer.error ?? t("shell:http.failed", { status: r.status }))
  }
  // A POST so the clone URL is never in a query string. The Hub sends SSE JSON and
  // keepalives, and only the terminal project record confirms registration.
  if (!r.headers.get("content-type")?.startsWith("text/event-stream") || !r.body) throw interrupted()
  const reader = r.body.getReader(), decoder = new TextDecoder()
  let pending = ""
  try {
    for (;;) {
      const read = await reader.read().catch(() => { throw interrupted() })
      if (read.done) throw interrupted()
      const lines = (pending + decoder.decode(read.value, { stream: true })).split("\n")
      pending = lines.pop()!
      for (const line of lines) {
        if (!line.startsWith("data: ")) continue
        const event = JSON.parse(line.slice(6)) as CloneProgress | { project: RProject } | { error: string }
        if ("error" in event) throw new Error(event.error)
        if ("project" in event) return event.project
        progress(event)
      }
    }
  } finally {
    void reader.cancel().catch((e) => { if (!(e instanceof DOMException && e.name === "AbortError")) console.warn("clone progress reader cancel failed", e) })
  }
}
export class BotPlacementError extends Error {
  readonly blocked: PlacementBlocked
  readonly proposal?: BotProposal
  readonly offerId?: string
  constructor(message: string, blocked: PlacementBlocked, proposal?: BotProposal, offerId?: string) {
    super(message)
    this.blocked = blocked
    this.proposal = proposal
    this.offerId = offerId
  }
}

/** Structured per-Node repository/directory access refusal returned by binding endpoints. */
export class ProjectAccessError extends Error {
  readonly status: number
  readonly accessStatus: ProjectNodeAccessStatus
  readonly accessReason: ProjectNodeAccessReason
  readonly accessDetail?: string | null
  constructor(
    status: number,
    message: string,
    accessStatus: ProjectNodeAccessStatus,
    accessReason: ProjectNodeAccessReason,
    accessDetail?: string | null,
  ) {
    super(message)
    this.status = status
    this.accessStatus = accessStatus
    this.accessReason = accessReason
    this.accessDetail = accessDetail
  }
}

/** A Hub HTTP failure, including a missing resource or route. */
export class HubError extends Error {
  status: number
  code?: Code
  reason?: Reason | null
  params?: Params
  constructor(status: number, msg: string, code?: Code, reason?: Reason | null, params?: Params) {
    super(reasonText({ error: msg, reason, params }))
    this.status = status
    this.code = code
    this.reason = reason
    this.params = params
  }
}

/** A resource that outlives a workspace/Hub switch can bind requests to the scope it was loaded in. */
export type ModuleScope = { workspace: string; hub: string }
/** Single JSON HTTP transport for both core and module Hub API endpoints. */
export async function modReq<T>(method: string, path: string, body?: unknown, signal?: AbortSignal, scope?: ModuleScope, opts?: { keepalive?: boolean }): Promise<T> {
  const r = await apiFetch(method, path, body, signal, scope, opts?.keepalive)
  const json = (r.headers.get("content-type") ?? "").includes("application/json")
  const j: any = json ? await r.json().catch(() => undefined) : undefined
  /* the session's own 401 carries `login`; a 401 from a module (e.g. 请重新登录后再登记) is an ordinary error */
  if (r.status === 401 && (r.headers.get("x-steve-origin") === "refused" || (j?.error === "unauthenticated" && "login" in j))) {
    if (r.headers.get("x-steve-origin") === "refused") signIn.refused = true
    throw new Unauthenticated(j?.login ?? null, j?.token === true)
  }
  if (!r.ok) {
    if (j?.placement) throw new BotPlacementError(j.error, j.placement, j.proposal, j.offer_id)
    if (typeof j?.access_reason === "string") {
      throw new ProjectAccessError(
        r.status,
        j.error ?? t("shell:http.failed", { status: r.status }),
        (j.access_status as ProjectNodeAccessStatus | undefined) ?? "denied",
        j.access_reason as ProjectNodeAccessReason,
        j.access_detail ?? null,
      )
    }
    throw new HubError(r.status, j?.error ?? t("shell:http.failed", { status: r.status }), j?.code, j?.reason, j?.params)
  }
  if (!json && method !== "GET" && (await r.text()) === "") return {} as T
  if (j === undefined) throw new Error(t("shell:http.incomplete"))
  const rev = Number(r.headers.get("x-steve-rev"))
  if (rev > 0 && j && typeof j === "object") writeRevs.set(j, rev)
  return j as T
}
/** `?a=1&b=2` from the defined, non-empty values */
export const qs = (o: Record<string, string | number | boolean | undefined | null>) => { const s = new URLSearchParams(); for (const [k, v] of Object.entries(o)) if (v !== undefined && v !== null && v !== "") s.set(k, String(v)); const x = s.toString(); return x ? "?" + x : "" }
const get = <T>(p: string, signal?: AbortSignal) => modReq<T>("GET", p, undefined, signal)
const post = <T = any>(p: string, b: unknown = {}, signal?: AbortSignal) => modReq<T>("POST", p, b, signal)
const put = <T = any>(p: string, b: unknown) => modReq<T>("PUT", p, b)
const patch = <T = any>(p: string, b: unknown) => modReq<T>("PATCH", p, b)
const del = <T = any>(p: string, b?: unknown) => modReq<T>("DELETE", p, b)
export const api = {
  snapshot,
  messagePage: (before: string, signal?: AbortSignal) => get<PageOf<MessageView>>(`/views/page${qs({ kind: "message", before })}`, signal),
  archivedItems: (before?: string) => get<PageOf<ItemView>>(`/views/page${qs({ kind: "item", status: "archived", before })}`),
  endedSessions: (before?: string) => get<PageOf<SessionView>>(`/views/page${qs({ kind: "session", status: "ended", before })}`),
  itemSessions: (items: string[]) => get<ById>(`/views${qs({ kind: "session", items: items.join(",") })}`),
  views: (kind: string, ids: string[]) => get<ById>(`/views${qs({ kind, ids: ids.join(",") })}`),
  /** settled decisions (resolved or expired) after `since`, newest first */
  settledDecisions: (since: number, limit = 100, before?: string) => get<PageOf<DecisionView>>(`/views/page${qs({ kind: "decision", status: "settled", since, limit, before })}`),
  editReplyDraft: (id: string, previous: string, text: string) => patch(`/decisions/${encodeURIComponent(id)}/draft`, { previous, text }),
  /** the link that opens a chat message in its platform's own client, asked when its card shows */
  messageOpenUrl: (id: string) => get<{ url: string | null; provider?: string | null }>(`/chan-messages/${encodeURIComponent(id)}/open-url`),
  shell: (signal?: AbortSignal) => get<Shell>("/shell", signal),
  summary: () => get<Summary>("/summary"),
  notifications: () => get<RNotice[]>("/notifications"),
  runtimes: (fresh = false) => get<RRuntime[]>(`/runtimes${qs({ fresh: fresh ? 1 : undefined })}`),
  tags: () => get<{ tags: RTag[]; uses: Record<string, number> }>("/tags?uses=1"),
  me: () => get<{ user: { id: string; name: string; email: string | null; role: string }; version: string; web_version: string; build_commit?: string | null; build_channel?: string | null }>("/me"),
  switchWs: (id: string) => post(`/workspaces/${id}/switch`), newWs: (p: { name: string; description?: string; item_prefix?: string }) => post<RWorkspace>("/workspaces", p), patchWs: (id: string, p: Partial<RWorkspace>) => patch(`/workspaces/${id}`, p),
  say: (text: string, files: string[] = [], mentions: { kind: "party" | "bot"; id: string }[] = [], to: { item?: string; reply_to?: string; client_id?: string; refs?: ThreadRef[] } = {}) => post<{ ok?: boolean; message_id?: string; duplicate?: boolean; in_flight?: boolean }>("/thread", { text, files, ...(mentions.length ? { mentions } : {}), ...(to.item ? { item: to.item } : {}), ...(to.reply_to ? { reply_to: to.reply_to } : {}), ...(to.client_id ? { client_id: to.client_id } : {}), ...(to.refs?.length ? { refs: to.refs } : {}) }),
  stop: () => post("/thread/stop"),
  /* a message said while Steve was on a turn waits for it; until then it can be changed or withdrawn (409 once it went) */
  threadQueuedEdit: (msg: string, text: string) => patch<{ ok: boolean }>(`/thread/queued/${msg}`, { text }),
  threadQueuedWithdraw: (msg: string) => del<{ text: string; files: RFile[] }>(`/thread/queued/${msg}`),
  promote: (msg: string) => post<{ id: string }>(`/thread/${msg}/promote`),
  /* the first meeting (the instance owner's): Steve's welcome opens it in the main conversation; skip ends it or says there is none */
  onboardStart: () => post<{ message: string }>("/onboard/start"), onboardSkip: () => post("/onboard/skip"),
  /* thread routing (§3.4–3.5, §7.2): offers, corrections, research runs */
  offer: (msg: string, body: OfferActionReq) => post<{ message_id: string; item?: { id: string }; items?: { id: string }[]; proposal_ids?: string[] }>(`/thread/${msg}/offer`, body),
  /* an A2UI button in a reply (ST-46): the Hub keeps one submission per surface and says it in the conversation */
  a2ui: (msg: string, a: A2uiSubmit) => post<{ already: boolean; message_id?: string; action: A2uiRecord }>(`/thread/${msg}/a2ui`, a),
  reroute: (msg: string, to: string) => post<{ message_id: string; item?: { id: string } }>(`/thread/${msg}/reroute`, { to }),
  threadRouteAction: (msg: string, itemId: string, action: ThreadRouteAction) =>
    post<ThreadRouteActionResponse>(`/thread/${msg}/route-action`, { item_id: itemId, action }),
  stopRun: (run: string) => post<{ ok: boolean }>(`/thread/runs/${run}/stop`), cancelRun: (run: string) => del<{ ok: boolean }>(`/thread/runs/${run}`),
  threadFollow: (item: string, follow: boolean) => patch(`/items/${item}/thread`, { follow }),
  readNotifications: (at?: number) => post<{ seen: number }>("/notifications/read", { at }),
  dismissNotice: (id: string) => post<{ ok: true }>(`/notifications/${encodeURIComponent(id)}/dismiss`, {}),
  item: (id: string, signal?: AbortSignal) => get<RItemDetail>("/items/" + id, signal),
  itemWorkflow: (id: string, signal?: AbortSignal) => get<ItemWorkflowResponse>(`/items/${encodeURIComponent(id)}/workflow`, signal),
  itemGit: (id: string, signal?: AbortSignal, opts?: { refresh?: boolean }) =>
    get<ItemGitResponse>(`/items/${encodeURIComponent(id)}/git${qs({ refresh: opts?.refresh ? 1 : undefined })}`, signal),
  itemGitDiff: (id: string, path: string, opts?: { oldPath?: string; signal?: AbortSignal }) =>
    get<ItemGitFileDiffResponse>(
      `/items/${encodeURIComponent(id)}/git/diff${qs({ path, old_path: opts?.oldPath || undefined })}`,
      opts?.signal,
    ),
  outPreview: (id: string, art: string, path?: string) => get<ROutPreview>(`/items/${encodeURIComponent(id)}/artifacts/${encodeURIComponent(art)}/preview${qs({ path })}`),
  delivery: (id: string) => get<Delivery>(`/file-deliveries/${encodeURIComponent(id)}`),
  /** "我的发布": the deliveries this user manages in the current workspace, newest first */
  myDeliveries: () => get<Delivery[]>("/file-deliveries"),
  setDeliveryInteractive: (id: string, interactive: boolean) => patch<Delivery>(`/file-deliveries/${encodeURIComponent(id)}`, { interactive }),
  deliveryShares: (id: string) => get<DeliveryShare[]>(`/file-deliveries/${encodeURIComponent(id)}/shares`),
  createDeliveryShare: (id: string, expires_at: number) => post<DeliveryShare>(`/file-deliveries/${encodeURIComponent(id)}/shares`, { expires_at }),
  revokeDeliveryShare: (id: string, token: string) => del(`/file-deliveries/${encodeURIComponent(id)}/shares/${encodeURIComponent(token)}`),
  annAdd: (id: string, p: { art: string; path?: string; anchor: RAnchor; note: string }) => post<RAnnotation>(`/items/${encodeURIComponent(id)}/annotations`, p),
  annEdit: (id: string, ann: string, note: string) => patch<RAnnotation>(`/items/${encodeURIComponent(id)}/annotations/${encodeURIComponent(ann)}`, { note }),
  annRemove: (id: string, ann: string) => del<{ ok: boolean }>(`/items/${encodeURIComponent(id)}/annotations/${encodeURIComponent(ann)}`),
  /* one send per key: the same key again (a second click, a retry) is answered `again` and sends nothing */
  annSend: (id: string, ids: string[], key: string) => post<{ ok: boolean; again: boolean; pending?: boolean; sent: number; timeline_id?: number | null; warning?: string }>(`/items/${encodeURIComponent(id)}/annotations/send`, { ids, key }),
  newItem: (p: { goal: string; bot?: string; team?: string; project?: string | null; node?: string; node_tags?: string[]; mode?: "start" | "propose"; client_id?: string; required_specialties?: string[] }) => post<{ id: string }>("/items", p),
  itemLifecycle: (id: string, command: "finish" | "new_cycle", cycle: number, revision: number, goal?: string) =>
    post(`/items/${id}/lifecycle`, { command, expected_cycle: cycle, expected_revision: revision, ...(goal ? { goal } : {}) }),
  itemAction: (id: string, action: string) => post(`/items/${id}/actions`, { action }), bulk: (ids: string[], op: string) => post<{ n: number }>("/items/bulk", { ids, op }),
  goal: (id: string, text: string, preserveUntrusted?: boolean) => post(`/items/${id}/goal`, preserveUntrusted ? { text, preserve_untrusted: true } : { text }),
  patchItem: (id: string, p: Partial<{ title: string; priority: string; due: string | null; star: boolean; accept_mode: string; project_id: string | null; tags: string[] }>) => patch(`/items/${id}`, p),
  /* only the instance's owner switches it; nothing else writes it */
  designGate: (id: string, on: boolean) => put<{ id: string }>(`/items/${encodeURIComponent(id)}/design-gate`, { on }),
  deleteItem: (id: string) => del(`/items/${id}`),
  supplement: (id: string, text: string, mode: "auto" | "steer" | "new", files: string[] = []) => post(`/items/${id}/supplement`, { text, mode, files }), deliver: (id: string) => post(`/items/${id}/deliver`),
  reclaimItemArtifacts: (id: string) => post<Reclaimed>(`/items/${encodeURIComponent(id)}/reclaim-artifacts`, {}),
  reassign: (id: string, bot: string) => post(`/items/${id}/reassign`, { bot }),
  handoffItem: (id: string, p: { bot?: string; harness?: string; model?: string; effort?: ReasoningEffort; make_bot_default?: boolean }) =>
    post<{ session: string; bot_default_updated?: { bot: string; previous: { harness: string; model: string | null; reasoning_effort: ReasoningEffort | null } }; bot_default_skipped?: "instance_owner_required" }>(`/items/${id}/handoff`, p),
  dependencyWait: (id: string) => get<DependencyWait>(`/items/${id}/dependency-wait`),
  saveDependencyWait: (id: string, body: { expected_cycle: number; resume: DependencyWait["resume_override"]; reason: string }) => post<DependencyWait>(`/items/${id}/dependency-wait`, body),
  addDep: (id: string, dep: string) => post(`/items/${id}/deps`, { dep }), rmDep: (id: string, dep: string) => del(`/items/${id}/deps/${dep}`),
  addItemRelation: (id: string, body: ItemRelationInput) => post(`/items/${encodeURIComponent(id)}/relations`, body),
  retypeItemRelation: (id: string, target: string, body: { from_kind: ItemRelationKind; to_kind: ItemRelationKind; direction?: ItemRelationDirection; reason?: string }) =>
    patch(`/items/${encodeURIComponent(id)}/relations/${encodeURIComponent(target)}`, body),
  rmItemRelation: (id: string, target: string, kind: ItemRelationKind, direction: ItemRelationDirection = "outgoing") =>
    del(`/items/${encodeURIComponent(id)}/relations/${encodeURIComponent(target)}?kind=${encodeURIComponent(kind)}&direction=${encodeURIComponent(direction)}`),
  snooze: (id: string, label: string | null, until: number | null) => post(`/items/${id}/snooze`, { label, until }),
  transcript: (id: string, before?: number, signal?: AbortSignal) =>
    get<RTranscriptPage>(`/sessions/${encodeURIComponent(id)}/events?align=turn${before == null ? "" : "&before=" + before}`, signal),
  transcriptAfter: (id: string, after: number, through?: number, signal?: AbortSignal) =>
    get<RTranscriptPage>(`/sessions/${encodeURIComponent(id)}/events?after=${after}${through == null ? "" : "&through=" + through}`, signal),
  transcriptMarks: (id: string) => get<{ marks: number[] }>(`/sessions/${encodeURIComponent(id)}/events/marks`),
  searchSessions: (q: string) => get<string[]>(`/sessions/search?q=${encodeURIComponent(q)}`),
  sessionSay: (id: string, text: string, mode: "steer" | "queue", files: string[] = []) => post(`/sessions/${id}/messages`, { text, mode, files }), cancel: (id: string) => post(`/sessions/${id}/cancel`), cancelSubtask: (id: string, subtaskId: string) => post<{ ok: boolean }>(`/sessions/${encodeURIComponent(id)}/subtasks/${encodeURIComponent(subtaskId)}/cancel`), endSession: (id: string) => post(`/sessions/${id}/end`), continueSession: (id: string) => post<{ session: string }>(`/sessions/${id}/continue`), handoffSession: (id: string, p: { bot?: string; harness?: string; model?: string; effort?: ReasoningEffort; make_bot_default?: boolean }) => post<{ session: string; bot_default_updated?: { bot: string; previous: { harness: string; model: string | null; reasoning_effort: ReasoningEffort | null } }; bot_default_skipped?: "instance_owner_required" }>(`/sessions/${id}/handoff`, p),
  renameSession: (id: string, title: string) => patch(`/sessions/${id}`, { title }), removeSession: (id: string) => del(`/sessions/${id}`), dropQueued: (id: string) => del("/queued/" + id),
  queued: (sid: string) => get<RQueued[]>(`/sessions/${sid}/queued`), resumeInfo: (sid: string) => get<RResume>(`/sessions/${sid}/resume`),
  queuedEdit: (sid: string, qid: string, text: string) => patch<RQueued>(`/sessions/${sid}/queued/${qid}`, { text }),
  queuedRemove: (sid: string, qid: string) => del<RQueued>(`/sessions/${sid}/queued/${qid}`),
  queuedSendNow: (sid: string, qid: string) => post<SendNowResult>(`/sessions/${sid}/queued/${qid}/send-now`),
  fork: (id: string, seq: number, goal: string, asSession: boolean) => post<{ item?: string; session?: string }>(`/sessions/${id}/fork`, { seq, goal, asSession }), link: (id: string, item: string) => post(`/sessions/${id}/link`, { item }),
  localSessions: () => get<LocalSession[]>("/local-sessions"), importSessions: (keys: string[]) => post<(string | { error: string })[]>("/local-sessions/import", { keys }),
  dismissDrafts: (ids: string[]) => post<{ ids: string[] }>("/decisions/dismiss-drafts", { ids }),
  decide: (id: string, choice: string, text?: string, revision?: number) => post<DecisionAnswer>("/decisions/" + id, { choice, text, revision }),
  undo: (id: string, revision: number) => post<DecisionAnswer>(`/decisions/${id}/undo`, { revision }),
  dismiss: (id: string, revision: number) => post<DecisionAnswer>(`/decisions/${id}/dismiss`, { revision }),
  newBot: (p: Partial<RBot> & { name: string }) => post<RBot>("/bots", p), draftBot: (desc: string) => post<RBot>("/bots/draft", { desc }), patchBot: (id: string, p: Partial<RBot>) => patch<RBot>("/bots/" + id, p),
  botWorkspaces: (id: string, ids: string[]) => put(`/bots/${id}/workspaces`, { ids }), dupBot: (id: string) => post<RBot>(`/bots/${id}/duplicate`), deleteBot: (id: string, to: string, memory: "delete" | "export") => del<{ moved: string[]; memories: any[] }>("/bots/" + id, { to, memory }), removeBotFromWorkspace: (id: string, to: string, memory: "delete" | "export" | "keep") => del<{ moved: string[]; memories: any[]; removed_workspace: string }>(`/bots/${id}/workspace`, { to, memory }), restoreBot: (id: string) => post(`/bots/${id}/restore`),
  botPrompt: (id: string) => get<{ generated: string; custom: string | null }>(`/bots/${id}/prompt`), memories: (id: string) => get<{ id: string; text: string; source: string; created: number }[]>(`/bots/${id}/memories`),
  addMemory: (id: string, text: string) => post(`/bots/${id}/memories`, { text }), editMemory: (id: string, text: string) => patch(`/memories/${id}`, { text }), deleteMemory: (id: string) => del(`/memories/${id}`), clearMemories: () => del("/memories"),
  newProject: (p: NewProjectInput) => post<RProject>("/projects", p),
  projectDestination: (p: ProjectDestination, signal: AbortSignal) => post<{ path: string }>("/projects/setup/preview", p, signal),
  setupProject,
   patchProject: (id: string, p: Partial<RProject>) => patch<RProject>("/projects/" + id, p),
  describeProject: (path: string, node?: string) => post<{ name: string; description: string; git: boolean }>("/projects/describe", { path, ...(node ? { node } : {}) }),
  browse: (path: string, node = "hub") => get<RBrowse>(`/fs/browse?path=${encodeURIComponent(path)}&node=${encodeURIComponent(node)}`),
  newTag: (p: { name: string; cat: string; description: string }) => post<RTag>("/tags", p), patchTag: (id: string, p: Partial<RTag>) => patch("/tags/" + id, p), deleteTag: (id: string) => del("/tags/" + id), mergeTag: (id: string, into: string) => post(`/tags/${id}/merge`, { into }),
  settings: (p: Record<string, string>) => patch("/settings", p),
  meTimezone: () => get<UserTimezone>("/me/timezone"),
  setMeTimezone: (timezone: string | null) => put<UserTimezone>("/me/timezone", { timezone }),
  /** `field` + `base` (bot targets): draft only the bot's working rules or own system prompt, from the text the editor shows */
  draft: (target: { kind: string; id?: string; field?: "rules" | "prompt"; base?: string }, text: string) => post<Proposal>("/config/draft", { target, text }), apply: (id: string) => post<{ ok: boolean; kept?: string[] }>(`/config/${encodeURIComponent(id)}/apply`), undoConfig: (id: string) => post<{ ok: boolean; kept?: string[] }>(`/config/${encodeURIComponent(id)}/undo`), dropConfig: (id: string) => post<{ ok: boolean; kept?: string[] }>(`/config/${encodeURIComponent(id)}/drop`),
  devices: () => get<{ devices: RDevice[] }>("/devices"),
  /** Installs only this registry entry's declared components, on its Node. */
  installHarness: (id: string) => post<{ accepted: boolean; restart?: boolean }>("/system/harnesses/" + encodeURIComponent(id) + "/install"),
  harnessUpdates: (node: string, fresh = false) => get<import("./harness-update-status").HarnessUpdates>("/node-harness-updates/" + encodeURIComponent(node) + (fresh ? "?fresh=1" : "")),
  upgradeHarness: (node: string, harness: string, operation: string, versions: Record<string, string>, retry_unknown = false, self_update: string[] = []) =>
    post<import("./harness-update-status").UpgradeHarnessResponse>("/node-harness-updates/" + encodeURIComponent(node) + "/" + encodeURIComponent(harness), { operation, versions, self_update, retry_unknown }),
  setHarnessAutoUpgrade: (node: string, body: import("./harness-update-status").SetHarnessAutoUpgrade) =>
    put<import("./harness-update-status").HarnessAutoUpgradePolicy>("/node-harness-updates/" + encodeURIComponent(node) + "/auto-upgrade", body),
  /** declares a harness adapter in the Hub's manifest (in force after the Hub restarts) */
  addHarness: (p: AddHarnessInput) => post<{ saved: boolean; restart: boolean }>("/system/harnesses", p),
  removeHarness: (id: string) => del<{ removed: boolean; restart: boolean }>("/system/harnesses/" + encodeURIComponent(id)), patchDevice: (id: string, p: { revision: number; name?: string; status?: string; max_sessions?: number }) => modReq<{ device: RDevice }>("PATCH", "/devices/" + encodeURIComponent(id), p, AbortSignal.timeout(30_000)),
  /** `off`: this Hub does not listen for remote Nodes (STEVE_NODE_LISTEN=0, or a read-only copy) */
  nodes: (includeArchived = false) => get<{ nodes: RNode[]; off?: boolean; hub_version?: string; archived_count?: number }>("/nodes" + (includeArchived === true ? "?include_archived=1" : "")),
  adminNodes: () => get<AdminNodesResponse>("/admin/nodes"),
  adminNodeAction: (id: string, action: AdminNodeAction) =>
    post<{ ok: boolean }>(`/admin/nodes/${encodeURIComponent(id)}/${action}`, {}),
  nodeHarnesses: () => get<NodeHarnessesResponse>("/node-harnesses"),
  refreshNodeHarnesses: (id: string) => get<NodeHarnessRefreshResponse>(`/node-harnesses/${encodeURIComponent(id)}?fresh=1`),
  installNodeHarness: (node: string, harness: string) =>
    post<InstallNodeHarnessResponse>(`/node-harnesses/${encodeURIComponent(node)}/${encodeURIComponent(harness)}/install`, {}),
  setNodeHarnessState: (node: string, harness: string, body: SetNodeHarnessState) =>
    put<{ ok: boolean }>(`/node-harnesses/${encodeURIComponent(node)}/${encodeURIComponent(harness)}/state`, body),
  nodeDispatch: (id: string) =>
    get<NodeDispatchEligibilityView>(`/nodes/${encodeURIComponent(id)}/dispatch`),
  setNodeBotBinding: (id: string, botId: string, body: SetNodeBotBinding) =>
    put<NodeDispatchEligibilityView>(`/nodes/${encodeURIComponent(id)}/bots/${encodeURIComponent(botId)}`, body),
  nodeMaintenanceLog: (nodeId?: string, limit = 50) => {
    const q = new URLSearchParams()
    if (nodeId) q.set("node_id", nodeId)
    if (limit > 0) q.set("limit", String(limit))
    const qs = q.toString()
    return get<NodeMaintenanceLogResponse>("/nodes/maintenance-log" + (qs ? `?${qs}` : ""))
  },
  createPairing: () => post<RPairing>("/nodes/pairings"),
  vitals: () => get<import("./gen/VitalsResponse").VitalsResponse>("/vitals"),
  nodeTags: () => get<{ tags: Record<string, string[]> }>("/node-tags"),
  setNodeTags: (node: string, tags: string[]) => put<{ tags: string[] }>(`/node-tags/${encodeURIComponent(node)}`, { tags }),
  nodesTailcat: () => get<RTailcat>("/nodes/tailcat"),
  setNodesTailcat: (enabled: boolean) => put<RTailcat>("/nodes/tailcat", { enabled }),
  createInstall: () => post<RInstall>("/nodes/installs"),
  /** the caller's installs, newest first */
  installs: () => get<{ installs: RInstall[] }>("/nodes/installs"),
  install: (id: string) => get<RInstall>(`/nodes/installs/${encodeURIComponent(id)}`),
  runInstall: (id: string, address: string) => post<RInstall>(`/nodes/installs/${encodeURIComponent(id)}/run`, { address }),
  cancelInstall: (id: string) => del<{ ok: boolean }>(`/nodes/installs/${encodeURIComponent(id)}`),
  confirmNode: (id: string) => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/confirm`),
  /* the owner's Node actions: stop or resume taking new work (running sessions carry on), rename, unpair */
  pauseNode: (id: string) => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/pause`),
  resumeNode: (id: string) => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/resume`),
  renameNode: (id: string, name: string) => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/rename`, { name }),
  revokeNode: (id: string) => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/revoke`),
  /** asks the Node to remove itself from its machine (stop, uninstall its service, delete its home), then unpairs it;
   *  refused with `offline`, `manual` (it cannot) or `busy` */
  removeNode: (id: string) => post<{ operation: string }>(`/nodes/${encodeURIComponent(id)}/remove`),
  recheckNodeFileAccess: (id: string) => post<FileAccessReport>(`/nodes/${encodeURIComponent(id)}/file-access`),
  requestNodePolicyChange: (id: string, change: NodePolicyChange) =>
    post<{ policy: NodePolicyState }>(`/nodes/${encodeURIComponent(id)}/policy-requests`, { change }),
  cancelNodePolicyRequest: (id: string, requestId: string) =>
    del<{ policy: NodePolicyState }>(`/nodes/${encodeURIComponent(id)}/policy-requests/${encodeURIComponent(requestId)}`),
  nodeLimit: (id: string, max_sessions: number) => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/limit`, { max_sessions }),
  nodeOwnerContext: (id: string, owner_context: "inherit" | "on" | "off") => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/context`, { owner_context }),
  nodeUpgradePolicy: (id: string, policy: RUpgradePolicy | "") => post<{ ok: boolean }>(`/nodes/${encodeURIComponent(id)}/upgrade_policy`, { policy }),
  upgradeNode: (id: string, force = false) => post<{ operation: string }>(`/nodes/${encodeURIComponent(id)}/upgrade`, { force }),
  /** cancels an active pre-switch Node upgrade, marks it `abandoned`, and preserves any partial download */
  cancelNodeUpgrade: (id: string) => post<{ operation: string }>(`/nodes/${encodeURIComponent(id)}/upgrade/cancel`, {}),
  /** sets or clears (`null`) the Hub-enforced download rate limit for a paired Node in bytes/sec */
  setNodeUpgradeRateLimit: (id: string, bytes_per_sec: number | null) =>
    put<{ bytes_per_sec: number | null }>(`/nodes/${encodeURIComponent(id)}/upgrade/rate-limit`, { bytes_per_sec }),
  /** the Node's upgrade under way stops waiting for its running sessions and switches now; never starts one */
  switchNodeUpgrade: (id: string) => post<{ operation: string }>(`/nodes/${encodeURIComponent(id)}/upgrade/switch`, {}),
  /** `drain_secs`: how long an upgrade waits for running turns; `health_secs`: how long the new release has to link before the Node goes back */
  nodeUpgradeDefault: () => get<RUpgradeDefault>("/nodes/upgrade-default"),
  setNodeUpgradeDefault: (policy: RUpgradePolicy) => put<{ policy: RUpgradePolicy }>("/nodes/upgrade-default", { policy }),
  /** the Hub's default for whether a Node owner's sessions load the owner's personal agent config there (a Node may choose for itself) */
  nodeContextDefault: () => get<{ owner_context: "on" | "off" }>("/node-context"),
  setNodeContextDefault: (owner_context: "on" | "off") => put<{ owner_context: "on" | "off" }>("/node-context", { owner_context }),
  /* the raw bytes as the body; the Hub decides the type from the content */
  upload: async (f: Blob, name: string): Promise<RFile> => {
    const r = await fetch(hubUrl("/api/files?name=" + encodeURIComponent(name)), { method: "POST", body: f, headers: wsHeaders({ "content-type": "application/octet-stream" }), credentials: "include" })
    if (r.status === 401) { const j = await r.json().catch(() => ({})); throw new Unauthenticated(j.login ?? null, j.token === true) }
    const j = await r.json().catch(() => ({})); if (!r.ok) throw new Error(j.error ?? t("shell:http.uploadFailed", { status: r.status })); return j as RFile
  },
  /* a browser session and a token-signed client alike */
  logout: () => Promise.all([fetch(hubUrl("/auth/logout"), { method: "POST", credentials: "include" }), fetch(hubUrl("/auth/client/logout"), { method: "POST", credentials: "include" })]),
  /** signs this page in with a user's name and an access token; the Hub keeps the client's credential in an HttpOnly cookie */
  tokenSignIn: async (user: string, token: string, version: string): Promise<void> => {
    const r = await fetch(hubUrl("/auth/token"), { method: "POST", headers: { "content-type": "application/json", "accept-language": lang() }, credentials: "include",
      body: JSON.stringify({ user, token, cookie: true, client: clientInfo(version) }) })
    if (!r.ok) { const j = await r.json().catch(() => ({})); throw new Error(j.error ?? t("shell:http.failed", { status: r.status })) }
    await signedIn(hubBase())
  },
}
/** the live stream; `cursor` is the watermark of the state on screen, `onOpen(resumed)` is false when the Hub could not
 * be asked to resume (no cursor yet): then everything on screen has to be refetched */
export function stream(on: (e: HubEvent) => void, onOpen: (resumed: boolean) => void, cursor: () => string | null = () => null, onDown?: () => void) {
  const s = resumableStream({
    url: (after) => withWs(`/api/stream?lang=${encodeURIComponent(lang())}${after ? "&after=" + encodeURIComponent(after) : ""}`), // the workspace and language at each (re)connect
    source: (url) => new EventSource(url, { withCredentials: true }),
    on: (data) => { try { on(JSON.parse(data)) } catch {} },
    onOpen, cursor, onDown, onReconnect: recordSseReconnect,
    setTimeout: (f, ms) => setTimeout(f, ms), clearTimeout: (x) => clearTimeout(x as ReturnType<typeof setTimeout>), now: Date.now,
    win: window, doc: document,
  })
  return s.close
}
