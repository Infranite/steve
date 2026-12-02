/* Upstream credential disposition helpers for DisconnectDialog: pure formatting and classification
 * shared between the pre-disconnect warning, post-disconnect follow-up view, and Node contract tests. */
import { t as tr } from "../i18n/index.ts"
import type { RUpstreamRevoke, RUpstreamRevokeStatus, RUsage } from "../api/accounts.ts"

export type LeavingIdentity = { id: string; label: string }

export type UpstreamPreItem = {
  id: string
  label: string
  supportsRevoke: boolean
  note: string
  manualHint?: string
  copyText: string
}

export type DisconnectOutcomeInput = {
  id: string
  label: string
  upstreamRevoke?: RUpstreamRevoke
}

export type UpstreamPostItem = {
  id: string
  label: string
  status: RUpstreamRevokeStatus
  summary: string
  error?: string
  manualHint?: string
  copyText: string
}

export type PostDisconnectSummary = {
  needsFollowUp: boolean
  toast: string
  items: UpstreamPostItem[]
}

function cleanHint(hint?: string): string | undefined {
  const s = hint?.trim()
  return s ? s : undefined
}

/** Summarizes upstream credential behavior shown in the disconnect dialog before confirmation.
 *  Returns `null` when no connection reported `upstream_credential` metadata. */
export function summarizePreDisconnect(
  leaving: readonly LeavingIdentity[],
  usages: readonly (RUsage | undefined)[],
): UpstreamPreItem[] | null {
  const items: UpstreamPreItem[] = []
  for (let i = 0; i < leaving.length; i++) {
    const info = usages[i]?.upstream_credential
    if (!info) continue
    const label = leaving[i].label
    const manualHint = cleanHint(info.manual_hint)
    if (info.supports_revoke) {
      items.push({
        id: leaving[i].id,
        label,
        supportsRevoke: true,
        note: tr("integrations:cleanup.upstreamWillRevoke"),
        manualHint,
        copyText: manualHint ?? "",
      })
    } else {
      items.push({
        id: leaving[i].id,
        label,
        supportsRevoke: false,
        note: manualHint
          ? tr("integrations:cleanup.upstreamManualWithHint")
          : tr("integrations:cleanup.upstreamManual"),
        manualHint,
        copyText: manualHint ?? tr("integrations:cleanup.upstreamManualCopyFallback", { label }),
      })
    }
  }
  return items.length > 0 ? items : null
}

/** Classifies upstream revocation results returned by `DELETE /connections/:id` and selects
 *  whether to hold the dialog open with copyable manual instructions. */
export function summarizePostDisconnect(
  results: readonly DisconnectOutcomeInput[],
  cleaned: boolean,
): PostDisconnectSummary {
  const items: UpstreamPostItem[] = []
  let hasFailed = false
  let hasUnsupported = false
  let hasRevoked = false

  for (const r of results) {
    const rev = r.upstreamRevoke
    if (!rev || rev.status === "skipped") continue
    const manualHint = cleanHint(rev.manual_hint)
    const error = cleanHint(rev.error)
    if (rev.status === "revoked") {
      hasRevoked = true
      items.push({
        id: r.id,
        label: r.label,
        status: "revoked",
        summary: tr("integrations:cleanup.upstreamResultRevoked"),
        copyText: "",
      })
    } else if (rev.status === "failed") {
      hasFailed = true
      items.push({
        id: r.id,
        label: r.label,
        status: "failed",
        summary: tr("integrations:cleanup.upstreamResultFailed"),
        error,
        manualHint,
        copyText: manualHint ?? tr("integrations:cleanup.upstreamManualCopyFallback", { label: r.label }),
      })
    } else {
      hasUnsupported = true
      items.push({
        id: r.id,
        label: r.label,
        status: "unsupported",
        summary: manualHint
          ? tr("integrations:cleanup.upstreamResultUnsupportedHint")
          : tr("integrations:cleanup.upstreamResultUnsupported"),
        manualHint,
        copyText: manualHint ?? tr("integrations:cleanup.upstreamManualCopyFallback", { label: r.label }),
      })
    }
  }

  if (hasFailed || hasUnsupported) {
    return {
      needsFollowUp: true,
      toast: hasFailed
        ? tr("integrations:cleanup.disconnectedRevokeFailed")
        : tr("integrations:cleanup.disconnectedManualRevoke"),
      items,
    }
  }

  if (hasRevoked) {
    return {
      needsFollowUp: false,
      toast: cleaned
        ? tr("integrations:cleanup.disconnectedCleanedRevoked")
        : tr("integrations:cleanup.disconnectedRevoked"),
      items,
    }
  }

  return {
    needsFollowUp: false,
    toast: cleaned
      ? tr("integrations:cleanup.disconnectedCleaned")
      : tr("integrations:cleanup.disconnected"),
    items: [],
  }
}
