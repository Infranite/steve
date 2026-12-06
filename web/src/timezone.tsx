/* Single user-timezone UI: edited ONLY in "我" (#/contacts/me), displayed as "跟随你的时区"
 * with a direct link everywhere else (Notifications, Stats, Automations, Calendar). */
import { useState } from "react"
import { CheckIcon, GlobeIcon } from "lucide-react"
import { Button as AffectButton } from "@/components/affect/button-clean"
import { Badge } from "@/components/affect/badge-clean"
import { Select } from "@/components/affect/select-clean"
import { TextField } from "@/components/affect/text-field-clean"
import { useT } from "@/i18n"
import { setUserTimezone, useUserTimezone } from "@/store"
import {
  browserTimezone,
  isValidIanaTimezone,
  shouldSuggestBrowserTimezone,
  timezoneSelectOptions,
} from "@/timezone-model"

export const ME_TIMEZONE_HREF = "#/settings/profile?focus=timezone"

const FOLLOW_HUB = "__hub__"
const CUSTOM_ZONE = "__custom__"

/** The ONE place where the user configures their time zone (inside #/settings/profile and #/contacts/me). */
export function UserTimezoneControl({ hideScopeNote = false }: { hideScopeNote?: boolean } = {}) {
  const t = useT()
  const tz = useUserTimezone()
  const browserTz = browserTimezone()
  const [busy, setBusy] = useState(false)
  const [customMode, setCustomMode] = useState(false)
  const [customDraft, setCustomDraft] = useState("")
  const [error, setError] = useState("")

  const hubName = tz?.hub ?? browserTz ?? "UTC"
  const effective = tz?.effective ?? hubName
  const explicit = tz?.explicit ?? null
  const zones = timezoneSelectOptions(tz, browserTz)
  const suggestedBrowser = shouldSuggestBrowserTimezone(tz, browserTz)

  const save = async (next: string | null) => {
    if (busy) return
    setBusy(true)
    setError("")
    try {
      const saved = await setUserTimezone(next)
      if (saved) {
        setCustomMode(false)
        setCustomDraft("")
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const selectValue = customMode ? CUSTOM_ZONE : (explicit ?? FOLLOW_HUB)
  const customValid = isValidIanaTimezone(customDraft)

  return (
    <div className="flex min-w-0 flex-col gap-2" data-me-timezone>
      <div className="flex flex-wrap items-center gap-2">
        <Select
          aria-label={t("people:me.timezone.label")}
          data-me-timezone-select
          className="w-72 max-w-full"
          size="sm"
          disabled={busy || !tz}
          value={selectValue}
          onChange={(v) => {
            setError("")
            if (v === CUSTOM_ZONE) {
              setCustomDraft(explicit ?? effective)
              setCustomMode(true)
              return
            }
            setCustomMode(false)
            void save(v === FOLLOW_HUB ? null : v)
          }}
          options={[
            {
              value: FOLLOW_HUB,
              label: t("people:me.timezone.followHub", { tz: hubName }),
              description: t("people:me.timezone.followHubDesc"),
            },
            ...zones.map((z) => ({ value: z, label: z })),
            {
              value: CUSTOM_ZONE,
              label: t("people:me.timezone.customOption"),
              description: t("people:me.timezone.customOptionDesc"),
            },
          ]}
        />
        {tz && (
          <Badge tone={tz.source === "user" ? "info" : "neutral"} data-me-timezone-source={tz.source}>
            {t(tz.source === "user" ? "people:me.timezone.sourceUser" : "people:me.timezone.sourceHub")}
          </Badge>
        )}
      </div>

      {customMode && (
        <div className="flex flex-wrap items-start gap-2 rounded-lg border border-border bg-muted/20 p-2.5" data-me-timezone-custom>
          <TextField
            size="sm"
            className="min-w-48 flex-1"
            aria-label={t("people:me.timezone.customInput")}
            placeholder={t("people:me.timezone.customPlaceholder")}
            value={customDraft}
            onChange={(e) => {
              setCustomDraft(e.currentTarget.value)
              setError("")
            }}
            error={customDraft.trim() && !customValid ? t("people:me.timezone.invalid") : undefined}
            data-me-timezone-input
          />
          <AffectButton
            size="sm"
            variant="primary"
            loading={busy}
            disabled={!customValid}
            icon={<CheckIcon className="size-3.5" />}
            onClick={() => void save(customDraft.trim())}
            data-me-timezone-save
          >
            {t("common:action.save")}
          </AffectButton>
          <AffectButton
            size="sm"
            variant="ghost"
            disabled={busy}
            onClick={() => {
              setCustomMode(false)
              setError("")
            }}
          >
            {t("common:action.cancel")}
          </AffectButton>
        </div>
      )}

      {error && (
        <p role="alert" className="type-footnote text-destructive" data-me-timezone-error>
          {error}
        </p>
      )}

      {!hideScopeNote && (
        <p className="type-footnote text-muted-foreground" data-me-timezone-scope>
          {t("people:me.timezone.scope")}
        </p>
      )}

      {suggestedBrowser && (
        <div
          className="flex flex-wrap items-center gap-2 rounded-lg border border-border/80 bg-muted/30 px-2.5 py-2"
          data-me-timezone-browser-hint={suggestedBrowser}
        >
          <GlobeIcon className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />
          <span className="min-w-0 flex-1 type-footnote text-muted-foreground">
            {t("people:me.timezone.browserDiff", { browser: suggestedBrowser, current: effective })}
          </span>
          <AffectButton
            size="sm"
            variant="secondary"
            loading={busy}
            onClick={() => void save(suggestedBrowser)}
            data-me-timezone-use-browser
          >
            {t("people:me.timezone.useBrowser", { browser: suggestedBrowser })}
          </AffectButton>
        </div>
      )}
    </div>
  )
}

/** Inline read-only indicator shown on other pages (Notifications, Stats, Morning Brief)
 *  pointing back to the single timezone setting in "我". */
export function TimezoneFollowInline({
  tzOverride,
  className,
}: {
  tzOverride?: string | null
  className?: string
}) {
  const t = useT()
  const userTz = useUserTimezone()
  const zone = tzOverride || userTz?.effective || browserTimezone() || "UTC"
  return (
    <span className={className} data-tz-follow={zone}>
      <span>{t("people:me.timezone.following", { tz: zone })}</span>
      {" · "}
      <a href={ME_TIMEZONE_HREF} className="steve-link" data-tz-follow-link>
        {t("people:me.timezone.changeInMe")}
      </a>
    </span>
  )
}
