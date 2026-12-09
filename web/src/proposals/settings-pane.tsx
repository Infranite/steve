import { useEffect, useMemo, useState } from "react"
import { proposalsApi, type ProposalFilterRuleView, type ProposalSettingsView } from "@/api/proposals"
import { AlertDialog } from "@/components/affect/dialog-clean"
import { NumberInput } from "@/components/affect/number-input-clean"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Select, type SelectOption } from "@/components/affect/select-clean"
import { Switch } from "@/components/affect/switch-clean"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useHubQuery } from "@/data/use-hub-query"
import type { ProposalFilterRuleKind, ProposalWeeklyCapMode } from "@/gen"
import { useT } from "@/i18n"
import {
  DEFAULT_AUTO_ARCHIVE_DAYS,
  DEFAULT_REPETITION_WAKE_THRESHOLD,
  DEFAULT_WEEKLY_AUTO_CAP,
  MAX_AUTO_ARCHIVE_DAYS,
  MAX_REPETITION_WAKE_THRESHOLD,
  MAX_WEEKLY_AUTO_CAP,
  MIN_AUTO_ARCHIVE_DAYS,
  MIN_REPETITION_WAKE_THRESHOLD,
  MIN_WEEKLY_AUTO_CAP,
} from "@/proposals/constants"
import { toast } from "@/store"
import { Empty, go, Loading, Panel, Section } from "@/ui"
import { ruleKindLabel } from "./shared"

const PROPOSAL_EVENTS = ["proposal"] as const

const RULE_KINDS: ProposalFilterRuleKind[] = [
  "exclude_source_kind",
  "exclude_project",
  "exclude_proposer",
  "exclude_maintenance_review",
  "auto_archive_tag",
]

export function ProposalsSettingsPane() {
  const t = useT()
  const settingsQuery = useHubQuery<ProposalSettingsView>(
    ["proposals-settings"],
    (signal) => proposalsApi.settingsGet(signal),
    { events: PROPOSAL_EVENTS },
  )
  const rulesQuery = useHubQuery<{ rules: ProposalFilterRuleView[] }>(
    ["proposals-filter-rules"],
    (signal) => proposalsApi.filterRules(signal),
    { events: PROPOSAL_EVENTS },
  )

  const saved = settingsQuery.data

  const [capMode, setCapMode] = useState<ProposalWeeklyCapMode>("limit")
  const [capLimit, setCapLimit] = useState<number>(DEFAULT_WEEKLY_AUTO_CAP)
  const [capRawInvalid, setCapRawInvalid] = useState(false)
  const [digestEnabled, setDigestEnabled] = useState(true)
  const [archiveDays, setArchiveDays] = useState<number>(DEFAULT_AUTO_ARCHIVE_DAYS)
  const [repeatThreshold, setRepeatThreshold] = useState<number>(DEFAULT_REPETITION_WAKE_THRESHOLD)
  const [confirmOpen, setConfirmOpen] = useState(false)
  const [saving, setSaving] = useState(false)
  const [savedAuditHint, setSavedAuditHint] = useState(false)

  const [ruleKind, setRuleKind] = useState<ProposalFilterRuleKind>("exclude_source_kind")
  const [ruleTarget, setRuleTarget] = useState("")
  const [ruleReason, setRuleReason] = useState("")
  const [ruleBusy, setRuleBusy] = useState(false)

  useEffect(() => {
    if (!saved) return
    setCapMode(saved.weekly_cap_mode)
    setCapLimit(saved.weekly_cap_limit || DEFAULT_WEEKLY_AUTO_CAP)
    setCapRawInvalid(false)
    setDigestEnabled(saved.weekly_digest_enabled)
    setArchiveDays(saved.auto_archive_days || DEFAULT_AUTO_ARCHIVE_DAYS)
    setRepeatThreshold(saved.repetition_wake_threshold || DEFAULT_REPETITION_WAKE_THRESHOLD)
  }, [
    saved?.auto_archive_days,
    saved?.repetition_wake_threshold,
    saved?.revision,
    saved?.weekly_cap_limit,
    saved?.weekly_cap_mode,
    saved?.weekly_digest_enabled,
  ])

  const ruleOptions: SelectOption[] = useMemo(
    () => RULE_KINDS.map((k) => ({ value: k, label: ruleKindLabel(k, t) })),
    [t],
  )

  const isLimitValid =
    capMode !== "limit" ||
    (!capRawInvalid &&
      Number.isInteger(capLimit) &&
      capLimit >= MIN_WEEKLY_AUTO_CAP &&
      capLimit <= MAX_WEEKLY_AUTO_CAP)

  const capError =
    capMode === "limit" && !isLimitValid
      ? t("proposals:settings.capInvalid", {
          min: MIN_WEEKLY_AUTO_CAP,
          max: MAX_WEEKLY_AUTO_CAP,
        })
      : undefined

  const capChanged =
    !!saved &&
    (capMode !== saved.weekly_cap_mode ||
      (capMode === "limit" && capLimit !== saved.weekly_cap_limit))

  const dirty =
    !!saved &&
    (capChanged ||
      digestEnabled !== saved.weekly_digest_enabled ||
      archiveDays !== saved.auto_archive_days ||
      repeatThreshold !== saved.repetition_wake_threshold)

  const diffText = useMemo(() => {
    if (!saved) return ""
    if (saved.weekly_cap_mode === "limit" && capMode === "limit") {
      return t("proposals:settings.confirmDiffLimitToLimit", {
        before: saved.weekly_cap_limit,
        after: capLimit,
      })
    }
    if (saved.weekly_cap_mode === "unlimited" && capMode === "limit") {
      return t("proposals:settings.confirmDiffUnlimitedToLimit", {
        after: capLimit,
      })
    }
    return t("proposals:settings.confirmDiffToUnlimited", {
      before: saved.weekly_cap_limit,
    })
  }, [capLimit, capMode, saved, t])

  const persistSettings = async () => {
    if (!saved || !isLimitValid) return
    setSaving(true)
    try {
      await proposalsApi.settingsUpdate({
        weekly_cap_mode: capMode,
        weekly_cap_limit: capMode === "limit" ? capLimit : saved.weekly_cap_limit,
        weekly_digest_enabled: digestEnabled,
        auto_archive_days: archiveDays,
        repetition_wake_threshold: repeatThreshold,
        expected_revision: saved.revision,
      })
      toast(t("proposals:settings.savedToast"))
      setSavedAuditHint(true)
      setConfirmOpen(false)
      await settingsQuery.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setSaving(false)
    }
  }

  const handleSaveClick = () => {
    if (!dirty || !isLimitValid) return
    if (capChanged) {
      setConfirmOpen(true)
      return
    }
    void persistSettings()
  }

  const ruleTargetRequired = ruleKind !== "exclude_maintenance_review"

  const handleAddRule = async () => {
    const target = ruleTarget.trim()
    if (ruleTargetRequired && !target) return
    setRuleBusy(true)
    try {
      await proposalsApi.addFilterRule({
        rule_kind: ruleKind,
        target_value: target,
        reason: ruleReason.trim(),
      })
      setRuleTarget("")
      setRuleReason("")
      await rulesQuery.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setRuleBusy(false)
    }
  }

  const handleDeleteRule = async (id: string) => {
    setRuleBusy(true)
    try {
      await proposalsApi.deleteFilterRule(id)
      await rulesQuery.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setRuleBusy(false)
    }
  }

  if (settingsQuery.loading && !saved) return <Loading />
  if (settingsQuery.error && !saved) {
    return <Empty compact title={t("proposals:page.loadFailed", { error: settingsQuery.error.message })} />
  }

  const rules = rulesQuery.data?.rules ?? []

  return (
    <div className="flex flex-col gap-6" data-proposals-settings-pane>
      <Section
        label={t("proposals:settings.capTitle")}
        note={t("proposals:settings.capSub")}
        data-proposal-cap-settings
      >
        <Panel>
          <div className="flex flex-col gap-4 p-3">
          <div className="flex flex-col gap-2">
            <SegmentedControl<ProposalWeeklyCapMode>
              value={capMode}
              onChange={(mode) => {
                setCapMode(mode)
                setCapRawInvalid(false)
              }}
              data={{ "data-proposal-cap-mode": capMode }}
              options={[
                {
                  value: "unlimited",
                  label: t("proposals:settings.modeUnlimited"),
                  data: { "data-cap-mode": "unlimited" },
                },
                {
                  value: "limit",
                  label: t("proposals:settings.modeLimit"),
                  data: { "data-cap-mode": "limit" },
                },
              ]}
            />
            <p className="type-footnote text-muted-foreground">
              {capMode === "unlimited"
                ? t("proposals:settings.modeUnlimitedSub")
                : t("proposals:settings.modeLimitSub")}
            </p>
          </div>

          {capMode === "limit" && (
            <NumberInput
              label={t("proposals:settings.capCountLabel")}
              value={capLimit}
              min={MIN_WEEKLY_AUTO_CAP}
              max={MAX_WEEKLY_AUTO_CAP}
              step={1}
              unit={t("proposals:settings.capUnit")}
              error={capError}
              data-proposal-cap-input
              onInput={(e) => {
                const raw = e.currentTarget.value.trim()
                if (!raw || !/^\d+$/.test(raw)) {
                  setCapRawInvalid(true)
                  return
                }
                const numVal = Number(raw)
                if (numVal < MIN_WEEKLY_AUTO_CAP || numVal > MAX_WEEKLY_AUTO_CAP) {
                  setCapRawInvalid(true)
                } else {
                  setCapRawInvalid(false)
                  setCapLimit(numVal)
                }
              }}
              onValueChange={(v) => {
                if (v == null || !Number.isInteger(v) || v < MIN_WEEKLY_AUTO_CAP || v > MAX_WEEKLY_AUTO_CAP) {
                  setCapRawInvalid(true)
                } else {
                  setCapRawInvalid(false)
                  setCapLimit(v)
                }
              }}
            />
          )}

          <div className="flex flex-wrap items-center justify-between gap-3 pt-1">
            {savedAuditHint ? (
              <button
                type="button"
                onClick={() => go("#/proposals/audit")}
                className="type-footnote text-blue hover:underline"
                data-proposal-settings-audit-link
              >
                {t("proposals:settings.savedUndoHint")}
              </button>
            ) : (
              <span />
            )}
            <Button
              size="sm"
              disabled={!dirty || !isLimitValid || saving}
              data-proposal-settings-save
              onClick={handleSaveClick}
            >
              {t("proposals:settings.capDirtySave")}
            </Button>
          </div>
          </div>
        </Panel>
      </Section>

      <Section label={t("proposals:settings.automationTitle")}>
        <Panel>
          <div className="flex flex-col gap-4 p-3">
          <Switch
            checked={digestEnabled}
            onChange={(e) => setDigestEnabled(e.currentTarget.checked)}
            placement="end"
            label={t("proposals:settings.digestLabel")}
            description={t("proposals:settings.digestSub")}
            data-proposal-digest-switch
          />
          <div className="grid gap-4 sm:grid-cols-2">
            <NumberInput
              label={t("proposals:settings.archiveDaysLabel", {
                min: MIN_AUTO_ARCHIVE_DAYS,
                max: MAX_AUTO_ARCHIVE_DAYS,
              })}
              value={archiveDays}
              min={MIN_AUTO_ARCHIVE_DAYS}
              max={MAX_AUTO_ARCHIVE_DAYS}
              step={1}
              onValueChange={(v) => {
                if (v != null && Number.isInteger(v)) setArchiveDays(v)
              }}
            />
            <NumberInput
              label={t("proposals:settings.repeatThresholdLabel", {
                min: MIN_REPETITION_WAKE_THRESHOLD,
                max: MAX_REPETITION_WAKE_THRESHOLD,
              })}
              value={repeatThreshold}
              min={MIN_REPETITION_WAKE_THRESHOLD}
              max={MAX_REPETITION_WAKE_THRESHOLD}
              step={1}
              onValueChange={(v) => {
                if (v != null && Number.isInteger(v)) setRepeatThreshold(v)
              }}
            />
          </div>
          </div>
        </Panel>
      </Section>

      <Section label={t("proposals:settings.rulesTitle")}>
        <Panel>
          <div className="flex flex-col gap-3 p-3">
          {rules.length === 0 ? (
            <p className="type-footnote text-muted-foreground">{t("proposals:settings.rulesEmpty")}</p>
          ) : (
            <ul className="flex flex-col divide-y divide-border/60">
              {rules.map((r) => (
                <li key={r.id} className="flex items-center justify-between gap-3 py-2 text-sm">
                  <div className="min-w-0 flex-1">
                    <div className="truncate font-medium text-foreground">
                      {ruleKindLabel(r.rule_kind, t)} · <span className="font-mono">{r.target_value}</span>
                    </div>
                    {r.reason && (
                      <div className="truncate type-footnote text-muted-foreground">{r.reason}</div>
                    )}
                  </div>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={ruleBusy}
                    onClick={() => void handleDeleteRule(r.id)}
                  >
                    {t("proposals:settings.ruleRemove")}
                  </Button>
                </li>
              ))}
            </ul>
          )}

          <div className="grid gap-2 pt-2 sm:grid-cols-[12rem_minmax(0,1fr)_minmax(0,1fr)_auto]">
            <Select
              value={ruleKind}
              options={ruleOptions}
              onChange={(v) => setRuleKind(v as ProposalFilterRuleKind)}
              size="sm"
            />
            <Input
              value={ruleTarget}
              onChange={(e) => setRuleTarget(e.target.value)}
              placeholder={t("proposals:settings.ruleTargetPlaceholder")}
            />
            <Input
              value={ruleReason}
              onChange={(e) => setRuleReason(e.target.value)}
              placeholder={t("proposals:settings.ruleReasonPlaceholder")}
            />
            <Button
              size="sm"
              variant="outline"
              disabled={ruleBusy || (ruleTargetRequired && !ruleTarget.trim())}
              onClick={() => void handleAddRule()}
            >
              {t("proposals:settings.ruleAdd")}
            </Button>
          </div>
          </div>
        </Panel>
      </Section>

      <AlertDialog
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        title={t("proposals:settings.confirmTitle")}
        description={diffText}
        confirmLabel={t("proposals:settings.confirmApply")}
        cancelLabel={t("common:action.cancel")}
        onConfirm={persistSettings}
        data-proposal-cap-confirm
      >
        <p className="type-callout text-muted-foreground">
          {capMode === "limit"
            ? t("proposals:settings.confirmImpactLimit")
            : t("proposals:settings.confirmImpactUnlimited")}
        </p>
      </AlertDialog>
    </div>
  )
}
