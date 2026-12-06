import { t } from "../i18n/index.ts"

/** Public registration view only: never store application secrets or device codes in the browser. */
export type RegistrationView = {
  brand?: "feishu" | "lark"
  state: string
  error?: string
  error_kind?: string
  feishu_code?: number
  scene_type?: number
  expires_at: number
}

const VERIFY_KINDS = [
  "verify_token_rejected",
  "verify_token_network",
  "verify_bot_unavailable",
  "verify_not_self_built",
  "verify_brand_mismatch",
  "verify_network",
  "verify_timeout",
  "verify_rate_limited",
  "verify_upsert_rejected",
  "verify_missing_credentials",
  "verify_vault_unavailable",
  "verify_failed",
] as const

type VerifyKind = (typeof VERIFY_KINDS)[number]

function isVerifyKind(kind?: string): kind is VerifyKind {
  return typeof kind === "string" && (VERIFY_KINDS as readonly string[]).includes(kind)
}

export type RegistrationGuidance = {
  summary: string
  hint?: string
  codeNote?: string
}

export function registrationPending(r: RegistrationView): boolean {
  const hasError = Boolean(r.error || r.error_kind)
  return r.state === "pending" || r.state === "verifying" || (r.state === "credentials_saved" && !hasError)
}

export function registrationLabel(r: RegistrationView): string {
  const hasError = Boolean(r.error || r.error_kind)
  switch (r.state) {
    case "pending": return t("integrations:reg.state.pending")
    case "credentials_saved": return hasError ? t("integrations:reg.state.savedError") : t("integrations:reg.state.saved")
    case "verifying": return t("integrations:reg.state.verifying")
    case "succeeded": return t("integrations:reg.state.succeeded")
    case "denied": return t("integrations:reg.state.denied")
    case "expired": return t("integrations:reg.state.expired")
    case "cancelled": return t("integrations:reg.state.cancelled")
    default: return t("integrations:reg.state.other")
  }
}

export function registrationGuidance(r: RegistrationView): RegistrationGuidance | null {
  const brand = r.brand === "lark" ? "Lark" : t("integrations:feishu.brand")
  const notes: string[] = []
  if (typeof r.feishu_code === "number") notes.push(t("integrations:reg.errorCode", { brand, code: r.feishu_code }))
  if (typeof r.scene_type === "number") notes.push(t("integrations:reg.sceneType", { sceneType: r.scene_type }))
  const codeNote = notes.length > 0 ? notes.join(t("integrations:reg.metaSep")) : undefined

  if (isVerifyKind(r.error_kind)) {
    return {
      summary: t(`integrations:reg.verifyError.${r.error_kind}`, { brand }),
      hint: t(`integrations:reg.verifyHint.${r.error_kind}`, { brand }),
      ...(codeNote ? { codeNote } : {}),
    }
  }
  if (r.error) {
    return {
      summary: r.error,
      ...(codeNote ? { codeNote } : {}),
    }
  }
  return null
}

/** Do not guess a deployment URL or accept javascript:/third-party confirmation pages. */
export function officialConfirmationUrl(value?: string): string | undefined {
  if (!value) return undefined
  try {
    const u = new URL(value)
    const hosts = ["open.feishu.cn", "open.larksuite.com", "accounts.feishu.cn", "accounts.larksuite.com"]
    return u.protocol === "https:" && !u.username && !u.password && !u.port && hosts.includes(u.hostname) ? u.href : undefined
  } catch { return undefined }
}

export function remainingSeconds(expiresAt: number, now: number): number {
  return Math.max(0, Math.ceil((expiresAt - now) / 1000))
}
