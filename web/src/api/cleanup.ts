/** Channel cleanup plans and confirmed purge commands. */
import { modReq } from "@/api"
import { lazy } from "@/api/accounts"
import { t } from "@/i18n"

export type CleanupLevel = "text" | "all"
/** a live identity (`connection_id`) or one already disconnected (`account_id`) */
export type CleanupTarget = { connection_id: string } | { account_id: string }
export type CleanupKept = { kind: "space" | "message" | "contact" | string; id: string; name: string; reason: string }
export type CleanupPlan = { level?: CleanupLevel; name: string; spaces: number; messages: number; messages_purged?: number; contacts: number; accounts: number; decisions?: number; decision_ids?: string[]; previews?: CleanupPlan[]; kept: CleanupKept[]; kept_count: number; backup?: string }
export type Leftover = { account_id: string; name: string; system_id: string; spaces: number; messages: number }

/** Client deadline for cleanup dry-run previews so a slow database surfaces retry instead of spinning forever. */
export const CLEANUP_PREVIEW_TIMEOUT_MS = 30_000

export const cleanupApi = {
  preview: (t: CleanupTarget, level: CleanupLevel, signal?: AbortSignal) =>
    modReq<CleanupPlan>("POST", "/channels/cleanup/preview", { ...t, level }, signal),
  run: (t: CleanupTarget, level: CleanupLevel, decision_ids: string[] = []) => modReq<CleanupPlan>("POST", "/channels/cleanup", { ...t, level, confirm: true, decision_ids }),
  leftovers: () => modReq<Leftover[]>("GET", "/channels/cleanup/leftovers"),
}

export const LEVEL_TEXT: Record<"keep" | CleanupLevel, [string, string]> = lazy({
  keep: () => [t("api:cleanup.keep"), t("api:cleanup.keepSub")],
  text: () => [t("api:cleanup.text"), t("api:cleanup.textSub")],
  all: () => [t("api:cleanup.all"), t("api:cleanup.allSub")],
})
