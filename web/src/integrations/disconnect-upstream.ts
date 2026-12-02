/* Upstream credential disposition helpers for DisconnectDialog: batch retry tracking and quiet
 * post-disconnect toast formatting (no manual-revocation popups; failed/unsupported revocation is
 * recorded in Hub audit and metrics only). */
import { t as tr } from "../i18n/index.ts"
import type { RUpstreamRevoke } from "../api/accounts.ts"

export type LeavingIdentity = { id: string; label: string }

export type DisconnectOutcomeInput = {
  id: string
  label: string
  upstreamRevoke?: RUpstreamRevoke
}

export type DisconnectProgress = {
  cleanedIds: Set<string>
  completed: Map<string, DisconnectOutcomeInput>
}

export function createDisconnectProgress(): DisconnectProgress {
  return { cleanedIds: new Set(), completed: new Map() }
}

export function completedOutcomes(
  leaving: readonly LeavingIdentity[],
  progress: DisconnectProgress,
): DisconnectOutcomeInput[] {
  return [...leaving]
    .reverse()
    .map((item) => progress.completed.get(item.id))
    .filter((x): x is DisconnectOutcomeInput => Boolean(x))
}

/** Runs optional history cleanup followed by sequential disconnect (`you` before `steve`).
 *  Records completed connection ids in `progress` so retrying after a mid-batch error skips
 *  already-cleaned / already-disconnected ids (no 404s). */
export async function executeDisconnectBatch(
  leaving: readonly LeavingIdentity[],
  progress: DisconnectProgress,
  opts: {
    runCleanup?: (connectionId: string, index: number) => Promise<void>
    disconnect: (connectionId: string) => Promise<{ upstream_revoke?: RUpstreamRevoke } | void>
  },
): Promise<DisconnectOutcomeInput[]> {
  if (opts.runCleanup) {
    for (let i = 0; i < leaving.length; i++) {
      const id = leaving[i].id
      if (progress.cleanedIds.has(id)) continue
      await opts.runCleanup(id, i)
      progress.cleanedIds.add(id)
    }
  }
  for (const item of [...leaving].reverse()) {
    if (progress.completed.has(item.id)) continue
    const res = await opts.disconnect(item.id)
    progress.completed.set(item.id, {
      id: item.id,
      label: item.label,
      upstreamRevoke: res?.upstream_revoke,
    })
  }
  return completedOutcomes(leaving, progress)
}

/** Picks the quiet post-disconnect toast. Failed or unsupported upstream revocation never opens a
 *  follow-up popup or interrupts the user—it is recorded in Hub audit and metrics only. */
export function summarizeDisconnectToast(
  results: readonly DisconnectOutcomeInput[],
  cleaned: boolean,
): string {
  const attempted = results
    .map((r) => r.upstreamRevoke)
    .filter((rev): rev is RUpstreamRevoke => Boolean(rev) && rev!.status !== "skipped")
  if (attempted.length > 0 && attempted.every((rev) => rev.status === "revoked")) {
    return cleaned
      ? tr("integrations:cleanup.disconnectedCleanedRevoked")
      : tr("integrations:cleanup.disconnectedRevoked")
  }
  return cleaned
    ? tr("integrations:cleanup.disconnectedCleaned")
    : tr("integrations:cleanup.disconnected")
}
