/* Pure resolution logic for group, DM, and self-chat avatars so space cards, IM list rows,
 * and IM conversation headers share identical precedence and strict same-origin URL hygiene. */
import { avatarSrc, hasUploadedAvatar } from "@/actor"

export const MAX_SPACE_AVATAR_URL_CHARS = 2048

const SPACE_AVATAR_PREFIX = "/api/spaces/"
const SPACE_AVATAR_SUFFIX = "/avatar"
const PARTY_AVATAR_PREFIX = "/api/parties/"
const PARTY_AVATAR_SUFFIX = "/avatar"

/** Exact mirror of Rust's `steve_channel_api::is_valid_path_segment_id` without regexes. */
function isValidPathSegmentId(segment: string): boolean {
  if (!segment || segment === "." || segment === "..") return false
  for (let i = 0; i < segment.length; i++) {
    const code = segment.charCodeAt(i)
    const isDigit = code >= 0x30 && code <= 0x39
    const isUpper = code >= 0x41 && code <= 0x5a
    const isLower = code >= 0x61 && code <= 0x7a
    const isPunct = code === 0x2e || code === 0x5f || code === 0x2d // '.', '_', '-'
    if (!isDigit && !isUpper && !isLower && !isPunct) return false
  }
  return true
}

function parseHubAvatarRoute(raw: unknown, prefix: string, suffix: string): string | undefined {
  if (typeof raw !== "string") return undefined
  const trimmed = raw.trim()
  if (!trimmed || trimmed.length > MAX_SPACE_AVATAR_URL_CHARS) return undefined
  if (!trimmed.startsWith(prefix) || !trimmed.endsWith(suffix)) return undefined
  const segment = trimmed.slice(prefix.length, trimmed.length - suffix.length)
  return isValidPathSegmentId(segment) ? trimmed : undefined
}

export type SpaceAvatarCounterpart = {
  account_id?: string
  party_id: string | null
  name: string
  is_bot: boolean
  avatar?: unknown
} | null | undefined

export type SpaceAvatarInput = {
  id?: string | null
  space_id?: string | null
  space?: string | null
  kind?: string | null
  dm?: boolean
  self_chat?: boolean
  name: string
  avatar_url?: string | null
  counterpart?: SpaceAvatarCounterpart
}

export type ResolvedSpaceAvatar =
  | { kind: "me"; name: string; seed: string }
  | {
      kind: "dm"
      name: string
      src?: string
      seed: string
      isBot: boolean
      partyId: string | null
      avatar: unknown
    }
  | { kind: "group"; name: string; src?: string; seed: string }

/** Strict allowlist: accepts ONLY same-origin Hub-proxied `/api/spaces/:id/avatar` routes (rejects dot segments). */
export function safeSpaceAvatarUrl(raw: unknown): string | undefined {
  return parseHubAvatarRoute(raw, SPACE_AVATAR_PREFIX, SPACE_AVATAR_SUFFIX)
}

/** Strict allowlist: accepts ONLY same-origin Hub-proxied `/api/parties/:id/avatar` routes (rejects dot segments). */
export function safePartyAvatarUrl(raw: unknown): string | undefined {
  return parseHubAvatarRoute(raw, PARTY_AVATAR_PREFIX, PARTY_AVATAR_SUFFIX)
}

/** Filters an IM contact/sender avatar to Hub-uploaded `file` or same-origin `/api/parties/:id/avatar` only. */
export function sameOriginPartyAvatar(avatar: unknown): unknown {
  const seed = seedFromAvatar(avatar)
  if (hasUploadedAvatar(avatar)) {
    const file = ((avatar as { file: string }).file).trim()
    return seed ? { file, seed } : { file }
  }
  const url = avatar && typeof avatar === "object"
    ? safePartyAvatarUrl((avatar as { url?: unknown }).url)
    : undefined
  if (url) {
    return seed ? { url, seed } : { url }
  }
  return seed ? { seed } : {}
}

function seedFromAvatar(avatar: unknown): string | undefined {
  if (!avatar || typeof avatar !== "object") return undefined
  const raw = (avatar as { seed?: unknown }).seed
  if (typeof raw === "string" && raw.trim()) return raw.trim()
  if (typeof raw === "number" && Number.isFinite(raw)) return String(raw)
  return undefined
}

function sameOriginCounterpartAvatar(avatar: unknown, proxyUrl: string | undefined): unknown {
  const seed = seedFromAvatar(avatar)
  if (hasUploadedAvatar(avatar)) {
    const file = ((avatar as { file: string }).file).trim()
    return seed ? { file, seed } : { file }
  }
  if (proxyUrl) {
    return seed ? { url: proxyUrl, seed } : { url: proxyUrl }
  }
  return seed ? { seed } : {}
}

/** Resolves display name, same-origin image source, and stable fallback seed for a space or IM conversation. */
export function resolveSpaceAvatar(input: SpaceAvatarInput): ResolvedSpaceAvatar {
  const spaceKey = (input.space_id ?? input.id ?? input.space ?? "").trim()
  const baseName = input.name.trim() || spaceKey || "?"

  if (input.self_chat || input.kind === "self_dm") {
    return { kind: "me", name: baseName, seed: "me" }
  }

  if (input.dm || input.kind === "dm") {
    const cp = input.counterpart
    const name = cp?.name?.trim() || baseName
    const uploadedSrc = hasUploadedAvatar(cp?.avatar) ? avatarSrc(cp?.avatar) : undefined
    const partySrc = cp?.avatar && typeof cp.avatar === "object"
      ? safePartyAvatarUrl((cp.avatar as { url?: unknown }).url)
      : undefined
    const spaceSrc = safeSpaceAvatarUrl(input.avatar_url)
    const proxySrc = partySrc ?? spaceSrc
    const src = uploadedSrc ?? proxySrc
    const seed = seedFromAvatar(cp?.avatar) || cp?.party_id || spaceKey || name
    return {
      kind: "dm",
      name,
      src,
      seed,
      isBot: !!cp?.is_bot,
      partyId: cp?.party_id ?? null,
      avatar: sameOriginCounterpartAvatar(cp?.avatar, proxySrc),
    }
  }

  const src = safeSpaceAvatarUrl(input.avatar_url)
  const seed = spaceKey || baseName
  return { kind: "group", name: baseName, src, seed }
}
