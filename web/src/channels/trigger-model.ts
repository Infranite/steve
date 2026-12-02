/* Shared trigger-prefix and channel-setting rules (kept in lockstep with
 * hub-rs/crates/steve-channels/src/channel_accounts.rs). Zero runtime imports so
 * Node unit tests can import this directly. */

/** Trigger word syntax enforced by Hub (`trigger_word_ok`): `/` + 1..=20 ASCII letters, digits, or `_`. */
export const TRIGGER_WORD_RE = /^\/[A-Za-z0-9_]{1,20}$/

/** Maximum trigger prefixes per account (matches Hub `trigger.words.len() <= 10`). */
export const MAX_TRIGGER_WORDS = 10

/** Maximum ignored automation prefixes per account (matches Hub `trigger.ignore_prefixes.len() <= 20`). */
export const MAX_IGNORE_PREFIXES = 20

/** Maximum length of one ignored automation prefix in characters (matches Hub `1..=100`). */
export const MAX_IGNORE_PREFIX_LEN = 100

/** Maximum chosen-space pills rendered inline before collapsing into a `+N` badge. */
export const TRIGGER_SCOPE_PREVIEW_MAX = 6

/** Undo-window presets offered in channel settings (seconds; Hub accepts 0..=60). */
export const SEND_DELAY_OPTIONS_S = [0, 3, 5, 10, 20, 30, 60] as const

export type TriggerWordResult =
  | { ok: true; word: string }
  | { ok: false; reason: "empty" | "invalid" | "duplicate" | "limit" }

/** Normalizes user input (auto-prepending `/`) and validates against Hub rules and existing words. */
export function prepareTriggerWordAdd(raw: string, existing: readonly string[]): TriggerWordResult {
  const trimmed = raw.trim()
  if (!trimmed) return { ok: false, reason: "empty" }
  const word = trimmed.startsWith("/") ? trimmed : "/" + trimmed
  if (!TRIGGER_WORD_RE.test(word)) return { ok: false, reason: "invalid" }
  if (existing.includes(word)) return { ok: false, reason: "duplicate" }
  if (existing.length >= MAX_TRIGGER_WORDS) return { ok: false, reason: "limit" }
  return { ok: true, word }
}

/** Classifies `trigger.who` into UI choices (`me`, `anyone`, or API-configured `some`). */
export function triggerWhoKind(who: readonly string[] | undefined): "me" | "anyone" | "some" {
  if (!who?.length || (who.length === 1 && who[0] === "me")) return "me"
  if (who.includes("*")) return "anyone"
  return "some"
}

/** Classifies `trigger.where` into UI choices (`all`, `dms`, or `some`). */
export function triggerScopeKind(where: readonly string[], everywhere: string, allDms: string): "all" | "dms" | "some" {
  if (!where.length || where.includes(everywhere)) return "all"
  if (where.length === 1 && where[0] === allDms) return "dms"
  return "some"
}
