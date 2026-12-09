import { modReq as req, qs } from "@/api"
import type {
  BatchAssignProjectRequest,
  BatchCleanupAction,
  BatchCleanupProposalsRequest,
  ChooseProposalOptionRequest,
  CreateProposalFilterRuleRequest,
  CreateProposalRequest,
  DismissProposalRequest,
  IngestProposalResponse,
  ItemProposalsResponse,
  MergeProposalRequest,
  ProposalAuditView,
  ProposalDetailResponse,
  ProposalFilterRuleView,
  ProposalListResponse,
  ProposalSettingsView,
  ProposalView,
  ProposalWeeklyDigestView,
  ReturnProposalRequest,
  SnoozeProposalRequest,
  StartProposalRequest,
  StartProposalsResponse,
  SynthesizeProposalsRequest,
  UpdateProposalRequest,
  UpdateProposalSettingsRequest,
} from "@/gen"

export type {
  BatchAssignProjectRequest,
  BatchCleanupAction,
  BatchCleanupProposalsRequest,
  CreateProposalFilterRuleRequest,
  CreateProposalRequest,
  IngestProposalResponse,
  ItemProposalsResponse,
  ProposalAuditView,
  ProposalDetailResponse,
  ProposalFilterRuleView,
  ProposalListResponse,
  ProposalSettingsView,
  ProposalView,
  ProposalWeeklyDigestView,
  StartProposalRequest,
  StartProposalsResponse,
  SynthesizeProposalsRequest,
  UpdateProposalRequest,
  UpdateProposalSettingsRequest,
}

export type CreateProposalPayload = { title: string } & Partial<CreateProposalRequest>
export type UpdateProposalPayload = Partial<UpdateProposalRequest>
export type StartProposalPayload = Partial<StartProposalRequest>
export type SynthesizeProposalsPayload = { proposal_ids: string[]; title: string } & Partial<SynthesizeProposalsRequest>
export type ReturnProposalPayload = { reason: string } & Partial<ReturnProposalRequest>
export type SnoozeProposalPayload = Partial<SnoozeProposalRequest>
export type UpdateProposalSettingsPayload =
  Pick<UpdateProposalSettingsRequest, "weekly_cap_mode" | "weekly_cap_limit" | "weekly_digest_enabled">
  & Partial<UpdateProposalSettingsRequest>
export type BatchCleanupProposalsPayload = {
  actions: Array<Pick<BatchCleanupAction, "proposal_id" | "action"> & Partial<BatchCleanupAction>>
}

export const proposalsApi = {
  list: (q?: string, signal?: AbortSignal) =>
    req<ProposalListResponse>("GET", `/proposals${qs({ q: q?.trim() || undefined })}`, undefined, signal),
  ingest: (body: CreateProposalPayload) =>
    req<IngestProposalResponse>("POST", "/proposals", body),
  searchRecords: (q: string, limit?: number, signal?: AbortSignal) =>
    req<{ kind: "records"; proposals: ProposalView[] }>(
      "GET",
      `/proposals/search${qs({ q, limit })}`,
      undefined,
      signal,
    ),
  detail: (id: string, signal?: AbortSignal) =>
    req<ProposalDetailResponse>("GET", `/proposals/${encodeURIComponent(id)}`, undefined, signal),
  patch: (id: string, body: UpdateProposalPayload) =>
    req<ProposalView>("PATCH", `/proposals/${encodeURIComponent(id)}`, body),
  chooseOption: (id: string, body: ChooseProposalOptionRequest) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/option`, body),
  start: (id: string, body: StartProposalPayload = {}) =>
    req<StartProposalsResponse>("POST", `/proposals/${encodeURIComponent(id)}/start`, body),
  synthesize: (body: SynthesizeProposalsPayload) =>
    req<StartProposalsResponse>("POST", "/proposals/synthesize", body),
  returnFromParent: (id: string, body: ReturnProposalPayload) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/return`, body),
  dismiss: (id: string, body: DismissProposalRequest) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/dismiss`, body),
  restore: (id: string) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/restore`, {}),
  pullObserving: (id: string) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/pull`, {}),
  snooze: (id: string, body: SnoozeProposalPayload = {}) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/snooze`, body),
  merge: (id: string, body: MergeProposalRequest) =>
    req<ProposalView>("POST", `/proposals/${encodeURIComponent(id)}/merge`, body),
  batchAssignProject: (body: BatchAssignProjectRequest) =>
    req<{ updated: number }>("POST", "/proposals/batch-assign-project", body),
  batchCleanup: (body: BatchCleanupProposalsPayload) =>
    req<{ processed: number; started_items: string[] }>("POST", "/proposals/batch-cleanup", body),
  settingsGet: (signal?: AbortSignal) =>
    req<ProposalSettingsView>("GET", "/proposals/settings", undefined, signal),
  settingsUpdate: (body: UpdateProposalSettingsPayload) =>
    req<ProposalSettingsView>("PUT", "/proposals/settings", body),
  auditList: (limit?: number, signal?: AbortSignal) =>
    req<{ logs: ProposalAuditView[] }>("GET", `/proposals/audit${qs({ limit })}`, undefined, signal),
  auditUndo: (id: string) =>
    req<ProposalAuditView>("POST", `/proposals/audit/${encodeURIComponent(id)}/undo`, {}),
  filterRules: (signal?: AbortSignal) =>
    req<{ rules: ProposalFilterRuleView[] }>("GET", "/proposals/filter-rules", undefined, signal),
  addFilterRule: (body: CreateProposalFilterRuleRequest) =>
    req<ProposalFilterRuleView>("POST", "/proposals/filter-rules", body),
  deleteFilterRule: (id: string) =>
    req<{ ok: true }>("DELETE", `/proposals/filter-rules/${encodeURIComponent(id)}`),
  digest: (signal?: AbortSignal) =>
    req<ProposalWeeklyDigestView>("GET", "/proposals/digest", undefined, signal),
  forItem: (itemId: string, signal?: AbortSignal) =>
    req<ItemProposalsResponse>("GET", `/items/${encodeURIComponent(itemId)}/proposals`, undefined, signal),
  parkAnnotations: (itemId: string, ids: string[], title?: string, whyParked?: string) =>
    req<IngestProposalResponse>(
      "POST",
      `/items/${encodeURIComponent(itemId)}/annotations/park`,
      { ids, title, why_parked: whyParked },
    ),
  forParty: (partyId: string, signal?: AbortSignal) =>
    req<{ proposals: ProposalView[] }>(
      "GET",
      `/parties/${encodeURIComponent(partyId)}/proposals`,
      undefined,
      signal,
    ),
}
