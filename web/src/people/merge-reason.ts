import type { MergeProposalReason } from "../gen/MergeProposalReason.ts"
import { t } from "../i18n/index.ts"

/** Exhaustively localizes a structured [`MergeProposalReason`] at the UI edge. */
export function formatMergeProposalReason(reason: MergeProposalReason): string {
  switch (reason.code) {
    case "verified_self_handle":
      return t("people:mergeReason.verifiedSelfHandle", { handle: reason.handle })
    case "external_handle_match":
      return t("people:mergeReason.externalHandleMatch", { name: reason.name })
    case "same_name_same_org":
      return t("people:mergeReason.sameNameSameOrg", {
        displayName: reason.display_name,
        orgName: reason.org_name,
        contactName: reason.contact_name,
      })
    case "signature_same_org":
      return t("people:mergeReason.signatureSameOrg", {
        displayName: reason.display_name,
        signatureOrg: reason.signature_org,
        contactName: reason.contact_name,
      })
    case "me_email":
      return t("people:mergeReason.meEmail", {
        email: reason.email,
        meName: reason.me_name,
      })
    case "me_name_and_domain":
      return t("people:mergeReason.meNameAndDomain", {
        name: reason.name,
        domain: reason.domain,
        meName: reason.me_name,
      })
  }
}
