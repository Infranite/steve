/* Workspace permission policy, Layer 2 delegated approval, and per-session effective permission state. */
import { modReq } from "@/api"
import type {
  ApprovalMode,
  DelegatedApprovalCategories,
  DelegatedApprovalCategory,
  DelegatedApprovalOutcome,
  DelegatedApprovalView,
  PermissionPolicyView,
  PreauthorizedActionClass,
  RoutinePreauthorizations,
  SessionPermissionView,
} from "@/gen"

export type {
  ApprovalMode,
  DelegatedApprovalCategories,
  DelegatedApprovalCategory,
  DelegatedApprovalOutcome,
  DelegatedApprovalView,
  PermissionPolicyView,
  PreauthorizedActionClass,
  RoutinePreauthorizations,
  SessionPermissionView,
}

export const approvalApi = {
  getPolicy: (signal?: AbortSignal) => modReq<PermissionPolicyView>("GET", "/permission-policy", undefined, signal),
  setPolicy: (mode: ApprovalMode, revision: number, confirmed = false) =>
    modReq<PermissionPolicyView>("PUT", "/permission-policy", { mode, revision, ...(confirmed ? { confirmed: true } : {}) }),
  setPreauthorized: (preauthorized: RoutinePreauthorizations, revision: number) =>
    modReq<PermissionPolicyView>("PUT", "/permission-policy", { preauthorized, revision }),
  getDelegated: (signal?: AbortSignal) =>
    modReq<DelegatedApprovalView>("GET", "/permission-policy/delegated", undefined, signal),
  setDelegated: (body: {
    revision: number
    enabled: boolean
    min_confidence_pct: number
    categories: DelegatedApprovalCategories
  }) => modReq<DelegatedApprovalView>("PUT", "/permission-policy/delegated", body),
  resetDelegatedBreaker: () =>
    modReq<DelegatedApprovalView>("POST", "/permission-policy/delegated/reset-breaker"),
  sessionMode: (id: string, signal?: AbortSignal) =>
    modReq<SessionPermissionView>("GET", `/permission-policy/sessions/${encodeURIComponent(id)}`, undefined, signal),
}
