import { useState } from "react"
import { useMutation, useQuery } from "@tanstack/react-query"
import { HandIcon, ShieldAlertIcon, ShieldCheckIcon, ShieldOffIcon, SparklesIcon } from "lucide-react"
import { approvalApi } from "@/api/approval"
import { AutonomyChoice } from "@/components/affect/agent-permissions"
import { Badge, type BadgeTone } from "@/components/affect/badge-clean"
import { Button } from "@/components/affect/button-clean"
import { Checkbox } from "@/components/affect/checkbox-clean"
import { AlertDialog } from "@/components/affect/dialog-clean"
import { Select } from "@/components/affect/select-clean"
import { Switch } from "@/components/affect/switch-clean"
import { HarnessMark } from "@/components/harness-mark"
import { qc, scopeKey } from "@/data/sync"
import { useHubQuery } from "@/data/use-hub-query"
import type {
  ApprovalMode,
  DelegatedApprovalCategories,
  DelegatedApprovalCategory,
  DelegatedApprovalOutcome,
  PermissionHarnessSupport,
  PreauthorizedActionClass,
  RoutinePreauthorizations,
} from "@/gen"
import { useT } from "@/i18n"
import { toast, useHubEvents } from "@/store"

function HarnessMatrix({ harnesses }: { harnesses: PermissionHarnessSupport[] }) {
  const t = useT()
  if (harnesses.length === 0) {
    return (
      <p className="px-1 type-footnote text-muted-foreground" data-permission-harnesses-empty>
        {t("core:approval.harnessesEmpty")}
      </p>
    )
  }
  return (
    <div className="overflow-x-auto rounded-lg border border-border/60 bg-card" data-permission-harnesses>
      <table className="w-full border-collapse text-left type-footnote">
        <thead>
          <tr className="border-b border-border/60 text-muted-foreground">
            <th className="px-3 py-2 font-medium">{t("core:approval.tableHarness")}</th>
            <th className="px-3 py-2 font-medium">{t("core:approval.levels.auto.name")}</th>
            <th className="px-3 py-2 font-medium">{t("core:approval.levels.full_access.name")}</th>
          </tr>
        </thead>
        <tbody className="divide-y divide-border/50">
          {harnesses.map((h) => (
            <tr key={h.id} data-permission-harness={h.id}>
              <td className="px-3 py-2 font-medium text-foreground">
                <span className="inline-flex items-center gap-1.5">
                  <HarnessMark harness={h.id} className="size-3.5 shrink-0" />
                  <span>{h.name}</span>
                  {!h.nested_sandbox && (
                    <span className="rounded bg-attention/10 px-1.5 py-0.5 text-[11px] font-normal text-attention" data-outside-sandbox>
                      {t("core:approval.outsideSandboxTag")}
                    </span>
                  )}
                </span>
              </td>
              <td className="px-3 py-2 text-muted-foreground" data-harness-auto={h.auto ? "yes" : "no"}>
                {h.auto ? (
                  <span className="text-foreground">
                    {t("core:approval.supported")}
                    {h.auto_mode && <span className="ml-1 font-mono text-[11px] text-muted-foreground">({h.auto_mode})</span>}
                  </span>
                ) : t("core:approval.notSupported")}
              </td>
              <td className="px-3 py-2 text-muted-foreground" data-harness-full-access={h.full_access ? "yes" : "no"}>
                {h.full_access ? (
                  <span className="text-foreground">
                    {t("core:approval.supported")}
                    {h.full_access_mode && <span className="ml-1 font-mono text-[11px] text-muted-foreground">({h.full_access_mode})</span>}
                  </span>
                ) : t("core:approval.notSupported")}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

const ROUTINE_PREAUTHORIZED_CLASSES: readonly PreauthorizedActionClass[] = [
  "public_repo_push",
  "plugin_repo_merge",
  "plugin_install",
]

function RoutinePreauthorizationsPanel({
  preauthorized,
  editable,
  pending,
  onToggle,
}: {
  preauthorized: RoutinePreauthorizations
  editable: boolean
  pending: boolean
  onToggle: (next: RoutinePreauthorizations) => void
}) {
  const t = useT()
  const enabledCount = ROUTINE_PREAUTHORIZED_CLASSES.filter((cls) => preauthorized[cls]).length
  const totalCount = ROUTINE_PREAUTHORIZED_CLASSES.length
  const statusTone: BadgeTone =
    enabledCount === totalCount ? "success" : enabledCount > 0 ? "warning" : "neutral"
  return (
    <div
      className="flex flex-col gap-3 rounded-lg border border-border/60 bg-card p-3.5"
      data-routine-preauthorizations={`${enabledCount}/${totalCount}`}
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0 flex-1 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <span className="type-callout font-medium text-foreground">
              {t("core:approval.preauthorized.title")}
            </span>
            <Badge tone={statusTone} dot>
              {t("core:approval.preauthorized.statusCount", { enabled: enabledCount, total: totalCount })}
            </Badge>
          </div>
          <p className="type-footnote text-muted-foreground">
            {t("core:approval.preauthorized.subtitle")}
            {!editable && ` ${t("core:approval.ownerOnly")}`}
          </p>
        </div>
      </div>

      <div className="divide-y divide-border/50 border-t border-border/50">
        {ROUTINE_PREAUTHORIZED_CLASSES.map((cls) => (
          <div key={cls} className="py-2.5 first:pt-3 last:pb-0.5">
            <Switch
              checked={preauthorized[cls]}
              disabled={!editable || pending}
              placement="end"
              label={t(`core:approval.preauthorized.classes.${cls}.name`)}
              description={t(`core:approval.preauthorized.classes.${cls}.desc`)}
              data-preauth-switch={cls}
              onChange={(e) => onToggle({ ...preauthorized, [cls]: e.target.checked })}
            />
          </div>
        ))}
      </div>

      <div
        className="flex items-start gap-2 rounded-md border border-border/50 bg-muted/30 px-3 py-2 type-caption text-muted-foreground"
        data-preauth-guardrail
      >
        <ShieldCheckIcon className="mt-0.5 size-3.5 shrink-0 text-foreground" aria-hidden />
        <div>
          <span className="font-medium text-foreground">
            {t("core:approval.preauthorized.guardrailTitle")}:{" "}
          </span>
          <span>{t("core:approval.preauthorized.guardrailSummary")}</span>
        </div>
      </div>
    </div>
  )
}

export function PermissionPolicyPanel() {
  const t = useT()
  const [confirmOpen, setConfirmOpen] = useState(false)
  const policy = useHubQuery(
    ["permission-policy"],
    () => approvalApi.getPolicy(),
    { events: ["approval_policy"] },
  )
  const update = useMutation({
    mutationFn: ({ mode, revision, confirmed }: { mode: ApprovalMode; revision: number; confirmed?: boolean }) =>
      approvalApi.setPolicy(mode, revision, confirmed),
    onSuccess: (value) => {
      policy.set(value)
    },
    onError: (error) => {
      toast(error.message)
      void policy.reload()
    },
  }, qc)
  const updatePreauthorized = useMutation({
    mutationFn: ({ preauthorized, revision }: { preauthorized: RoutinePreauthorizations; revision: number }) =>
      approvalApi.setPreauthorized(preauthorized, revision),
    onSuccess: (value) => {
      policy.set(value)
    },
    onError: (error) => {
      toast(error.message)
      void policy.reload()
    },
  }, qc)
  if (!policy.data) return null
  const data = policy.data
  const busy = update.isPending || updatePreauthorized.isPending
  const select = (next: ApprovalMode) => {
    if (!data.editable || busy || next === data.policy.mode) return
    if (next === "full_access") {
      setConfirmOpen(true)
      return
    }
    update.mutate({ mode: next, revision: data.policy.revision })
  }
  const togglePreauthorized = (next: RoutinePreauthorizations) => {
    if (!data.editable || busy) return
    updatePreauthorized.mutate({ preauthorized: next, revision: data.policy.revision })
  }
  const unconfinedNames = data.unconfined_harnesses.join(t("shell:list.sep"))
  const outsideSandboxBullet = unconfinedNames
    ? t("core:approval.confirm.outsideSandboxNamed", { harnesses: unconfinedNames })
    : t("core:approval.confirm.outsideSandboxGeneric")
  return (
    <div className="flex flex-col gap-3" data-permission-policy={data.policy.mode}>
      <AutonomyChoice<ApprovalMode>
        testId="permission-policy"
        label={t("core:approval.title")}
        value={data.policy.mode}
        disabled={!data.editable || busy}
        onChange={select}
        options={[
          {
            value: "ask",
            name: t("core:approval.levels.ask.name"),
            text: t("core:approval.levels.ask.text"),
            icon: <HandIcon />,
          },
          {
            value: "auto",
            name: t("core:approval.levels.auto.name"),
            text: t("core:approval.levels.auto.text"),
            icon: <SparklesIcon />,
          },
          {
            value: "full_access",
            name: t("core:approval.levels.full_access.name"),
            text: t("core:approval.levels.full_access.text"),
            icon: <ShieldOffIcon />,
          },
        ]}
        means={
          <>
            <ShieldAlertIcon aria-hidden />
            <span>
              {t("core:approval.description")}
              {!data.editable && ` ${t("core:approval.ownerOnly")}`}
            </span>
          </>
        }
      />
      <HarnessMatrix harnesses={data.harnesses} />
      <RoutinePreauthorizationsPanel
        preauthorized={data.policy.preauthorized}
        editable={data.editable}
        pending={busy}
        onToggle={togglePreauthorized}
      />
      <DelegatedApprovalPanel />
      <AlertDialog
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        danger
        size="md"
        title={t("core:approval.confirm.title")}
        description={t("core:approval.confirm.desc")}
        cancelLabel={t("common:action.cancel")}
        confirmLabel={t("core:approval.confirm.proceed")}
        data-full-access-confirm
        onConfirm={() => update.mutateAsync({ mode: "full_access", revision: data.policy.revision, confirmed: true })}
      >
        <ul className="list-disc space-y-2 pl-5 type-callout text-foreground" data-full-access-risks>
          <li>{t("core:approval.confirm.noPrompts")}</li>
          <li>{t("core:approval.confirm.writeAndNetwork")}</li>
          <li>{t("core:approval.confirm.steveSandbox")}</li>
          <li data-full-access-outside-sandbox>{outsideSandboxBullet}</li>
        </ul>
      </AlertDialog>
    </div>
  )
}

const DELEGATED_CATEGORIES: DelegatedApprovalCategory[] = [
  "tool_call",
  "question",
  "action",
  "stall",
  "acceptance",
]

const THRESHOLD_PRESETS = [50, 60, 70, 75, 80, 85, 90, 95, 99]

const OUTCOME_TONE: Record<DelegatedApprovalOutcome, BadgeTone> = {
  approved: "success",
  rejected: "warning",
  escalated: "info",
  blocked_red_line: "danger",
  error: "danger",
}

// Coalesces rapid `delegated_approval_policy` updates so toggling settings does not hammer GET /delegated.
// Uses 400ms (vs useHubQuery's 150ms default) so multi-click bursts across category checkboxes and
// confidence sliders settle into one trailing GET without noticeable UI lag.
const DELEGATED_POLICY_DEBOUNCE_MS = 400

function DelegatedApprovalPanel() {
  const t = useT()
  const delegated = useHubQuery(
    ["permission-policy", "delegated"],
    () => approvalApi.getDelegated(),
    {
      events: ["delegated_approval_policy"],
      debounceMs: DELEGATED_POLICY_DEBOUNCE_MS,
      refetchOnVisible: true,
    },
  )

  const save = useMutation({
    mutationFn: (body: {
      revision: number
      enabled: boolean
      min_confidence_pct: number
      categories: DelegatedApprovalCategories
    }) => approvalApi.setDelegated(body),
    onSuccess: (value) => {
      delegated.set(value)
    },
    onError: (err) => {
      toast(err.message)
      void delegated.reload()
    },
  }, qc)

  const resetBreaker = useMutation({
    mutationFn: () => approvalApi.resetDelegatedBreaker(),
    onSuccess: (value) => {
      delegated.set(value)
    },
    onError: (err) => {
      toast(err.message)
      void delegated.reload()
    },
  }, qc)

  const data = delegated.data
  if (!data || !data.policy) return null
  const busy = save.isPending || resetBreaker.isPending
  const savePolicy = (patch: Partial<{
    enabled: boolean
    min_confidence_pct: number
    categories: DelegatedApprovalCategories
  }>) => {
    if (!data.editable || busy) return
    save.mutate({
      revision: data.policy.revision,
      enabled: patch.enabled ?? data.policy.enabled,
      min_confidence_pct: patch.min_confidence_pct ?? data.policy.min_confidence_pct,
      categories: patch.categories ?? data.policy.categories,
    })
  }
  const thresholdValues = Array.from(new Set([...THRESHOLD_PRESETS, data.policy.min_confidence_pct])).sort((a, b) => a - b)
  const statusTone: BadgeTone = data.breaker.tripped ? "danger" : data.policy.enabled ? "success" : "neutral"
  const statusLabel = data.breaker.tripped
    ? t("core:approval.delegated.statusTripped")
    : data.policy.enabled
      ? t("core:approval.delegated.statusOn")
      : t("core:approval.delegated.statusOff")

  return (
    <div
      className="flex flex-col gap-3 rounded-lg border border-border/60 bg-card p-3.5"
      data-delegated-approval={data.policy.enabled ? "enabled" : "disabled"}
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0 flex-1 space-y-1">
          <div className="flex items-center gap-2">
            <span className="type-callout font-medium text-foreground">{t("core:approval.delegated.title")}</span>
            <Badge tone={statusTone} dot live={data.policy.enabled && !data.breaker.tripped}>
              {statusLabel}
            </Badge>
          </div>
          <p className="type-footnote text-muted-foreground">{t("core:approval.delegated.subtitle")}</p>
        </div>
      </div>

      <Switch
        checked={data.policy.enabled}
        disabled={!data.editable || busy}
        placement="end"
        label={t("core:approval.delegated.toggleLabel")}
        description={
          <>
            {t("core:approval.delegated.toggleDesc")}
            {!data.editable && ` ${t("core:approval.delegated.ownerOnly")}`}
          </>
        }
        data-delegated-toggle
        onChange={(e) => savePolicy({ enabled: e.target.checked })}
      />

      {data.breaker.tripped && (
        <div
          className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2.5"
          data-delegated-breaker="tripped"
        >
          <div className="min-w-0 flex-1 space-y-0.5">
            <div className="type-footnote font-medium text-destructive">
              {t("core:approval.delegated.breakerTitle", {
                errors: data.breaker.consecutive_errors,
                limit: data.breaker.limit,
              })}
            </div>
            <p className="type-caption text-muted-foreground">
              {t("core:approval.delegated.breakerDesc", {
                error: data.breaker.last_error ? `(${data.breaker.last_error})` : "",
              })}
            </p>
          </div>
          <Button
            size="sm"
            variant="secondary"
            loading={resetBreaker.isPending}
            disabled={!data.editable || busy}
            data-delegated-reset-breaker
            onClick={() => resetBreaker.mutate()}
          >
            {t("core:approval.delegated.resetBreaker")}
          </Button>
        </div>
      )}

      <div className="flex flex-wrap items-center justify-between gap-2 border-t border-border/50 pt-3">
        <div className="space-y-0.5">
          <div className="type-footnote font-medium text-foreground">{t("core:approval.delegated.thresholdLabel")}</div>
          <div className="type-caption text-muted-foreground">{t("core:approval.delegated.thresholdHint")}</div>
        </div>
        <Select
          size="sm"
          align="end"
          listMinWidth={110}
          disabled={!data.editable || busy}
          value={String(data.policy.min_confidence_pct)}
          aria-label={t("core:approval.delegated.thresholdLabel")}
          data-delegated-threshold=""
          options={thresholdValues.map((pct) => ({
            value: String(pct),
            label: t("core:approval.delegated.thresholdOption", { pct }),
          }))}
          onChange={(val) => savePolicy({ min_confidence_pct: Number(val) })}
        />
      </div>

      <div className="space-y-2 border-t border-border/50 pt-3">
        <div className="type-footnote font-medium text-foreground">{t("core:approval.delegated.categoriesLabel")}</div>
        <div className="grid gap-2 sm:grid-cols-2">
          {DELEGATED_CATEGORIES.map((cat) => (
            <Checkbox
              key={cat}
              variant="card"
              checked={data.policy.categories[cat]}
              disabled={!data.editable || busy}
              label={t(`core:approval.delegated.categories.${cat}.name`)}
              description={t(`core:approval.delegated.categories.${cat}.desc`)}
              data-delegated-category={cat}
              onChange={(e) =>
                savePolicy({
                  categories: { ...data.policy.categories, [cat]: e.target.checked },
                })
              }
            />
          ))}
        </div>
      </div>

      <div className="flex items-start gap-2 rounded-md border border-border/50 bg-muted/30 px-3 py-2 type-caption text-muted-foreground">
        <ShieldCheckIcon className="mt-0.5 size-3.5 shrink-0 text-foreground" aria-hidden />
        <div>
          <span className="font-medium text-foreground">{t("core:approval.delegated.redLinesTitle")}: </span>
          <span>{t("core:approval.delegated.redLinesSummary")}</span>
        </div>
      </div>

      <div className="border-t border-border/50 pt-2.5 type-caption text-muted-foreground" data-delegated-stats>
        {t("core:approval.delegated.statsSummary", {
          approved: data.stats.approved,
          rejected: data.stats.rejected,
          escalated: data.stats.escalated,
          blocked: data.stats.blocked_red_line,
          errors: data.stats.errors,
        })}
      </div>

      <div className="space-y-1.5" data-delegated-recent>
        <div className="type-caption font-medium text-muted-foreground">{t("core:approval.delegated.recentTitle")}</div>
        {data.recent.length === 0 ? (
          <p className="type-caption text-muted-foreground">{t("core:approval.delegated.recentEmpty")}</p>
        ) : (
          <div className="divide-y divide-border/40 rounded-md border border-border/50">
            {data.recent.slice(0, 5).map((entry) => (
              <div
                key={entry.decision_id}
                className="flex items-center justify-between gap-2 px-2.5 py-1.5 type-caption"
                data-delegated-record={entry.decision_id}
              >
                <div className="min-w-0 flex-1 truncate">
                  <span className="font-medium text-foreground">
                    {t(`core:approval.delegated.categories.${entry.category}.name`)}
                  </span>
                  {entry.choice && <span className="ml-1 font-mono text-[11px] text-muted-foreground">({entry.choice})</span>}
                  <span className="ml-1.5 text-muted-foreground">{entry.reason}</span>
                </div>
                <div className="flex shrink-0 items-center gap-1.5">
                  {entry.confidence_pct != null && (
                    <span className="text-[11px] text-muted-foreground">
                      {t("core:approval.delegated.confidence", { pct: entry.confidence_pct })}
                    </span>
                  )}
                  <Badge tone={OUTCOME_TONE[entry.outcome]} size="sm">
                    {t(`core:approval.delegated.outcomes.${entry.outcome}`)}
                  </Badge>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  )
}

export function SessionPermission({ id, showApplied = true }: { id: string; showApplied?: boolean }) {
  const t = useT()
  const state = useQuery({
    queryKey: ["detail", scopeKey(), "permission-policy", id],
    queryFn: ({ signal }) => approvalApi.sessionMode(id, signal),
  }, qc)
  useHubEvents(["approval_policy", "patch", "session"], () => void state.refetch(), 300, {
    filter: (e) => e.type !== "patch" || e.ops.some((op) => op.type === "session" && op.id === id),
  })
  const d = state.data
  if (!d) return null
  const pending = d.desired ?? (d.applied ? d.target : null)
  const applied = (d.unknown || d.released) ? null : d.applied
  const formatMode = (mode: string | null) => {
    if (!mode) return null
    if ((mode === "auto" || mode === "full_access") && d.native_id && mode === d.policy) {
      return d.native_id
    }
    return mode
  }
  const modeLabel = formatMode(applied)
  const pendingLabel = formatMode(pending)
  const levelLabel = t(`core:approval.levels.${d.policy}.name`)
  return (
    /* in the one-line form the status already says a change is waiting ("待生效"): the harness flag it waits to apply
     * is then on hover, not said a second time; the detailed form (showApplied, the session panel) says it inline */
    <span data-session-permission={d.status} data-session-policy={d.policy} title={!d.refused && pendingLabel && pending !== applied ? t("core:approval.pending", { mode: pendingLabel }) : undefined}>
      {t(`core:approval.status.${d.status}`, { level: levelLabel })}
      {showApplied && <>{" · "}{t("core:approval.applied", { mode: modeLabel ?? t("core:approval.unreported") })}</>}
      {!d.refused && pendingLabel && pending !== applied && (showApplied || d.status !== "pending") && <>{" · "}{t("core:approval.pending", { mode: pendingLabel })}</>}
      {d.refused && <>{" · "}<span className="text-attention" data-approval-refused>{t("core:approval.refused", { reason: d.refused })}</span></>}
    </span>
  )
}
