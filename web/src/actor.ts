/* Unified actor identity model: every "who did it" or person/bot/system reference resolves through
 * one source of truth (member -> linked contact party -> display name + avatar + stable color seed). */
import { fileUrl } from "@/api"
import type { AvatarRef, MemberIdentity } from "@/gen"

export type ActorKind = "person" | "bot" | "system" | "org" | "team"

export type Actor = {
  kind: ActorKind
  /** Canonical identity id: party_id for people/orgs/teams, user_id if unlinked, bot_id for bots, "system" for Hub. */
  id?: string | null
  /** Display name (from person contact, bot name, org/team name, or system label). Never a raw login when a person exists. */
  name: string
  /** Optional distinguishing context (title/org, email, or login) used when display names collide in a list. */
  subtitle?: string | null
  /** Person's picture (`file` stored by Hub or external provider `url`). */
  avatar?: AvatarRef | unknown
  /** Stable color seed: defaults to canonical id (party_id / user_id) so same-named people get distinct colors. */
  seed?: string | null
  /** Bot id when kind === "bot" (rendered with the charcoal mascot family). */
  botId?: string | null
  /** Unconfirmed contact styling (dashed muted placeholder). */
  unconfirmed?: boolean
  /** True when this actor is the signed-in user. */
  isMe?: boolean
}

export type ActorResolveContext = {
  me?: MemberIdentity | null
  members?: readonly MemberIdentity[]
  bots?: Record<string, { n: string; main?: boolean; role?: string }>
  names?: Record<string, string>
  fallbackName?: string
  systemName?: string
  delegatedApprovalName?: string
  preauthorizedApprovalName?: string
}

export const MAX_AVATAR_URL_CHARS = 2048
const PARTY_AVATAR_PREFIX = "/api/parties/"
const PARTY_AVATAR_SUFFIX = "/avatar"
const ASCII_SPACE_CODE = 0x20
const ASCII_DEL_CODE = 0x7f
const ASCII_ZERO_CODE = 0x30
const ASCII_NINE_CODE = 0x39
const ASCII_UPPER_A_CODE = 0x41
const ASCII_UPPER_Z_CODE = 0x5a
const ASCII_LOWER_A_CODE = 0x61
const ASCII_LOWER_Z_CODE = 0x7a
const ASCII_DOT_CODE = 0x2e
const ASCII_UNDERSCORE_CODE = 0x5f
const ASCII_HYPHEN_CODE = 0x2d

function hasControlOrSpace(value: string): boolean {
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i)
    if (code <= ASCII_SPACE_CODE || code === ASCII_DEL_CODE) return true
  }
  return false
}

function isSafeAvatarUrlScheme(value: string): boolean {
  const low = value.toLowerCase()
  if (low.startsWith("https://") || low.startsWith("http://") || low.startsWith("data:image/")) {
    return true
  }
  return value.startsWith("/") && !value.startsWith("//")
}

/** Exact mirror of Rust's `steve_channel_api::is_valid_path_segment_id` without regexes. */
export function isValidPathSegmentId(segment: string): boolean {
  if (!segment || segment === "." || segment === "..") return false
  for (let i = 0; i < segment.length; i++) {
    const code = segment.charCodeAt(i)
    const isDigit = code >= ASCII_ZERO_CODE && code <= ASCII_NINE_CODE
    const isUpper = code >= ASCII_UPPER_A_CODE && code <= ASCII_UPPER_Z_CODE
    const isLower = code >= ASCII_LOWER_A_CODE && code <= ASCII_LOWER_Z_CODE
    const isPunct =
      code === ASCII_DOT_CODE || code === ASCII_UNDERSCORE_CODE || code === ASCII_HYPHEN_CODE
    if (!isDigit && !isUpper && !isLower && !isPunct) return false
  }
  return true
}

function isValidPartyAvatarPath(value: string): boolean {
  if (
    value.length > MAX_AVATAR_URL_CHARS ||
    !value.startsWith(PARTY_AVATAR_PREFIX) ||
    !value.endsWith(PARTY_AVATAR_SUFFIX)
  ) {
    return false
  }
  const id = value.slice(PARTY_AVATAR_PREFIX.length, value.length - PARTY_AVATAR_SUFFIX.length)
  return isValidPathSegmentId(id)
}

/** Picture URL for an avatar ref: Hub-uploaded file takes precedence over a provider URL. */
export function avatarSrc(a: unknown): string | undefined {
  if (!a || typeof a !== "object") return undefined
  const ref = a as { file?: unknown; url?: unknown }
  if (typeof ref.file === "string" && ref.file.trim()) return fileUrl(ref.file.trim())
  if (typeof ref.url === "string") {
    const trimmed = ref.url.trim()
    if (!trimmed || hasControlOrSpace(trimmed) || !isSafeAvatarUrlScheme(trimmed)) return undefined
    if (trimmed.startsWith(PARTY_AVATAR_PREFIX) && !isValidPartyAvatarPath(trimmed)) return undefined
    return trimmed
  }
  return undefined
}

/** True only when the contact has a Hub-uploaded picture (`avatar.file`). */
export function hasUploadedAvatar(a: unknown): boolean {
  if (!a || typeof a !== "object") return false
  const f = (a as { file?: unknown }).file
  return typeof f === "string" && f.trim().length > 0
}

/** Stable palette seed: prefers explicit seed, then canonical person/actor id, then display name. */
export function actorSeed(a: Pick<Actor, "seed" | "id" | "name">): string {
  const s = (a.seed ?? a.id ?? a.name ?? "").trim()
  return s || "?"
}

/** Build an Actor from a Hub MemberIdentity (display name & avatar come from the linked person). */
export function memberActor(m: MemberIdentity, isMe = false): Actor {
  const canonicalId = m.party_id || m.user_id
  const subtitle = m.subtitle || m.email || (m.login && m.login !== m.name ? m.login : undefined)
  return {
    kind: "person",
    id: canonicalId,
    seed: m.avatar?.seed || canonicalId || m.name,
    name: m.name || m.login || m.user_id,
    subtitle,
    avatar: m.avatar,
    isMe,
  }
}

/** Build an Actor from a contact/org/team party record. */
export function partyActor(p: {
  id?: string | null
  name: string
  type?: "contact" | "org" | "team"
  contactKind?: string | null
  avatar?: unknown
  subtitle?: string | null
  unconfirmed?: boolean
  isMe?: boolean
}): Actor {
  const kind: ActorKind =
    p.type === "org" ? "org"
    : p.type === "team" ? "team"
    : p.contactKind === "bot" ? "bot"
    : "person"
  const seed = (p.avatar && typeof p.avatar === "object" && typeof (p.avatar as { seed?: unknown }).seed === "string"
    ? (p.avatar as { seed: string }).seed
    : undefined) || p.id || p.name
  return {
    kind,
    id: p.id ?? undefined,
    seed,
    name: p.name,
    subtitle: p.subtitle ?? undefined,
    avatar: kind === "person" ? p.avatar : undefined,
    unconfirmed: p.unconfirmed,
    isMe: p.isMe,
  }
}

/** Resolve any Hub actor identifier (`usr_*`, `"me"`, bot id, `"system"`, `"hub"`) to an Actor. */
export function resolveActor(rawId: string | null | undefined, ctx: ActorResolveContext): Actor {
  const id = (rawId ?? "").trim()
  const systemLabel = ctx.systemName ?? "System"
  if (!id || id === "system" || id === "hub") {
    return { kind: "system", id: "system", name: ctx.fallbackName || systemLabel }
  }
  if (id === "me") {
    if (ctx.me) return memberActor(ctx.me, true)
    return { kind: "person", id: "me", name: ctx.fallbackName || "Me", isMe: true }
  }
  const member = ctx.members?.find((m) => m.user_id === id || (m.party_id != null && m.party_id === id))
  if (member) return memberActor(member, ctx.me?.user_id === member.user_id)
  if (ctx.me && (ctx.me.user_id === id || (ctx.me.party_id != null && ctx.me.party_id === id))) {
    return memberActor(ctx.me, true)
  }
  const bot = ctx.bots?.[id]
  if (bot) {
    return {
      kind: "bot",
      id,
      botId: id,
      name: bot.main ? bot.n : `${bot.n} Bot`,
      subtitle: bot.role || undefined,
    }
  }
  if (id.startsWith("usr_") || id.startsWith("ct_")) {
    return { kind: "person", id, seed: id, name: ctx.names?.[id] || ctx.fallbackName || id }
  }
  if (id === "agent") {
    return { kind: "bot", id: "agent", botId: null, name: "Agent" }
  }
  if (id === "steve:delegated_approval") {
    return {
      kind: "system",
      id,
      seed: id,
      name: ctx.names?.[id] || ctx.delegatedApprovalName || systemLabel,
    }
  }
  if (id === "steve:preauthorized") {
    return {
      kind: "system",
      id,
      seed: id,
      name: ctx.names?.[id] || ctx.preauthorizedApprovalName || systemLabel,
    }
  }
  return { kind: "system", id, name: ctx.names?.[id] || ctx.fallbackName || id }
}

/**
 * When multiple distinct actors in the same list share a display name, compute a concise
 * disambiguator per actor key (`id ?? index`) so every identity remains distinguishable.
 */
export function disambiguateActors(
  actors: readonly { key: string; name: string; subtitle?: string | null; fallbackId?: string | null }[],
): Map<string, string> {
  const byName = new Map<string, { key: string; subtitle?: string | null; fallbackId?: string | null }[]>()
  for (const a of actors) {
    const norm = a.name.trim().toLocaleLowerCase()
    if (!norm) continue
    const list = byName.get(norm) ?? []
    if (!list.some((x) => x.key === a.key)) list.push(a)
    byName.set(norm, list)
  }
  const out = new Map<string, string>()
  for (const group of byName.values()) {
    if (group.length < 2) continue
    const subCounts = new Map<string, number>()
    for (const item of group) {
      const s = item.subtitle?.trim()
      if (s) subCounts.set(s.toLocaleLowerCase(), (subCounts.get(s.toLocaleLowerCase()) ?? 0) + 1)
    }
    for (const item of group) {
      const sub = item.subtitle?.trim()
      const suffix = (item.fallbackId || item.key).slice(-4)
      if (sub && subCounts.get(sub.toLocaleLowerCase()) === 1) {
        out.set(item.key, sub)
      } else if (sub) {
        out.set(item.key, `${sub} · #${suffix}`)
      } else {
        out.set(item.key, `#${suffix}`)
      }
    }
  }
  return out
}

/** Format a display name with an optional disambiguator suffix ("陈明（研发）" / "Alex Chen (Design)"). */
export function formatActorName(name: string, disambiguator?: string | null, format?: (name: string, extra: string) => string): string {
  const extra = disambiguator?.trim()
  if (!extra) return name
  return format ? format(name, extra) : `${name} (${extra})`
}
