/* Deterministic, computed, derived, owner-written, and data-source sections for the private profile (#1208). */
import { useState } from "react"
import { LockIcon, RefreshCwIcon, RotateCcwIcon } from "lucide-react"
import type {
  PrivateProfileView,
  ProfileFieldsPatch,
  ProfileSourceKind,
  ProfileSynthesisRefreshStatus,
  ProfileWorkLocation,
} from "@/api/profile"
import { Badge } from "@/components/affect/badge-clean"
import { Switch } from "@/components/affect/switch-clean"
import { TagInput } from "@/components/affect/tag-input-clean"
import { Button } from "@/components/ui/button"
import { TextField } from "@/components/ui/input"
import { useT } from "@/i18n"
import { monthDayShort } from "@/i18n/format"
import { ProfileEvidencePopover } from "@/profile/evidence-popover"
import {
  formatDayWindow,
  formatDeptChain,
  formatLanguageSharesInput,
  formatMinuteOfDay,
  formatWorkLocation,
  isValidDayWindow,
  parseDeptChainInput,
  parseLanguageSharesInput,
  parseMinuteOfDay,
  PROFILE_COUNTRY_CODE_MAX_CHARS,
  PROFILE_DEFAULT_WEEKDAY_END_MIN,
  PROFILE_DEFAULT_WEEKDAY_START_MIN,
  PROFILE_FIELD_MAX_CHARS,
  PROFILE_LANGUAGE_MAX_ENTRIES,
  PROFILE_ONLINE_HOURS_WINDOW_DAYS_FALLBACK,
  PROFILE_OWNER_LINE_MAX_CHARS,
  PROFILE_OWNER_LINES_MAX,
  PROFILE_RECENT_FOCUS_WINDOW_DAYS,
} from "@/profile/format"
import { Blank, Card, Notice, Panel, Row, Section, go } from "@/ui"
import { cn } from "cn"

const HEADER_CHAR_WARN_RATIO = 0.9

export function synthesisStatusLabel(t: ReturnType<typeof useT>, status: ProfileSynthesisRefreshStatus): string {
  switch (status) {
    case "updated":
      return t("manage:profile.synthStatusUpdated")
    case "proposed":
      return t("manage:profile.synthStatusProposed")
    case "unchanged":
      return t("manage:profile.synthStatusUnchanged")
    case "tombstoned":
      return t("manage:profile.synthStatusTombstoned")
    case "unavailable":
      return t("manage:profile.synthStatusUnavailable")
    case "skipped":
      return t("manage:profile.synthStatusSkipped")
  }
}

export function PrivateProfileHeaderCard({
  profile,
  refreshing,
  busy = false,
  onRefresh,
}: {
  profile: PrivateProfileView
  refreshing: boolean
  busy?: boolean
  onRefresh: () => void
}) {
  const t = useT()
  const nearCap =
    profile.prompt_header_max_chars > 0 &&
    profile.prompt_header_chars >= Math.floor(profile.prompt_header_max_chars * HEADER_CHAR_WARN_RATIO)

  return (
    <Card className="flex flex-col gap-4" data-profile-overview-card>
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 flex-1 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="type-headline text-foreground">{t("manage:profile.privateTitle")}</h3>
            <Badge size="sm" tone="neutral" icon={<LockIcon className="size-3" />}>
              {t("manage:profile.privateBadge")}
            </Badge>
          </div>
          <p className="type-callout text-muted-foreground">{t("manage:profile.privateSub")}</p>
          <p className="type-footnote text-tertiary">{t("manage:profile.privacyNote")}</p>
        </div>

        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={refreshing || busy}
          onClick={onRefresh}
          data-profile-refresh-btn
        >
          <RefreshCwIcon className={cn("size-3.5", refreshing && "animate-spin")} aria-hidden />
          <span>{refreshing ? t("manage:profile.updatingNow") : t("manage:profile.updateNow")}</span>
        </Button>
      </div>

      <div className="flex flex-col gap-1.5 rounded-lg bg-muted/50 px-3.5 py-3" data-profile-header-preview>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="type-label text-muted-foreground">{t("manage:profile.promptPreviewTitle")}</span>
          <Badge size="sm" tone={nearCap ? "warning" : "neutral"} data-profile-header-chars>
            {t("manage:profile.promptCharCount", {
              chars: profile.prompt_header_chars,
              max: profile.prompt_header_max_chars,
            })}
          </Badge>
        </div>
        <p className="type-footnote text-muted-foreground">{t("manage:profile.promptPreviewSub")}</p>
        {profile.prompt_header_preview ? (
          <pre
            className="whitespace-pre-wrap break-words rounded-md bg-background/70 px-2.5 py-2 font-mono text-[12px] leading-relaxed text-foreground"
            data-profile-header-text
          >
            {profile.prompt_header_preview}
          </pre>
        ) : (
          <p className="type-footnote text-tertiary" data-profile-header-empty>
            {t("manage:profile.promptPreviewEmpty")}
          </p>
        )}
      </div>
    </Card>
  )
}

function DeterministicTextFactRow({
  factKey,
  label,
  value,
  directoryValue,
  origin,
  overridden,
  sourceLabel,
  updatedAt,
  placeholder,
  busy,
  onSave,
  onClear,
}: {
  factKey: "name" | "title" | "department" | "manager"
  label: string
  value: string
  directoryValue: string
  origin: PrivateProfileView["name"]["origin"]
  overridden: boolean
  sourceLabel: string | null
  updatedAt: number | null
  placeholder?: string
  busy: boolean
  onSave: (draft: string) => Promise<boolean>
  onClear: () => Promise<boolean>
}) {
  const t = useT()
  const [editing, setEditing] = useState(false)
  const [draft, setDraft] = useState(value)

  const openEdit = () => {
    setDraft(value)
    setEditing(true)
  }

  const submit = async () => {
    const trimmed = draft.trim()
    if (!trimmed || busy) return
    const ok = await onSave(trimmed)
    if (ok) setEditing(false)
  }

  return (
    <div
      className="flex flex-col gap-2 rounded-lg px-3 py-2.5"
      data-profile-fact={factKey}
      data-profile-overridden={overridden ? "true" : undefined}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <span className="type-body text-foreground">{label}</span>
          <Badge size="sm" tone={overridden ? "success" : "neutral"}>
            {overridden ? t("manage:profile.classOwnerOverride") : t("manage:profile.classDeterministic")}
          </Badge>
          <ProfileEvidencePopover
            triggerId={`fact:${factKey}`}
            busy={busy}
            source={{
              kind: "deterministic",
              field: factKey,
              origin,
              overridden,
              sourceLabel,
              directoryValue: directoryValue || null,
              updatedAt,
            }}
          />
        </div>

        {!editing && (
          <div className="flex flex-wrap items-center gap-1.5">
            {overridden && (
              <Button
                type="button"
                size="xs"
                variant="ghost"
                disabled={busy}
                onClick={() => void onClear()}
                data-profile-fact-reset={factKey}
              >
                <RotateCcwIcon className="size-3" aria-hidden />
                <span>{directoryValue ? t("manage:profile.resetToDirectory") : t("manage:profile.clearOverride")}</span>
              </Button>
            )}
            <Button
              type="button"
              size="xs"
              variant="ghost"
              disabled={busy}
              onClick={openEdit}
              data-profile-fact-edit={factKey}
            >
              {value ? t("manage:profile.change") : t("people:contact.fill")}
            </Button>
          </div>
        )}
      </div>

      {editing ? (
        <form
          className="flex flex-wrap items-center gap-1.5"
          onSubmit={(e) => {
            e.preventDefault()
            void submit()
          }}
        >
          <TextField
            size="sm"
            autoFocus
            value={draft}
            placeholder={placeholder}
            maxLength={PROFILE_FIELD_MAX_CHARS}
            disabled={busy}
            aria-label={label}
            className="min-w-44 flex-1"
            onChange={(e) => setDraft(e.target.value)}
            data-profile-fact-input={factKey}
          />
          <Button type="submit" size="xs" disabled={busy || !draft.trim()} data-profile-fact-save={factKey}>
            {t("common:action.save")}
          </Button>
          <Button type="button" size="xs" variant="ghost" disabled={busy} onClick={() => setEditing(false)}>
            {t("common:action.cancel")}
          </Button>
        </form>
      ) : (
        <div
          className={cn("type-callout break-words", value ? "text-foreground" : "text-tertiary")}
          data-profile-fact-value={factKey}
        >
          {value || t("manage:profile.unset")}
        </div>
      )}
    </div>
  )
}

function WorkLocationFactRow({
  profile,
  busy,
  onPatchFields,
}: {
  profile: PrivateProfileView
  busy: boolean
  onPatchFields: (patch: ProfileFieldsPatch) => Promise<boolean>
}) {
  const t = useT()
  const loc = profile.work_location
  const display = formatWorkLocation(loc.value)
  const dirDisplay = formatWorkLocation(loc.directory_value)
  const [editing, setEditing] = useState(false)
  const [city, setCity] = useState(loc.value?.city ?? "")
  const [region, setRegion] = useState(loc.value?.region ?? "")
  const [countryCode, setCountryCode] = useState(loc.value?.country_code ?? "")
  const [site, setSite] = useState(loc.value?.site ?? "")
  const [err, setErr] = useState("")

  const openEdit = () => {
    setCity(loc.value?.city ?? "")
    setRegion(loc.value?.region ?? "")
    setCountryCode(loc.value?.country_code ?? "")
    setSite(loc.value?.site ?? "")
    setErr("")
    setEditing(true)
  }

  const submit = async () => {
    if (busy) return
    const next: ProfileWorkLocation = {
      city: city.trim() || null,
      region: region.trim() || null,
      country_code: countryCode.trim() || null,
      site: site.trim() || null,
    }
    if (!next.city && !next.region && !next.country_code && !next.site) {
      setErr(t("manage:profile.locRequired"))
      return
    }
    const ok = await onPatchFields({ work_location: { value: next, clear_override: false } })
    if (ok) setEditing(false)
  }

  return (
    <div
      className="flex flex-col gap-2 rounded-lg px-3 py-2.5"
      data-profile-fact="work_location"
      data-profile-overridden={loc.overridden ? "true" : undefined}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <span className="type-body text-foreground">{t("manage:profile.fieldWorkLocation")}</span>
          <Badge size="sm" tone={loc.overridden ? "success" : "neutral"}>
            {loc.overridden ? t("manage:profile.classOwnerOverride") : t("manage:profile.classDeterministic")}
          </Badge>
          <ProfileEvidencePopover
            triggerId="fact:work_location"
            busy={busy}
            source={{
              kind: "deterministic",
              field: "work_location",
              origin: loc.origin,
              overridden: loc.overridden,
              sourceLabel: loc.source_label,
              directoryValue: dirDisplay || null,
              updatedAt: loc.updated_at,
            }}
          />
        </div>

        {!editing && (
          <div className="flex flex-wrap items-center gap-1.5">
            {loc.overridden && (
              <Button
                type="button"
                size="xs"
                variant="ghost"
                disabled={busy}
                onClick={() =>
                  void onPatchFields({ work_location: { value: null, clear_override: true } })
                }
                data-profile-fact-reset="work_location"
              >
                <RotateCcwIcon className="size-3" aria-hidden />
                <span>{dirDisplay ? t("manage:profile.resetToDirectory") : t("manage:profile.clearOverride")}</span>
              </Button>
            )}
            <Button
              type="button"
              size="xs"
              variant="ghost"
              disabled={busy}
              onClick={openEdit}
              data-profile-fact-edit="work_location"
            >
              {display ? t("manage:profile.change") : t("people:contact.fill")}
            </Button>
          </div>
        )}
      </div>

      {profile.has_directory_plugin && !loc.directory_provides_location && !display && !editing && (
        <p className="type-footnote text-muted-foreground">{t("manage:profile.directoryMissingLocation")}</p>
      )}

      {editing ? (
        <form
          className="flex flex-col gap-2"
          onSubmit={(e) => {
            e.preventDefault()
            void submit()
          }}
        >
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <TextField
              size="sm"
              autoFocus
              label={t("manage:profile.locCity")}
              value={city}
              maxLength={PROFILE_FIELD_MAX_CHARS}
              disabled={busy}
              onChange={(e) => {
                setCity(e.target.value)
                setErr("")
              }}
              data-profile-loc-city
            />
            <TextField
              size="sm"
              label={t("manage:profile.locRegion")}
              value={region}
              maxLength={PROFILE_FIELD_MAX_CHARS}
              disabled={busy}
              onChange={(e) => {
                setRegion(e.target.value)
                setErr("")
              }}
              data-profile-loc-region
            />
            <TextField
              size="sm"
              label={t("manage:profile.locCountryCode")}
              value={countryCode}
              maxLength={PROFILE_COUNTRY_CODE_MAX_CHARS}
              disabled={busy}
              onChange={(e) => {
                setCountryCode(e.target.value)
                setErr("")
              }}
              data-profile-loc-country
            />
            <TextField
              size="sm"
              label={t("manage:profile.locSite")}
              value={site}
              maxLength={PROFILE_FIELD_MAX_CHARS}
              disabled={busy}
              onChange={(e) => {
                setSite(e.target.value)
                setErr("")
              }}
              data-profile-loc-site
            />
          </div>
          {err && <p className="type-footnote text-destructive">{err}</p>}
          <div className="flex flex-wrap items-center gap-1.5">
            <Button type="submit" size="xs" disabled={busy} data-profile-fact-save="work_location">
              {t("common:action.save")}
            </Button>
            <Button type="button" size="xs" variant="ghost" disabled={busy} onClick={() => setEditing(false)}>
              {t("common:action.cancel")}
            </Button>
          </div>
        </form>
      ) : (
        <div
          className={cn("type-callout break-words", display ? "text-foreground" : "text-tertiary")}
          data-profile-fact-value="work_location"
        >
          {display || t("manage:profile.unset")}
        </div>
      )}
    </div>
  )
}

export function WorkIdentitySection({
  profile,
  busy,
  onPatchFields,
}: {
  profile: PrivateProfileView
  busy: boolean
  onPatchFields: (patch: ProfileFieldsPatch) => Promise<boolean>
}) {
  const t = useT()

  return (
    <Section label={t("manage:profile.workSection")} note={t("manage:profile.workSectionNote")} data-profile-deterministic-section>
      <div className="flex flex-col gap-3">
        {!profile.has_directory_plugin && (
          <Notice tone="neutral" data-profile-no-directory-notice>
            {t("manage:profile.noDirectoryNotice")}
          </Notice>
        )}
        <Panel>
          <DeterministicTextFactRow
            factKey="name"
            label={t("manage:profile.fieldName")}
            value={profile.name.value ?? ""}
            directoryValue={profile.name.directory_value ?? ""}
            origin={profile.name.origin}
            overridden={profile.name.overridden}
            sourceLabel={profile.name.source_label}
            updatedAt={profile.name.updated_at}
            busy={busy}
            onSave={(val) => onPatchFields({ name: { value: val, clear_override: false } })}
            onClear={() => onPatchFields({ name: { value: null, clear_override: true } })}
          />
          <DeterministicTextFactRow
            factKey="title"
            label={t("manage:profile.fieldTitle")}
            value={profile.title.value ?? ""}
            directoryValue={profile.title.directory_value ?? ""}
            origin={profile.title.origin}
            overridden={profile.title.overridden}
            sourceLabel={profile.title.source_label}
            updatedAt={profile.title.updated_at}
            busy={busy}
            onSave={(val) => onPatchFields({ title: { value: val, clear_override: false } })}
            onClear={() => onPatchFields({ title: { value: null, clear_override: true } })}
          />
          <DeterministicTextFactRow
            factKey="department"
            label={t("manage:profile.fieldDepartment")}
            value={formatDeptChain(profile.department.chain)}
            directoryValue={formatDeptChain(profile.department.directory_chain)}
            origin={profile.department.origin}
            overridden={profile.department.overridden}
            sourceLabel={profile.department.source_label}
            updatedAt={profile.department.updated_at}
            placeholder={t("manage:profile.deptPlaceholder")}
            busy={busy}
            onSave={(val) => {
              const chain = parseDeptChainInput(val)
              if (chain.length === 0) return Promise.resolve(false)
              return onPatchFields({ department: { chain, clear_override: false } })
            }}
            onClear={() => onPatchFields({ department: { chain: null, clear_override: true } })}
          />
          <DeterministicTextFactRow
            factKey="manager"
            label={t("manage:profile.fieldManager")}
            value={profile.manager.value ?? ""}
            directoryValue={profile.manager.directory_value ?? ""}
            origin={profile.manager.origin}
            overridden={profile.manager.overridden}
            sourceLabel={profile.manager.source_label}
            updatedAt={profile.manager.updated_at}
            busy={busy}
            onSave={(val) => onPatchFields({ manager: { value: val, clear_override: false } })}
            onClear={() => onPatchFields({ manager: { value: null, clear_override: true } })}
          />
          <WorkLocationFactRow profile={profile} busy={busy} onPatchFields={onPatchFields} />
        </Panel>
      </div>
    </Section>
  )
}

export function ScheduleAndLanguagesSection({
  profile,
  busy,
  onPatchFields,
}: {
  profile: PrivateProfileView
  busy: boolean
  onPatchFields: (patch: ProfileFieldsPatch) => Promise<boolean>
}) {
  const t = useT()
  const oh = profile.online_hours
  const langs = profile.languages

  const [editingOh, setEditingOh] = useState(false)
  const [wdStart, setWdStart] = useState(formatMinuteOfDay(PROFILE_DEFAULT_WEEKDAY_START_MIN))
  const [wdEnd, setWdEnd] = useState(formatMinuteOfDay(PROFILE_DEFAULT_WEEKDAY_END_MIN))
  const [hasWeekend, setHasWeekend] = useState(false)
  const [weStart, setWeStart] = useState(formatMinuteOfDay(PROFILE_DEFAULT_WEEKDAY_START_MIN))
  const [weEnd, setWeEnd] = useState(formatMinuteOfDay(PROFILE_DEFAULT_WEEKDAY_END_MIN))
  const [ohError, setOhError] = useState("")

  const [editingLangs, setEditingLangs] = useState(false)
  const [langDraft, setLangDraft] = useState("")
  const [langError, setLangError] = useState("")

  const openOhEdit = () => {
    const wd = oh.windows?.weekdays
    const we = oh.windows?.weekends
    setWdStart(formatMinuteOfDay(wd?.start_minute ?? PROFILE_DEFAULT_WEEKDAY_START_MIN))
    setWdEnd(formatMinuteOfDay(wd?.end_minute ?? PROFILE_DEFAULT_WEEKDAY_END_MIN))
    setHasWeekend(Boolean(we))
    setWeStart(formatMinuteOfDay(we?.start_minute ?? PROFILE_DEFAULT_WEEKDAY_START_MIN))
    setWeEnd(formatMinuteOfDay(we?.end_minute ?? PROFILE_DEFAULT_WEEKDAY_END_MIN))
    setOhError("")
    setEditingOh(true)
  }

  const submitOh = async () => {
    if (busy) return
    const ws = parseMinuteOfDay(wdStart)
    const we = parseMinuteOfDay(wdEnd)
    if (!isValidDayWindow(ws, we)) {
      setOhError(t("manage:profile.onlineHoursInvalid"))
      return
    }
    let weekendWindow = null
    if (hasWeekend) {
      const wes = parseMinuteOfDay(weStart)
      const wee = parseMinuteOfDay(weEnd)
      if (!isValidDayWindow(wes, wee)) {
        setOhError(t("manage:profile.onlineHoursInvalid"))
        return
      }
      weekendWindow = { start_minute: wes!, end_minute: wee! }
    }
    const ok = await onPatchFields({
      online_hours: {
        weekdays: { start_minute: ws!, end_minute: we! },
        weekends: weekendWindow,
        clear_override: false,
      },
    })
    if (ok) setEditingOh(false)
  }

  const openLangEdit = () => {
    setLangDraft(formatLanguageSharesInput(langs.shares))
    setLangError("")
    setEditingLangs(true)
  }

  const submitLangs = async () => {
    if (busy) return
    const parsed = parseLanguageSharesInput(langDraft)
    if (!parsed) {
      setLangError(t("manage:profile.languagesInvalid", { max: PROFILE_LANGUAGE_MAX_ENTRIES }))
      return
    }
    const ok = await onPatchFields({ languages: { shares: parsed, clear_override: false } })
    if (ok) setEditingLangs(false)
  }

  const wdText = formatDayWindow(oh.windows?.weekdays)
  const weText = formatDayWindow(oh.windows?.weekends)

  return (
    <Section
      label={t("manage:profile.scheduleSection")}
      note={t("manage:profile.scheduleSectionNote", { days: oh.window_days || PROFILE_ONLINE_HOURS_WINDOW_DAYS_FALLBACK })}
      data-profile-computed-section
    >
      <Panel>
        <div
          className="flex flex-col gap-2 rounded-lg px-3 py-2.5"
          data-profile-fact="online_hours"
          data-profile-overridden={oh.overridden ? "true" : undefined}
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="type-body text-foreground">{t("manage:profile.onlineHours")}</span>
              {oh.overridden ? (
                <Badge size="sm" tone="success">
                  {t("manage:profile.classOwnerOverride")}
                </Badge>
              ) : oh.status === "not_enough_data" ? (
                <Badge size="sm" tone="warning">
                  {t("manage:profile.onlineHoursNotEnough")}
                </Badge>
              ) : (
                <Badge size="sm" tone="info">
                  {t("manage:profile.classComputed")}
                </Badge>
              )}
              <ProfileEvidencePopover
                triggerId="fact:online_hours"
                busy={busy}
                source={{
                  kind: "computed",
                  field: "online_hours",
                  overridden: oh.overridden,
                  sampleDays: oh.sample_days,
                  windowDays: oh.window_days,
                  minActiveDays: oh.min_active_days,
                  computedAt: oh.computed_at,
                }}
              />
            </div>

            {!editingOh && (
              <div className="flex flex-wrap items-center gap-1.5">
                {oh.overridden && (
                  <Button
                    type="button"
                    size="xs"
                    variant="ghost"
                    disabled={busy}
                    onClick={() =>
                      void onPatchFields({ online_hours: { weekdays: null, weekends: null, clear_override: true } })
                    }
                    data-profile-fact-reset="online_hours"
                  >
                    <RotateCcwIcon className="size-3" aria-hidden />
                    <span>{t("manage:profile.resetToAuto")}</span>
                  </Button>
                )}
                <Button
                  type="button"
                  size="xs"
                  variant="ghost"
                  disabled={busy}
                  onClick={openOhEdit}
                  data-profile-fact-edit="online_hours"
                >
                  {t("manage:profile.overrideAction")}
                </Button>
              </div>
            )}
          </div>

          {editingOh ? (
            <form
              className="flex flex-col gap-2.5"
              onSubmit={(e) => {
                e.preventDefault()
                void submitOh()
              }}
              data-profile-oh-form
            >
              <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                <TextField
                  size="sm"
                  type="time"
                  label={t("manage:profile.onlineHoursWeekdayStart")}
                  value={wdStart}
                  disabled={busy}
                  onChange={(e) => {
                    setWdStart(e.target.value)
                    setOhError("")
                  }}
                  data-profile-oh-wd-start
                />
                <TextField
                  size="sm"
                  type="time"
                  label={t("manage:profile.onlineHoursWeekdayEnd")}
                  value={wdEnd}
                  disabled={busy}
                  onChange={(e) => {
                    setWdEnd(e.target.value)
                    setOhError("")
                  }}
                  data-profile-oh-wd-end
                />
              </div>

              <label className="inline-flex cursor-pointer items-center gap-2 type-footnote text-muted-foreground">
                <input
                  type="checkbox"
                  checked={hasWeekend}
                  disabled={busy}
                  onChange={(e) => setHasWeekend(e.target.checked)}
                  data-profile-oh-we-toggle
                />
                <span>{t("manage:profile.onlineHoursWeekendToggle")}</span>
              </label>

              {hasWeekend && (
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  <TextField
                    size="sm"
                    type="time"
                    label={t("manage:profile.onlineHoursWeekendStart")}
                    value={weStart}
                    disabled={busy}
                    onChange={(e) => {
                      setWeStart(e.target.value)
                      setOhError("")
                    }}
                    data-profile-oh-we-start
                  />
                  <TextField
                    size="sm"
                    type="time"
                    label={t("manage:profile.onlineHoursWeekendEnd")}
                    value={weEnd}
                    disabled={busy}
                    onChange={(e) => {
                      setWeEnd(e.target.value)
                      setOhError("")
                    }}
                    data-profile-oh-we-end
                  />
                </div>
              )}

              {ohError && <p className="type-footnote text-destructive">{ohError}</p>}
              <div className="flex flex-wrap items-center gap-1.5">
                <Button type="submit" size="xs" disabled={busy} data-profile-oh-save>
                  {t("common:action.save")}
                </Button>
                <Button type="button" size="xs" variant="ghost" disabled={busy} onClick={() => setEditingOh(false)}>
                  {t("common:action.cancel")}
                </Button>
              </div>
            </form>
          ) : oh.status === "not_enough_data" ? (
            <div className="flex flex-col gap-0.5" data-profile-online-hours-empty>
              <span className="type-callout text-muted-foreground">{t("manage:profile.onlineHoursNotEnough")}</span>
              <span className="type-footnote text-tertiary">
                {t("manage:profile.onlineHoursNotEnoughSub", {
                  sampleDays: oh.sample_days,
                  windowDays: oh.window_days,
                  minDays: oh.min_active_days,
                })}
              </span>
            </div>
          ) : (
            <div className="flex flex-wrap items-center gap-2 type-callout text-foreground" data-profile-fact-value="online_hours">
              {wdText && <span>{t("manage:profile.onlineHoursWeekdays", { window: wdText })}</span>}
              {weText && <span className="text-muted-foreground">{t("manage:profile.onlineHoursWeekends", { window: weText })}</span>}
              {!wdText && !weText && <span className="text-tertiary">{t("manage:profile.unset")}</span>}
            </div>
          )}
        </div>

        <div
          className="flex flex-col gap-2 rounded-lg px-3 py-2.5"
          data-profile-fact="languages"
          data-profile-overridden={langs.overridden ? "true" : undefined}
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="type-body text-foreground">{t("manage:profile.languages")}</span>
              <Badge size="sm" tone={langs.overridden ? "success" : "info"}>
                {langs.overridden ? t("manage:profile.classOwnerOverride") : t("manage:profile.classComputed")}
              </Badge>
              <ProfileEvidencePopover
                triggerId="fact:languages"
                busy={busy}
                source={{
                  kind: "computed",
                  field: "languages",
                  overridden: langs.overridden,
                  sampleDays: langs.sample_days,
                  windowDays: oh.window_days || PROFILE_ONLINE_HOURS_WINDOW_DAYS_FALLBACK,
                  computedAt: langs.computed_at,
                }}
              />
            </div>

            {!editingLangs && (
              <div className="flex flex-wrap items-center gap-1.5">
                {langs.overridden && (
                  <Button
                    type="button"
                    size="xs"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => void onPatchFields({ languages: { shares: null, clear_override: true } })}
                    data-profile-fact-reset="languages"
                  >
                    <RotateCcwIcon className="size-3" aria-hidden />
                    <span>{t("manage:profile.resetToAuto")}</span>
                  </Button>
                )}
                <Button
                  type="button"
                  size="xs"
                  variant="ghost"
                  disabled={busy}
                  onClick={openLangEdit}
                  data-profile-fact-edit="languages"
                >
                  {t("manage:profile.overrideAction")}
                </Button>
              </div>
            )}
          </div>

          <p className="type-footnote text-muted-foreground">
            {t("manage:profile.languagesSub", { max: PROFILE_LANGUAGE_MAX_ENTRIES })}
          </p>

          {editingLangs ? (
            <form
              className="flex flex-col gap-2"
              onSubmit={(e) => {
                e.preventDefault()
                void submitLangs()
              }}
              data-profile-lang-form
            >
              <TextField
                size="sm"
                autoFocus
                placeholder={t("manage:profile.languagesPlaceholder")}
                value={langDraft}
                disabled={busy}
                error={langError || undefined}
                onChange={(e) => {
                  setLangDraft(e.target.value)
                  setLangError("")
                }}
                data-profile-lang-input
              />
              <div className="flex flex-wrap items-center gap-1.5">
                <Button type="submit" size="xs" disabled={busy || !langDraft.trim()} data-profile-lang-save>
                  {t("common:action.save")}
                </Button>
                <Button type="button" size="xs" variant="ghost" disabled={busy} onClick={() => setEditingLangs(false)}>
                  {t("common:action.cancel")}
                </Button>
              </div>
            </form>
          ) : langs.shares.length === 0 ? (
            <span className="type-callout text-tertiary" data-profile-languages-empty>
              {t("manage:profile.languagesEmpty")}
            </span>
          ) : (
            <div className="flex flex-wrap items-center gap-1.5" data-profile-fact-value="languages">
              {langs.shares.map((s) => (
                <Badge key={s.code} size="sm" tone="neutral">
                  {s.code} · {s.share_pct}%
                </Badge>
              ))}
            </div>
          )}
        </div>
      </Panel>
    </Section>
  )
}

export function FocusAndResultsSection({ profile }: { profile: PrivateProfileView }) {
  const t = useT()

  const resultKindLabel = (kind: PrivateProfileView["recent_results"]["items"][number]["kind"]) => {
    switch (kind) {
      case "goal":
        return t("manage:profile.resultKindGoal")
      case "item":
        return t("manage:profile.resultKindItem")
      case "matter":
        return t("manage:profile.resultKindMatter")
    }
  }

  return (
    <Section
      label={t("manage:profile.focusSection")}
      note={t("manage:profile.focusSectionNote", { days: PROFILE_RECENT_FOCUS_WINDOW_DAYS })}
      data-profile-derived-section
    >
      <Panel>
        <div className="flex flex-col gap-2 rounded-lg px-3 py-2.5" data-profile-focus-list>
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="type-body text-foreground">{t("manage:profile.currentFocus")}</span>
            <Badge size="sm" tone="neutral">
              {t("manage:profile.classDerived")}
            </Badge>
            <ProfileEvidencePopover
              triggerId="fact:focus"
              source={{
                kind: "derived",
                field: "focus",
                windowDays: PROFILE_RECENT_FOCUS_WINDOW_DAYS,
                computedAt: null,
              }}
            />
          </div>

          {profile.current_focus.length === 0 ? (
            <p className="type-callout text-tertiary">{t("manage:profile.currentFocusEmpty")}</p>
          ) : (
            <ul className="flex flex-col gap-1.5">
              {profile.current_focus.map((item) => (
                <li key={`${item.kind}:${item.id}`} className="flex flex-wrap items-center justify-between gap-2 type-callout">
                  <div className="flex min-w-0 flex-1 items-center gap-2">
                    <Badge size="sm" tone={item.kind === "goal" ? "info" : "neutral"}>
                      {item.kind === "goal" ? t("manage:profile.focusKindGoal") : t("manage:profile.focusKindMatter")}
                    </Badge>
                    {item.kind === "goal" ? (
                      <button
                        type="button"
                        onClick={() => go(`#/todos/${encodeURIComponent(item.id)}`)}
                        className="truncate text-left text-foreground hover:underline"
                        data-profile-focus-link={item.id}
                      >
                        {item.title}
                      </button>
                    ) : (
                      <span className="truncate text-foreground">{item.title}</span>
                    )}
                  </div>
                  {item.target_date && (
                    <span className="shrink-0 type-footnote tabular-nums text-muted-foreground">{item.target_date}</span>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>

        <div className="flex flex-col gap-2 rounded-lg px-3 py-2.5" data-profile-results-list>
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="type-body text-foreground">{t("manage:profile.recentResults")}</span>
            <Badge size="sm" tone="neutral">
              {t("manage:profile.classDerived")}
            </Badge>
            <ProfileEvidencePopover
              triggerId="fact:results"
              source={{
                kind: "derived",
                field: "results",
                windowDays: profile.recent_results.window_days,
                computedAt: profile.recent_results.computed_at,
              }}
            />
          </div>

          {profile.recent_results.items.length === 0 ? (
            <p className="type-callout text-tertiary">
              {t("manage:profile.recentResultsEmpty", { days: profile.recent_results.window_days })}
            </p>
          ) : (
            <ul className="flex flex-col gap-2">
              {profile.recent_results.items.map((item) => (
                <li key={`${item.kind}:${item.id}`} className="flex flex-col gap-1 type-callout">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex min-w-0 flex-1 items-center gap-2">
                      <Badge size="sm" tone="success">
                        {resultKindLabel(item.kind)}
                      </Badge>
                      {item.kind === "goal" ? (
                        <button
                          type="button"
                          onClick={() => go(`#/todos/${encodeURIComponent(item.id)}`)}
                          className="truncate text-left text-foreground hover:underline"
                          data-profile-result-link={item.id}
                        >
                          {item.title}
                        </button>
                      ) : item.kind === "item" ? (
                        <button
                          type="button"
                          onClick={() => go(`#/items/${encodeURIComponent(item.id)}`)}
                          className="truncate text-left text-foreground hover:underline"
                          data-profile-result-link={item.id}
                        >
                          {item.title}
                        </button>
                      ) : (
                        <span className="truncate text-foreground">{item.title}</span>
                      )}
                    </div>
                    <span className="shrink-0 type-footnote text-muted-foreground">
                      {monthDayShort(item.completed_at)}
                    </span>
                  </div>
                  {item.artifacts.length > 0 && (
                    <div className="flex flex-wrap items-center gap-1.5 pl-1">
                      {item.artifacts.map((art) => (
                        <Badge key={art.id} size="sm" tone="neutral">
                          {art.title}
                        </Badge>
                      ))}
                    </div>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>
      </Panel>
    </Section>
  )
}

export function OwnerWrittenSection({
  profile,
  busy,
  onPatchFields,
}: {
  profile: PrivateProfileView
  busy: boolean
  onPatchFields: (patch: ProfileFieldsPatch) => Promise<boolean>
}) {
  const t = useT()
  const tagLabels = {
    more: t("devices:work.tagMore"),
    remove: (tag: string) => t("shell:devices.tags.remove", { tag }),
    max: (n: number) => t("devices:work.tagMax", { n }),
    added: (xs: string[]) => t("devices:work.tagAdded", { tags: xs.join(", ") }),
    optional: t("common:picker.optional"),
  }
  const validateTag = (raw: string): true | string => {
    const trimmed = raw.trim()
    if (!trimmed) return t("manage:profile.unset")
    if (trimmed.length > PROFILE_OWNER_LINE_MAX_CHARS) {
      return t("manage:profile.tagTooLong", { max: PROFILE_OWNER_LINE_MAX_CHARS })
    }
    return true
  }

  return (
    <Section
      label={t("manage:profile.ownerWrittenSection")}
      note={t("manage:profile.ownerWrittenNote")}
      data-profile-owner-written-section
    >
      <Panel>
        <div className="flex flex-col gap-2 rounded-lg px-3 py-2.5" data-profile-owner-field="help_with">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="type-body text-foreground">{t("manage:profile.helpWith")}</span>
            <Badge size="sm" tone="success">
              {t("manage:profile.classOwnerWritten")}
            </Badge>
            <ProfileEvidencePopover
              triggerId="fact:help_with"
              source={{ kind: "owner_written", field: "help_with" }}
            />
          </div>
          <TagInput
            value={profile.help_with}
            max={PROFILE_OWNER_LINES_MAX}
            disabled={busy}
            aria-label={t("manage:profile.helpWith")}
            placeholder={t("manage:profile.helpWithPlaceholder")}
            hint={t("manage:profile.helpWithHint", {
              max: PROFILE_OWNER_LINES_MAX,
              chars: PROFILE_OWNER_LINE_MAX_CHARS,
            })}
            labels={tagLabels}
            validate={validateTag}
            onChange={(tags) => void onPatchFields({ help_with: tags })}
          />
        </div>

        <div className="flex flex-col gap-2 rounded-lg px-3 py-2.5" data-profile-owner-field="interests">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="type-body text-foreground">{t("manage:profile.interests")}</span>
            <Badge size="sm" tone="success">
              {t("manage:profile.classOwnerWritten")}
            </Badge>
            <ProfileEvidencePopover
              triggerId="fact:interests"
              source={{ kind: "owner_written", field: "interests" }}
            />
          </div>
          <TagInput
            value={profile.interests}
            max={PROFILE_OWNER_LINES_MAX}
            disabled={busy}
            aria-label={t("manage:profile.interests")}
            placeholder={t("manage:profile.interestsPlaceholder")}
            hint={t("manage:profile.interestsHint", {
              max: PROFILE_OWNER_LINES_MAX,
              chars: PROFILE_OWNER_LINE_MAX_CHARS,
            })}
            labels={tagLabels}
            validate={validateTag}
            onChange={(tags) => void onPatchFields({ interests: tags })}
          />
        </div>
      </Panel>
    </Section>
  )
}

export function DataSourcesSection({
  profile,
  busy,
  onToggleSource,
}: {
  profile: PrivateProfileView
  busy: boolean
  onToggleSource: (kind: ProfileSourceKind, sourceId: string, excluded: boolean) => Promise<void>
}) {
  const t = useT()

  const kindLabel = (kind: ProfileSourceKind) => {
    switch (kind) {
      case "channel_space":
        return t("manage:profile.sourceKindChannel")
      case "mail_connection":
        return t("manage:profile.sourceKindMail")
      case "steve_chat":
        return t("manage:profile.sourceKindChat")
    }
  }

  return (
    <Section
      label={t("manage:profile.sourcesSection")}
      note={t("manage:profile.sourcesSectionNote")}
      data-profile-sources-section
    >
      <Panel>
        {profile.data_sources.length === 0 ? (
          <Blank className="mx-2 my-1">{t("manage:profile.sourcesEmpty")}</Blank>
        ) : (
          profile.data_sources.map((src) => (
            <Row
              key={`${src.kind}:${src.source_id}`}
              title={
                <span className="flex flex-wrap items-center gap-2">
                  <span className={cn(src.excluded && "text-muted-foreground")}>{src.label}</span>
                  <Badge size="sm" tone="neutral">
                    {kindLabel(src.kind)}
                  </Badge>
                </span>
              }
              sub={t("manage:profile.sourceMessageCount", { count: src.message_count })}
              data-profile-source={`${src.kind}:${src.source_id}`}
            >
              <Switch
                size="sm"
                placement="end"
                aria-label={src.label}
                checked={!src.excluded}
                disabled={busy}
                onChange={(e) => void onToggleSource(src.kind, src.source_id, !e.currentTarget.checked)}
                data-profile-source-switch={`${src.kind}:${src.source_id}`}
              />
            </Row>
          ))
        )}
      </Panel>
    </Section>
  )
}
