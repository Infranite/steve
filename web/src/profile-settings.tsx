/* 设置 · 我的 · 个人资料 (#/settings/profile, #1208 Private Owner Profile).
 *
 * Combines the workspace contact card (`GET /me/contact`), the user's single global time zone setting
 * (`UserTimezoneControl`), and the derived, strictly private owner profile (`GET /api/me/profile`).
 * Preserves the exact `"party"`-scoped SSE invalidation contract verified by `settings-panes.browser.mjs`. */
import { useEffect, useRef, useState } from "react"
import { ContactRoundIcon } from "lucide-react"
import { Trans } from "react-i18next"
import { memberActor } from "@/actor"
import { nameOf, people, type Attr, type Contact } from "@/api/people"
import {
  profileApi,
  type PrivateProfileView,
  type ProfileFieldsPatch,
  type ProfileLinePatch,
  type ProfileLineSection,
  type ProfileSourceKind,
} from "@/api/profile"
import { ActorAvatar } from "@/components/actor-avatar"
import { Badge } from "@/components/affect/badge-clean"
import { Button } from "@/components/ui/button"
import { TextField } from "@/components/ui/input"
import { useHubQuery } from "@/data/use-hub-query"
import { useT } from "@/i18n"
import { useMe } from "@/mine"
import { AvatarEdit } from "@/people/avatar-edit"
import { act } from "@/people/common"
import { ProfileEvidencePopover } from "@/profile/evidence-popover"
import {
  DataSourcesSection,
  FocusAndResultsSection,
  OwnerWrittenSection,
  PrivateProfileHeaderCard,
  ScheduleAndLanguagesSection,
  synthesisStatusLabel,
  WorkIdentitySection,
} from "@/profile/facts-sections"
import { SynthesizedProfileSection } from "@/profile/synthesized-section"
import { SetSelect } from "@/settings-controls"
import { ScopeHint } from "@/settings-shell"
import { currentWorkspaceRole, isWorkspaceOwnerRole, st, toast, useShellStore, useUserTimezone } from "@/store"
import { UserTimezoneControl } from "@/timezone"
import { Chevron, Loading, Meta, Notice, Panel, Row, Section, Tile, go } from "@/ui"

const LANG_UNSET = "__unset__"
const BUILTIN_LANG_CODES = ["zh-CN", "en"] as const

function latestAttr(c: Contact | undefined, key: string): Attr | undefined {
  return c?.attrs.find((a) => a.key === key && a.status !== "stale")
}

function InlineProfileTextRow({
  contactId,
  attrKey,
  attr,
  title,
  sub,
  wsName,
  onSaved,
}: {
  contactId: string
  attrKey: "call" | "call_external"
  attr?: Attr
  title: string
  sub: string
  wsName?: string
  onSaved: () => void
}) {
  const t = useT()
  const [editing, setEditing] = useState(false)
  const [draft, setDraft] = useState(attr?.value ?? "")
  const [busy, setBusy] = useState(false)
  const current = attr?.value ?? ""

  const start = () => {
    setDraft(current)
    setEditing(true)
  }

  const cancel = () => {
    setDraft(current)
    setEditing(false)
  }

  const commit = async () => {
    const next = draft.trim()
    if (!next || next === current) {
      setEditing(false)
      return
    }
    setBusy(true)
    const ok = attr
      ? await act(people.patchAttr(attr.id, { value: next, status: "confirmed" }), t("common:state.saved"))
      : await act(people.addAttr(contactId, { key: attrKey, label: title, value: next }), t("common:state.saved"))
    setBusy(false)
    if (ok) {
      setEditing(false)
      onSaved()
    }
  }

  return (
    <Row
      title={title}
      sub={
        <span className="flex flex-col gap-1">
          <span>{sub}</span>
          {wsName && <ScopeHint kind="ws">{t("manage:profile.wsOnly", { ws: wsName })}</ScopeHint>}
        </span>
      }
      className="max-sm:flex-col max-sm:items-stretch max-sm:gap-2"
      data-profile-field={attrKey}
    >
      {editing ? (
        <form
          className="flex flex-wrap items-center gap-1.5"
          onSubmit={(e) => {
            e.preventDefault()
            void commit()
          }}
        >
          <TextField
            size="sm"
            autoFocus
            value={draft}
            maxLength={120}
            disabled={busy}
            aria-label={title}
            className="w-48 max-w-full"
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.preventDefault()
                e.stopPropagation()
                cancel()
              }
            }}
            data-profile-input={attrKey}
          />
          <Button size="xs" type="submit" disabled={busy || !draft.trim()} data-profile-save={attrKey}>
            {t("common:action.save")}
          </Button>
          <Button size="xs" type="button" variant="ghost" disabled={busy} onClick={cancel}>
            {t("common:action.cancel")}
          </Button>
        </form>
      ) : (
        <span className="flex items-center gap-2">
          <span className={current ? "type-callout text-foreground" : "type-callout text-tertiary"} data-profile-value={attrKey}>
            {current || t("manage:profile.unset")}
          </span>
          <Button size="xs" variant="ghost" className="text-muted-foreground hover:text-foreground" onClick={start} data-profile-edit={attrKey}>
            {current ? t("manage:profile.change") : t("people:contact.fill")}
          </Button>
        </span>
      )}
    </Row>
  )
}

export function ProfileSettingsPane() {
  useShellStore()
  const t = useT()
  const me = useMe()
  const tz = useUserTimezone()
  const avatarWrapRef = useRef<HTMLDivElement>(null)
  const knownTargetId = me?.party_id ?? st.me?.party_id ?? null
  const contactIdRef = useRef<string | null>(knownTargetId)
  const partyEventFilter = (e: { type: string; id?: string }) => {
    if (e.type !== "party") return false
    const targetId = contactIdRef.current ?? st.me?.party_id ?? null
    return targetId !== null && e.id === targetId
  }

  const { data: contact, error, loading, reload } = useHubQuery(
    ["people", "contact", "me"],
    () => people.contact("me"),
    {
      events: ["party"],
      filter: partyEventFilter,
    },
  )
  contactIdRef.current = contact?.id ?? knownTargetId

  const profileQuery = useHubQuery(
    ["profile", "me"],
    () => profileApi.get(),
    {
      events: ["party"],
      filter: partyEventFilter,
    },
  )

  const [langBusy, setLangBusy] = useState(false)
  const [profileBusy, setProfileBusy] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const busyRef = useRef(false)

  const prevTzRef = useRef<string | undefined>(tz?.effective)
  const reloadProfile = profileQuery.reload
  useEffect(() => {
    const cur = tz?.effective
    if (prevTzRef.current !== undefined && cur && prevTzRef.current !== cur) {
      void reloadProfile()
    }
    prevTzRef.current = cur
  }, [tz?.effective, reloadProfile])

  useEffect(() => {
    const focusTz = () => {
      if (!location.hash.includes("focus=timezone")) return
      const el = document.querySelector<HTMLElement>("[data-me-timezone]")
      el?.scrollIntoView({ behavior: "smooth", block: "center" })
      el?.querySelector<HTMLElement>("[data-me-timezone-select]")?.focus()
    }
    focusTz()
    window.addEventListener("hashchange", focusTz)
    return () => window.removeEventListener("hashchange", focusTz)
  }, [loading])

  const mutateProfile = async (
    run: () => Promise<PrivateProfileView>,
    successMsg?: string,
  ): Promise<boolean> => {
    if (busyRef.current) return false
    busyRef.current = true
    setProfileBusy(true)
    try {
      const next = await act(run(), successMsg)
      if (!next) return false
      profileQuery.set(next)
      return true
    } finally {
      busyRef.current = false
      setProfileBusy(false)
    }
  }

  const handlePatchFields = async (patch: ProfileFieldsPatch): Promise<boolean> => {
    const ok = await mutateProfile(() => profileApi.patchFields(patch), t("common:state.saved"))
    if (ok && patch.name !== undefined) void reload()
    return ok
  }

  const handleCreateLine = (section: ProfileLineSection, text: string) =>
    mutateProfile(() => profileApi.createLine({ section, text }), t("common:state.saved"))

  const handlePatchLine = (entryId: string, body: ProfileLinePatch) =>
    mutateProfile(() => profileApi.patchLine(entryId, body), t("common:state.saved"))

  const handleDeleteLine = (entryId: string) =>
    mutateProfile(() => profileApi.deleteLine(entryId), t("common:state.saved"))

  const handleApplyProposal = (revisionId: string) =>
    mutateProfile(() => profileApi.applyProposal(revisionId), t("common:state.saved"))

  const handleDismissProposal = (revisionId: string) =>
    mutateProfile(() => profileApi.dismissProposal(revisionId), t("common:state.saved"))

  const handleRevertRevision = async (revisionId: string) => {
    await mutateProfile(() => profileApi.revertRevision(revisionId), t("common:state.saved"))
  }

  const handleToggleSource = async (kind: ProfileSourceKind, sourceId: string, excluded: boolean) => {
    await mutateProfile(() => profileApi.putSources({ kind, source_id: sourceId, excluded }), t("common:state.saved"))
  }

  const handleRefreshProfile = async () => {
    if (busyRef.current) return
    busyRef.current = true
    setRefreshing(true)
    setProfileBusy(true)
    try {
      const res = await act(profileApi.refresh({ include_synthesis: true }))
      if (!res) return
      profileQuery.set(res.profile)
      toast(
        t("manage:profile.updatedToast", {
          facts: res.facts_updated,
          status: synthesisStatusLabel(t, res.synthesis_status),
        }),
      )
    } finally {
      busyRef.current = false
      setProfileBusy(false)
      setRefreshing(false)
    }
  }

  const wsName = st.workspace?.name
  const wsRole = currentWorkspaceRole()
  const roles: string[] = []
  if (me?.login) roles.push(me.login)
  if (me?.email) roles.push(me.email)
  if (st.owner) roles.push(t("core:sidebar.role.hubAdmin"))
  if (isWorkspaceOwnerRole(wsRole)) {
    roles.push(wsName ? t("core:sidebar.role.wsOwner", { ws: wsName }) : t("core:sidebar.role.owner"))
  } else if (wsRole === "member") {
    roles.push(wsName ? t("core:sidebar.role.wsMember", { ws: wsName }) : t("core:sidebar.role.member"))
  }

  const profile = profileQuery.data
  const displayName = profile?.name.value || (contact ? nameOf(contact) : (me?.name || st.me?.name || t("views:more.me")))
  const callAttr = latestAttr(contact, "call")
  const extAttr = latestAttr(contact, "call_external")
  const langAttr = latestAttr(contact, "lang")
  const langVal = langAttr?.value?.trim() || ""
  const builtinLangs = BUILTIN_LANG_CODES.map((code) => t(`common:lang.${code}`))
  const langOptions: { v: string; l: string }[] = [
    { v: LANG_UNSET, l: t("manage:profile.langAuto") },
    ...builtinLangs.map((l) => ({ v: l, l })),
    ...(langVal && !builtinLangs.includes(langVal) ? [{ v: langVal, l: langVal }] : []),
  ]

  const saveLang = async (next: string) => {
    if (!contact || langBusy) return
    setLangBusy(true)
    if (next === LANG_UNSET) {
      if (langAttr) {
        const ok = await act(people.deleteAttr(langAttr.id), t("common:state.saved"))
        if (ok) {
          void reload()
          void profileQuery.reload()
        }
      }
    } else if (langAttr) {
      const ok = await act(people.patchAttr(langAttr.id, { value: next, status: "confirmed" }), t("common:state.saved"))
      if (ok) {
        void reload()
        void profileQuery.reload()
      }
    } else {
      const ok = await act(people.addAttr(contact.id, { key: "lang", label: t("manage:profile.lang"), value: next }), t("common:state.saved"))
      if (ok) {
        void reload()
        void profileQuery.reload()
      }
    }
    setLangBusy(false)
  }

  const triggerAvatar = () => {
    const btn = avatarWrapRef.current?.querySelector<HTMLButtonElement>("[data-avatar-edit]")
    btn?.click()
  }

  return (
    <div className="flex flex-col gap-8" data-profile-settings>
      {/* Identity & avatar card */}
      <Panel>
        <div className="flex flex-wrap items-center gap-4 px-4 py-4" data-profile-card>
          <div ref={avatarWrapRef} className="shrink-0">
            {contact ? (
              <AvatarEdit c={contact} size={56} onChanged={() => void reload()} />
            ) : (
              <ActorAvatar actor={me ? memberActor(me, true) : { kind: "person", name: displayName }} size={56} tooltip={false} />
            )}
          </div>
          <div className="min-w-0 flex-1 space-y-1">
            <div className="truncate type-title text-foreground">{displayName}</div>
            {roles.length > 0 && (
              <Meta className="type-footnote text-muted-foreground">
                {roles.map((r) => <span key={r}>{r}</span>)}
              </Meta>
            )}
            {wsName && <ScopeHint kind="ws">{t("manage:profile.avatarScope", { ws: wsName })}</ScopeHint>}
          </div>
          {contact && (
            <Button size="sm" variant="outline" onClick={triggerAvatar} data-profile-avatar-btn>
              {t("manage:profile.changeAvatar")}
            </Button>
          )}
        </div>
      </Panel>

      {/* Private profile summary, Bot prompt preview, directory/computed/synthesized/derived sections */}
      {profileQuery.loading && !profile ? (
        <Loading />
      ) : profile ? (
        <>
          <PrivateProfileHeaderCard
            profile={profile}
            refreshing={refreshing}
            busy={profileBusy}
            onRefresh={() => void handleRefreshProfile()}
          />
          <WorkIdentitySection
            profile={profile}
            busy={profileBusy}
            onPatchFields={handlePatchFields}
          />
        </>
      ) : profileQuery.error ? (
        <Notice tone="attention" role="alert" data-profile-private-error>
          {t("manage:profile.loadFailed", { error: profileQuery.error.message })}
        </Notice>
      ) : null}

      {/* Single global time zone control */}
      <Section label={t("manage:profile.tzSection")} note={t("manage:profile.tzNote")}>
        <Panel>
          <Row
            title={
              <span className="flex flex-wrap items-center gap-1.5">
                <span>{t("manage:profile.tzTitle")}</span>
                <Badge size="sm" tone="neutral">
                  {t("manage:profile.classDeterministic")}
                </Badge>
                {profile && (
                  <ProfileEvidencePopover
                    triggerId="fact:timezone"
                    source={{
                      kind: "deterministic",
                      field: "timezone",
                      origin: profile.timezone.configured ? "owner_explicit" : null,
                      overridden: profile.timezone.configured,
                      sourceLabel: profile.timezone.iana,
                      updatedAt: null,
                    }}
                  />
                )}
              </span>
            }
            sub={
              <span className="flex flex-col gap-1">
                {profile?.timezone.local_time && (
                  <span className="text-foreground" data-profile-tz-local>
                    {t("manage:profile.tzLiveLocal", { time: profile.timezone.local_time })}
                  </span>
                )}
                <ScopeHint kind="user">{t("manage:profile.allWs")}</ScopeHint>
              </span>
            }
            className="flex-col items-stretch gap-3 [&>[data-slot=item-actions]]:w-full"
          >
            <UserTimezoneControl hideScopeNote />
          </Row>
        </Panel>
      </Section>

      {profile && (
        <>
          <ScheduleAndLanguagesSection
            profile={profile}
            busy={profileBusy}
            onPatchFields={handlePatchFields}
          />
          <SynthesizedProfileSection
            section="overview"
            label={t("manage:profile.synthesisWhoSection")}
            note={t("manage:profile.synthesisWhoNote")}
            lines={profile.who_i_am}
            canEditMemory={profile.can_edit_memory}
            busy={profileBusy}
            onCreateLine={handleCreateLine}
            onPatchLine={handlePatchLine}
            onDeleteLine={handleDeleteLine}
            onApplyProposal={handleApplyProposal}
            onDismissProposal={handleDismissProposal}
            onRevertRevision={handleRevertRevision}
          />
          <SynthesizedProfileSection
            section="preference"
            label={t("manage:profile.synthesisCommSection")}
            note={t("manage:profile.synthesisCommNote")}
            lines={profile.how_i_communicate}
            canEditMemory={profile.can_edit_memory}
            busy={profileBusy}
            onCreateLine={handleCreateLine}
            onPatchLine={handlePatchLine}
            onDeleteLine={handleDeleteLine}
            onApplyProposal={handleApplyProposal}
            onDismissProposal={handleDismissProposal}
            onRevertRevision={handleRevertRevision}
          />
          <SynthesizedProfileSection
            section="rule"
            label={t("manage:profile.synthesisRulesSection")}
            note={t("manage:profile.synthesisRulesNote")}
            lines={profile.rules}
            canEditMemory={profile.can_edit_memory}
            busy={profileBusy}
            onCreateLine={handleCreateLine}
            onPatchLine={handlePatchLine}
            onDeleteLine={handleDeleteLine}
            onApplyProposal={handleApplyProposal}
            onDismissProposal={handleDismissProposal}
            onRevertRevision={handleRevertRevision}
          />
          <FocusAndResultsSection profile={profile} />
          <OwnerWrittenSection
            profile={profile}
            busy={profileBusy}
            onPatchFields={handlePatchFields}
          />
          <DataSourcesSection
            profile={profile}
            busy={profileBusy}
            onToggleSource={handleToggleSource}
          />
        </>
      )}

      {/* Address & language (per-workspace contact card facts) */}
      {loading && !contact ? (
        <Loading />
      ) : contact ? (
        <Section label={t("manage:profile.addressSection")} note={t("manage:profile.addressNote")}>
          <Panel>
            <InlineProfileTextRow
              contactId={contact.id}
              attrKey="call"
              attr={callAttr}
              title={t("manage:profile.call")}
              sub={t("manage:profile.callSub")}
              wsName={wsName}
              onSaved={() => {
                void reload()
                void profileQuery.reload()
              }}
            />
            <InlineProfileTextRow
              contactId={contact.id}
              attrKey="call_external"
              attr={extAttr}
              title={t("manage:profile.callExternal")}
              sub={t("manage:profile.callExternalSub")}
              wsName={wsName}
              onSaved={() => {
                void reload()
                void profileQuery.reload()
              }}
            />
            <Row
              title={t("manage:profile.lang")}
              sub={
                <span className="flex flex-col gap-1">
                  <span>
                    <Trans
                      t={t}
                      i18nKey="manage:profile.langSub"
                      components={{ a: <a href="#/settings/look" className="steve-link" /> }}
                    />
                  </span>
                  {wsName && <ScopeHint kind="ws">{t("manage:profile.wsOnly", { ws: wsName })}</ScopeHint>}
                </span>
              }
              className="max-sm:flex-col max-sm:items-stretch max-sm:gap-2"
              data-profile-field="lang"
            >
              <SetSelect
                testId="profile-lang"
                label={t("manage:profile.lang")}
                value={langVal || LANG_UNSET}
                disabled={langBusy}
                options={langOptions}
                onChange={(v) => void saveLang(v)}
              />
            </Row>
          </Panel>
        </Section>
      ) : error ? (
        <Notice tone="attention" role="alert">
          {t("manage:profile.loadFailed", { error: error.message })}
        </Notice>
      ) : null}

      {/* Link to the full contact card for secondary facts, linked accounts and memories */}
      <Panel>
        <Row
          icon={<Tile I={ContactRoundIcon} />}
          title={t("manage:profile.fullCard")}
          sub={t("manage:profile.fullCardSub")}
          onClick={() => go("#/contacts/me")}
          data-profile-full-card
        >
          <Chevron />
        </Row>
      </Panel>
    </div>
  )
}
