/**
 * Display-layer credential redaction mirroring `hub-rs/crates/steve-core/src/thread/progress.rs`
 * (`redact_and_bound`, placeholder `"[REDACTED]"`), extended for URL userinfo, URL query secret
 * parameters, and CLI secret flags so always-visible status lines never expose raw secrets.
 */
export const REDACTED = "[REDACTED]"

const PEM_RE =
  /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)/g

const AUTH_HEADER_TOKEN_RE = /\b(authorization\s*[:=]\s*)(["']?)(token)\s+([^\s"';\])\}]+)/gi

const AUTH_SCHEME_RE = /\b(Bearer|Basic)\s+[A-Za-z0-9\-._~+/]+=*/gi

const TOKEN_PREFIX_RE =
  /\b(?:sk-[A-Za-z0-9_-]{12,}|gh[pousr]_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{20,})\b/g

const URL_USERINFO_RE = /([a-z][a-z0-9+.-]*:\/\/)([^/\s:@]*):([^/\s@]+)@/gi

const URL_QUERY_SECRET_RE =
  /([?&])(key|api[_-]?key|apikey|access[_-]?token|refresh[_-]?token|auth[_-]?token|secret[_-]?key|client[_-]?secret|token|secret|password|passwd|sig|signature|x-amz-signature|x-amz-security-token|x-amz-credential)(=)([^&\s#"']+)/gi

const KV_SECRET_RE =
  /\b(api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|secret[_-]?key|client[_-]?secret|token|secret|password|passwd|authorization)\b(\s*[:=]\s*)(["']?)(\[REDACTED\]|[^\s"',;\])\}&#]+)(\3)/gi

const CLI_FLAG_SECRET_RE =
  /(^|\s)(--?(?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|secret[_-]?key|client[_-]?secret|token|secret|password|passwd))\s+(["']?)(\[REDACTED\]|[^\s"']+)(\3)/gi

const CLI_USER_PASS_RE = /(^|\s)(-u|--user)(\s+|=)(["']?)([^\s"':]+):([^\s"']+)(\4)/g

/** Redact credential patterns from `raw` while preserving surrounding command/step context. */
export function redactSecrets(raw: string): string {
  if (!raw) return raw
  let out = raw.replace(PEM_RE, REDACTED)
  out = out.replace(URL_USERINFO_RE, `$1$2:${REDACTED}@`)
  out = out.replace(URL_QUERY_SECRET_RE, `$1$2$3${REDACTED}`)
  out = out.replace(AUTH_HEADER_TOKEN_RE, `$1$2$3 ${REDACTED}`)
  out = out.replace(AUTH_SCHEME_RE, `$1 ${REDACTED}`)
  out = out.replace(TOKEN_PREFIX_RE, REDACTED)
  out = out.replace(KV_SECRET_RE, (full, key: string, sep: string, quote: string, value: string) => {
    const low = value.toLowerCase()
    if (low === "bearer" || low === "basic" || (low === "token" && key.toLowerCase() === "authorization") || value === REDACTED) return full
    return `${key}${sep}${quote}${REDACTED}${quote}`
  })
  out = out.replace(CLI_FLAG_SECRET_RE, (full, lead: string, flag: string, quote: string, value: string) => {
    if (value.startsWith("-") || value === REDACTED) return full
    return `${lead}${flag} ${quote}${REDACTED}${quote}`
  })
  out = out.replace(CLI_USER_PASS_RE, `$1$2$3$4$5:${REDACTED}$4`)
  return out
}
