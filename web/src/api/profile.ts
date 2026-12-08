/* Typed API client for the owner's derived, strictly private profile (#1208). */
import { modReq } from "@/api"
import type {
  CreateProfileLineRequest,
  DayWindow,
  LangShare,
  PatchProfileFieldsRequest,
  PatchProfileLineRequest,
  PrivateProfileView,
  ProfileArtifactRef,
  ProfileDataSourceView,
  ProfileDeptChainField,
  ProfileEvidenceItem,
  ProfileFactOrigin,
  ProfileFieldClass,
  ProfileFocusItem,
  ProfileLanguagesView,
  ProfileLineSection,
  ProfileLocationField,
  ProfileOnlineHoursStatus,
  ProfileOnlineHoursView,
  ProfileRecentResultItem,
  ProfileRecentResultsView,
  ProfileRevisionItem,
  ProfileSourceKind,
  ProfileSynthesisRefreshStatus,
  ProfileSynthesizedLine,
  ProfileTextField,
  ProfileTimezoneField,
  ProfileWorkLocation,
  RefreshProfileRequest,
  RefreshProfileResponse,
  UpdateProfileSourceExclusionRequest,
  WeeklyWindows,
} from "@/gen"

export type {
  CreateProfileLineRequest,
  DayWindow,
  LangShare,
  PatchProfileFieldsRequest,
  PatchProfileLineRequest,
  PrivateProfileView,
  ProfileArtifactRef,
  ProfileDataSourceView,
  ProfileDeptChainField,
  ProfileEvidenceItem,
  ProfileFactOrigin,
  ProfileFieldClass,
  ProfileFocusItem,
  ProfileLanguagesView,
  ProfileLineSection,
  ProfileLocationField,
  ProfileOnlineHoursStatus,
  ProfileOnlineHoursView,
  ProfileRecentResultItem,
  ProfileRecentResultsView,
  ProfileRevisionItem,
  ProfileSourceKind,
  ProfileSynthesisRefreshStatus,
  ProfileSynthesizedLine,
  ProfileTextField,
  ProfileTimezoneField,
  ProfileWorkLocation,
  RefreshProfileRequest,
  RefreshProfileResponse,
  UpdateProfileSourceExclusionRequest,
  WeeklyWindows,
}

/** Partial patch payloads accepted by `/api/me/profile/fields` and `/lines/:id` (`#[serde(default, deny_unknown_fields)]`). */
export type ProfileFieldsPatch = Partial<PatchProfileFieldsRequest>
export type ProfileLinePatch = Partial<PatchProfileLineRequest>

export const profileApi = {
  get: () => modReq<PrivateProfileView>("GET", "/me/profile"),
  patchFields: (body: ProfileFieldsPatch) => modReq<PrivateProfileView>("PATCH", "/me/profile/fields", body),
  createLine: (body: CreateProfileLineRequest) => modReq<PrivateProfileView>("POST", "/me/profile/lines", body),
  patchLine: (entryId: string, body: ProfileLinePatch) =>
    modReq<PrivateProfileView>("PATCH", `/me/profile/lines/${encodeURIComponent(entryId)}`, body),
  deleteLine: (entryId: string) =>
    modReq<PrivateProfileView>("DELETE", `/me/profile/lines/${encodeURIComponent(entryId)}`),
  applyProposal: (revisionId: string) =>
    modReq<PrivateProfileView>("POST", `/me/profile/proposals/${encodeURIComponent(revisionId)}/apply`, {}),
  dismissProposal: (revisionId: string) =>
    modReq<PrivateProfileView>("POST", `/me/profile/proposals/${encodeURIComponent(revisionId)}/dismiss`, {}),
  revertRevision: (revisionId: string) =>
    modReq<PrivateProfileView>("POST", `/me/profile/revisions/${encodeURIComponent(revisionId)}/revert`, {}),
  putSources: (body: UpdateProfileSourceExclusionRequest) =>
    modReq<PrivateProfileView>("PUT", "/me/profile/sources", body),
  refresh: (body: RefreshProfileRequest) => modReq<RefreshProfileResponse>("POST", "/me/profile/refresh", body),
}
