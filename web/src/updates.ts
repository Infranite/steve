import type { SnapshotId } from "./gen"
import { hubUrl } from "@/hub"
import { modReq } from "@/api"
import type { CapabilityReasonCode, Health, Install } from "@/upgrade-guide"
import { t } from "@/i18n"

/** Release builds are named `YYYYMMDD-HHMMSS-<commit>`; anything else (dev, a hand-set STEVE_VERSION) is shown as is. */
export function readableVersion(v: string): { when?: string; commit?: string; raw: string } {
  const m = /^(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})\d{2}-([0-9a-f]{6,40})(.*)$/i.exec(v)
  return m ? { when: `${m[1]}-${m[2]}-${m[3]} ${m[4]}:${m[5]}`, commit: m[6].slice(0, 8) + m[7], raw: v } : { raw: v }
}

/** A version short enough for one line (the sidebar, ST-21): a release build by its commit, anything else as is. */
export function shortVersion(v: string): string {
  return readableVersion(v).commit ?? v
}

export type UpdatePhase = "awaiting_approval" | "staging" | "ready" | "draining" | "stopping" | "backing_up" | "restarting" | "verifying" | "committed" | "succeeded" | "rolling_back" | "rolled_back_pending_health" | "rolled_back" | "failed"
export type UpdateErrorCode = "committed_startup_failed" | "database_recovery_required" | "rollback_failed"
export type UpdateCheckStatus = "available" | "up_to_date" | "ahead" | "unknown_current" | "no_release" | "unsupported_platform" | "unavailable" | "error"
export type UpdateCheckErrorKind = "upstream_server" | "timeout" | "connect" | "rate_limited" | "invalid_manifest" | "invalid_release" | "other"
export type UpdateCheck = { status: UpdateCheckStatus; checked_at: number; version: string | null; release_url: string | null; notes: string | null; error_kind?: UpdateCheckErrorKind | null; error: string | null }
export type UpdateProgress = { step: string; started_at: number; updated_at: number; download?: { received_bytes: number; total_bytes: number }; detail?: string }
export type UpdateDrainRequest = { method: string; route: string; started_at: number; age_ms: number }
export type UpdateDrainBlocker = { kind: "node_turn" | "node_session" | "activity" | "source_release"; reason: string; node_id?: string; item_id?: string | null; session_id?: string; attempt_id?: string | null; state: string; count?: number; requests?: UpdateDrainRequest[]; omitted_requests?: number }
export type UpdateDrain = { maintenance: boolean; ready: boolean; running: Record<string, number>; acp: number; node: number; adapters_stopped: boolean; unknown_mail: number; source_release_busy: boolean; blockers?: UpdateDrainBlocker[] }
export type UpdateOperationSource = "in_app" | "terminal_deploy"
export type UpdateOperation = { id: string; idempotency_key: string; version: string; phase: UpdatePhase; created_at: number; updated_at: number; requested_by: string; approved_by?: string | null; approved_at?: number | null; error: string | null; error_code?: UpdateErrorCode | null; previous: string | null; previous_version?: string | null; target: string | null; source?: UpdateOperationSource; runner?: { kind: string; log?: string | null } | null; backup_snapshot?: SnapshotId | null; progress?: UpdateProgress; drain?: UpdateDrain }
/** The verified pre-upgrade snapshot and its repository. */
export type UpdateBackup = { snapshot_id: SnapshotId | null; dir: string }
export type UpdateState = { repository: string; current: { hub: string; web: string }; capability: { managed: boolean; can_execute: boolean; reason: string; reason_code?: CapabilityReasonCode | null; owner?: boolean }; check: UpdateCheck | null; operation: UpdateOperation | null; history?: UpdateOperation[]; install?: Install; backup?: UpdateBackup | null }
export const updates = {
  status: () => modReq<UpdateState>("GET", "/updates", undefined, AbortSignal.timeout(8000)),
  check: () => modReq<UpdateCheck>("POST", "/updates/check", {}, AbortSignal.timeout(30_000)),
  execute: (version: string, idempotency_key: string) => modReq<UpdateOperation>("POST", "/updates", { version, idempotency_key }, AbortSignal.timeout(30_000)),
  reject: (id: string) => modReq<UpdateOperation>("POST", `/updates/${encodeURIComponent(id)}/reject`, {}, AbortSignal.timeout(30_000)),
  approve: (id: string) => modReq<UpdateOperation>("POST", `/updates/${encodeURIComponent(id)}/approve`, {}, AbortSignal.timeout(30_000)),
  /** The public liveness answer, read directly: it is what a release script waits for after a restart. */
  health: async (): Promise<Health> => {
    const r = await fetch(hubUrl("/healthz"), { cache: "no-store", credentials: "include", signal: AbortSignal.timeout(5000) })
    if (!r.ok) throw new Error(`healthz ${r.status}`)
    return r.json()
  },
}
export { CHECK_RATE_LIMITED_STALE_MS, CHECK_STALE_MS, CHECK_TRANSIENT_STALE_MS, checkStale, committedFailure, operationTitle, restoredVersion, showUpgradeDrain, summarizeDrainRequests, type DrainRequestGroup } from "@/upgrade-guide"
export const updateActive = (op: UpdateOperation | null) => !!op && !["succeeded", "rolled_back", "failed"].includes(op.phase)
// A retry, another tab, or a reload must refer to the same intended version upgrade.
export const updateKey = (repository: string, version: string, retryOf?: string) => `web-upgrade:${repository}:${version}${retryOf ? `:retry:${retryOf}` : ""}`
export const sameReleaseVersion = (left: string, right: string) => left.replace(/^v/, "") === right.replace(/^v/, "")
export const repairKey = (state: UpdateState, version: string) => `${updateKey(state.repository, version)}:align:${state.current.hub}:${state.current.web}:${state.operation?.id ?? "initial"}`
const PHASES: readonly UpdatePhase[] = ["awaiting_approval", "staging", "ready", "draining", "stopping", "backing_up", "restarting", "verifying", "committed", "succeeded", "rolling_back", "rolled_back_pending_health", "rolled_back", "failed"]
/** what each phase reads as, in the current UI language: every lookup translates, so a language switch shows at once */
export const updatePhaseLabel = Object.defineProperties({} as Record<UpdatePhase, string>,
  Object.fromEntries(PHASES.map((p) => [p, { enumerable: true, get: () => t(`misc:update.phase.${p}`) }])))
