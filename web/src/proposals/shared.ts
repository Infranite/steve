import { feedHref } from "@/api/feed"
import type { useT } from "@/i18n"
import { DAY_MS } from "@/proposals/constants"

export type Translate = ReturnType<typeof useT>

export function safeHref(raw: string | null | undefined): string | null {
  if (!raw) return null
  return feedHref(raw.trim())
}

export function externalLinkProps(href: string): { target?: "_blank"; rel?: "noopener noreferrer" } {
  return /^https?:\/\//i.test(href) ? { target: "_blank", rel: "noopener noreferrer" } : {}
}

export function isOwnerTodoTarget(p: {
  started_mode?: string | null
  started_item_id?: string | null
}): boolean {
  return p.started_mode === "owner_todo" || !!p.started_item_id?.startsWith("td_")
}

export function proposalAgeDays(createdAtMs: number, now = Date.now()): number {
  return Math.max(0, Math.floor((now - createdAtMs) / DAY_MS))
}

export function formatProposalAge(createdAtMs: number, t: Translate, now = Date.now()): string {
  const days = proposalAgeDays(createdAtMs, now)
  return days === 0 ? t("proposals:row.ageToday") : t("proposals:row.ageDays", { days })
}

export const sourceLabel = (kind: string, t: Translate): string =>
  t(`proposals:source.${kind}` as never)

export const statusLabel = (status: string, t: Translate): string =>
  t(`proposals:status.${status}` as never)

export const capabilityLabel = (kind: string, t: Translate): string =>
  t(`proposals:capability.${kind}` as never)

export const wakeLabel = (kind: string, t: Translate): string =>
  t(`proposals:wake.${kind}` as never)

export const attentionReasonLabel = (reason: string, t: Translate): string =>
  t(`proposals:attention.reasons.${reason}` as never)

export const auditActionLabel = (action: string, t: Translate): string =>
  t(`proposals:audit.action.${action}` as never)

export const ruleKindLabel = (kind: string, t: Translate): string =>
  t(`proposals:settings.ruleKind.${kind}` as never)

export const quietStatusLabel = (status: string, t: Translate): string =>
  t(`proposals:parent.statusQuiet.${status}` as never)

export function isWorkspaceOwnerRef(
  partyId: string | null | undefined,
  partyName: string | null | undefined,
  meId: string | null | undefined,
  meName: string | null | undefined,
): boolean {
  if (partyId && (partyId === "me" || (meId && partyId === meId))) return true
  const trimmed = partyName?.trim()
  if (!trimmed) return false
  if (trimmed === "me") return true
  if (meName && trimmed === meName.trim()) return true
  return false
}
