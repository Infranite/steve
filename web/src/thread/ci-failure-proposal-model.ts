export const SHORT_SHA_LEN = 7

/** Only `https:` and `http:` URLs are rendered as clickable links on CI proposal cards. */
export function safeCiHttpUrl(raw?: string): string | null {
  if (!raw) return null
  try {
    const parsed = new URL(raw)
    return parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.toString() : null
  } catch {
    return null
  }
}

/** Pretty-prints a JSON payload string for the collapsed raw-details drawer. */
export function formatCiRawPayload(raw?: string): string | null {
  const trimmed = raw?.trim()
  if (!trimmed) return null
  try {
    return JSON.stringify(JSON.parse(trimmed), null, 2)
  } catch {
    return trimmed
  }
}
