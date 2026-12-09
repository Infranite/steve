import type { MergePartyCard } from "../gen/MergePartyCard.ts"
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
    default: {
      const _exhaustive: never = reason
      return _exhaustive
    }
  }
}

export type FormattedMergePartyDetails = {
  orgLine: string
  email: string | null
  handle: string | null
  opaqueSystem: string | null
}

/** Pure formatting of distinguishing contact metadata (`org · dept · title`, email / handle). */
export function formatMergePartyDetails(card: MergePartyCard): FormattedMergePartyDetails {
  const orgLine = [card.org, card.dept, card.title]
    .map((part) => part?.trim())
    .filter((part): part is string => Boolean(part))
    .join(" · ")
  const email = card.email?.trim() || null
  const rawHandle = !card.handle_opaque ? card.handle?.trim() || null : null
  const handle =
    rawHandle && (!email || rawHandle.toLowerCase() !== email.toLowerCase()) ? rawHandle : null
  const opaqueSystem =
    card.handle_opaque && !email && !handle ? card.system_name?.trim() || null : null
  return { orgLine, email, handle, opaqueSystem }
}
