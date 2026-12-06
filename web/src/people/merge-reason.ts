import type { MergeProposalReason } from "../api/people.ts"
import { t } from "../i18n/index.ts"

/** Parses a JSON-encoded [`MergeProposalReason`] stored in `draft` or `reason`, returning
 *  `undefined` for legacy plain strings or malformed payloads. */
export function parseMergeProposalReason(raw: string | undefined | null): MergeProposalReason | undefined {
  if (!raw || !raw.trimStart().startsWith("{")) return undefined
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    return undefined
  }
  if (!parsed || typeof parsed !== "object") return undefined
  const record = parsed as Record<string, unknown>
  if (record.code === "verified_self_handle" && typeof record.handle === "string") {
    return { code: "verified_self_handle", handle: record.handle }
  }
  if (record.code === "external_handle_match" && typeof record.name === "string") {
    return { code: "external_handle_match", name: record.name }
  }
  return undefined
}

/** Formats a merge proposal reason from typed `detail` or encoded `reason` through `i18n`, falling
 *  back only for pre-existing plain-text reasons. */
export function formatMergeProposalReason(
  reason: string | undefined | null,
  detail?: MergeProposalReason | null,
): string {
  const parsed = detail ?? parseMergeProposalReason(reason)
  if (!parsed) return reason ?? ""
  switch (parsed.code) {
    case "verified_self_handle":
      return t("people:mergeReason.verifiedSelfHandle", { handle: parsed.handle })
    case "external_handle_match":
      return t("people:mergeReason.externalHandleMatch", { name: parsed.name })
  }
}
