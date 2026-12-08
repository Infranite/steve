/* A Node's version card and upgrade record (Hub-managed Node upgrades): what device-model's upgradeCard says, drawn as
 * one of its states. Shared upgrade/switch/policy handlers come from devices-node-actions.tsx so Overview and the
 * Version tab use one implementation. */
import { useEffect, useState } from "react"
import { ArrowUpCircleIcon, CopyIcon, HistoryIcon, RotateCcwIcon, TriangleAlertIcon, ActivityIcon, InfoIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { Badge } from "@/components/ui/badge"
import { CodeBlock } from "@/components/ui/code-block"
import { Progress } from "@/components/ui/progress"
import { NumberField } from "@/components/ui/pickers"
import { Select } from "@/view-shared"
import { NODE_UPGRADE_RATE_LIMIT_MAX_BPS, NODE_UPGRADE_RATE_LIMIT_MIN_BPS, type RNodeUpgradeRun } from "@/api"
import { toast } from "@/store"
import { useT } from "@/i18n"
import { date, longDur, span } from "@/i18n/format"
import { useNow } from "@/lib/use-now"
import {
  agoText,
  canCancelUpgradePhase,
  canResumeCancelledUpgrade,
  canResumeUpgradeFailure,
  formatUpgradeRateLimit,
  isUpgradeOnlyLink,
  localDrainLongWait,
  manualUpdateCommand,
  manualUpdateTarget,
  upgradeCard,
  upgradeFailureReason,
  upgradeFailureTitle,
  upgradeInitiatorText,
  upgradeRetryHint,
  upgradeTransferSummary,
  UPGRADE_RATE_LIMIT_PRESETS_BPS,
  UPGRADE_STEPS,
  type NodeView,
  type StepState,
} from "@/device-model"
import { useDevices } from "@/devices-data"
import { DCard, DRow } from "@/devices-ui"
import type { NodeActions } from "@/devices-node-actions"
import { cn } from "cn"

const BAR: Record<StepState, string> = { done: "bg-success", active: "bg-blue device-step-live", todo: "bg-muted", bad: "bg-destructive", back: "bg-attention" }
const WORD: Record<StepState, string> = { done: "text-muted-foreground", active: "font-medium text-foreground", todo: "text-tertiary", bad: "text-destructive", back: "text-attention" }

/** five segments with their names: done green, the current one blue and moving, a failed one red, the way back amber */
export function UpgradeSteps({ steps, from, className }: { steps: StepState[]; from?: string | null; className?: string }) {
  const t = useT()
  return (
    <ol className={cn("grid grid-cols-5 gap-1.5", className)} data-upgrade-steps>
      {UPGRADE_STEPS.map((k, i) => (
        <li key={k} className="flex min-w-0 flex-col gap-1.5" data-step={k} data-step-state={steps[i]}>
          <span className={cn("h-1 rounded-full", BAR[steps[i]])} aria-hidden />
          <span className={cn("type-footnote break-keep leading-tight text-balance", WORD[steps[i]])}>
            {steps[i] === "back" ? t("devices:upgrade.back", { version: from ?? "?" }) : t(`devices:upgrade.step.${k}`)}
          </span>
        </li>
      ))}
    </ol>
  )
}

/** Relative time and resolved initiator, e.g. "6 min ago · started by you". */
function RunLine({ run }: { run: RNodeUpgradeRun }) {
  return (
    <span title={date(run.updated, { dateStyle: "medium", timeStyle: "medium" })} data-node-upgrade-initiator>
      {agoText(run.updated)} · {upgradeInitiatorText(run)}
    </span>
  )
}

const KB = 1024
const RATE_MIN_KB = NODE_UPGRADE_RATE_LIMIT_MIN_BPS / KB
const RATE_MAX_KB = NODE_UPGRADE_RATE_LIMIT_MAX_BPS / KB
/** Default custom throttle prefilled when switching from unlimited (gentle midpoint below 1 MB/s). */
const DEFAULT_CUSTOM_RATE_KB = 512
/** Increment step for the custom throttle field, aligned with `RATE_MIN_KB` (64 KB/s). */
const CUSTOM_RATE_STEP_KB = 64
const isPresetRate = (bps: number | null | undefined) =>
  bps != null && (UPGRADE_RATE_LIMIT_PRESETS_BPS as readonly number[]).includes(bps)

type UpgradeActionSlice = Pick<
  NodeActions,
  "upgradeBusy" | "rateLimitBusy" | "startUpgrade" | "switchUpgradeNow" | "cancelUpgrade" | "setUpgradePolicy" | "setUpgradeRateLimit"
>

export function NodeVersion({ v, editable, actions }: { v: NodeView; editable: boolean; actions: UpgradeActionSlice }) {
  const t = useT(), { hubVersion, upgradeDefault } = useDevices()
  const effectiveHub = v.hubVersion || hubVersion
  const c = upgradeCard(v, effectiveHub), node = v.node, u = node?.upgrade
  const storedRate = u?.rate_limit_bps ?? null
  const [customMode, setCustomMode] = useState(() => storedRate != null && !isPresetRate(storedRate))
  const [customKb, setCustomKb] = useState<number | null>(() => (storedRate != null ? Math.round(storedRate / KB) : DEFAULT_CUSTOM_RATE_KB))
  useEffect(() => {
    const next = u?.rate_limit_bps ?? null
    setCustomMode(next != null && !isPresetRate(next))
    setCustomKb(next != null ? Math.round(next / KB) : DEFAULT_CUSTOM_RATE_KB)
  }, [u?.rate_limit_bps])
  const now = useNow(c.kind === "builtInUpdating" && !c.updating.switching && c.updating.running > 0)
  /* the Hub's own Node is the Hub's build: when an older local service Node is draining, show
   * its active drain progress and the owner's "Switch now" control right here. */
  if (c.kind === "builtInUpdating") {
    const u = c.updating
    const longWait = localDrainLongWait(u, now)
    const elapsed = u.draining_since != null ? longDur(Math.max(0, now - u.draining_since)) : null
    const sub = c.from && c.to && c.from !== c.to
      ? t("devices:upgrade.localSub", { from: c.from, to: c.to })
      : t("devices:upgrade.builtIn", { version: c.to || effectiveHub || "?" })
    const badge = u.switching || u.running <= 0
      ? <Badge tone="info" size="sm" dot live>{t("devices:upgrade.step.switching")}</Badge>
      : <Badge tone={longWait ? "warning" : "info"} size="sm" dot live>{t("devices:upgrade.step.draining")}</Badge>
    const busy = actions.upgradeBusy
    return (
      <DCard icon={<ArrowUpCircleIcon />} title={t("device:upgrade.title")} sub={<span data-node-build>{sub}</span>} action={badge} data-node-upgrade="builtInUpdating">
        <div className="flex flex-col gap-4 pb-4">
          <div className={cn("mx-5 flex gap-2.5 rounded-lg px-3.5 py-2.5 type-callout text-foreground", longWait ? "bg-attention/10" : "bg-blue/8")} data-upgrade-drain>
            <ActivityIcon className={cn("mt-0.5 size-4 shrink-0", longWait ? "text-attention" : "text-blue")} aria-hidden />
            <span className="flex flex-col gap-1">
              <span>
                {u.switching
                  ? u.running > 0
                    ? t("devices:upgrade.switching")
                    : t("devices:upgrade.localSwitching")
                  : longWait && elapsed
                    ? t("devices:upgrade.localDrainLongNote", { count: u.running, time: elapsed })
                    : u.running > 0
                      ? t("devices:upgrade.localDrainNote", { count: u.running })
                      : t("devices:upgrade.localSwitching")}
              </span>
              {elapsed && !longWait && !u.switching && (
                <span className="type-footnote text-muted-foreground">
                  {t("devices:upgrade.localDrainSince", { time: elapsed })}
                </span>
              )}
            </span>
          </div>
          {editable && !u.switching && u.running > 0 && (
            <div className="flex flex-wrap items-center justify-end gap-2 px-5">
              <Button size="sm" variant="ghost" className="text-destructive" disabled={busy} onClick={() => void actions.switchUpgradeNow()} data-node-upgrade-switch>
                {busy ? <Spinner className="size-3" /> : null}
                {t("devices:upgrade.switchNow", { count: u.running })}
              </Button>
            </div>
          )}
        </div>
      </DCard>
    )
  }
  if (c.kind === "builtIn") {
    return (
      <DCard icon={<ArrowUpCircleIcon />} title={t("device:upgrade.title")}
        sub={<span data-node-build>{t("devices:upgrade.builtIn", { version: effectiveHub || "?" })}</span>}
        action={<a className="type-footnote steve-link" href="#/settings/about">{t("devices:upgrade.hubUpdates")}</a>}
        data-node-upgrade="builtIn" />
    )
  }
  if (c.kind === "none" || !node || !u) return null
  const health = upgradeDefault?.health_secs, drain = upgradeDefault?.drain_secs
  const policies = (["auto", "notify", "off"] as const).map((p) => ({ v: p, l: t(`device:upgrade.policy.${p}`) }))
  const sub = c.kind === "running" ? t("devices:upgrade.runningSub", { from: c.run.from_version ?? "?", to: c.run.version, ago: agoText(c.run.created) })
    : c.kind === "offline" ? t("devices:upgrade.offlineSub", { version: c.last ?? "?" })
    : c.kind === "current" ? (c.last ? t("devices:upgrade.currentLast", { version: v.version ?? "", ago: agoText(c.last.updated), from: c.last.from_version ?? "?", to: c.last.version }) : (v.version ?? ""))
    : c.kind === "devHub" ? t("device:upgrade.reason.hub_dev_build")
    : c.kind === "unknown" ? t("device:upgrade.reason.unknown")
    : !v.version && isUpgradeOnlyLink(v)
      ? (node.protocol != null
        ? t("devices:upgrade.runsProto", { proto: node.protocol, hub: effectiveHub || "?" })
        : t("devices:upgrade.runsUnknown", { hub: effectiveHub || "?" }))
      : t("devices:upgrade.runs", { v: v.version ?? "?", hub: effectiveHub || "?" })
  const badge = c.kind === "current" ? <Badge tone="success" size="sm" dot>{t("devices:upgrade.same")}</Badge>
    : c.kind === "outdated" ? <Badge tone="warning" size="sm" icon={<ArrowUpCircleIcon />}>{t("devices:upgrade.can")}</Badge>
    : c.kind === "running" ? <Badge tone="info" size="sm" dot live>{t("devices:upgrade.upgrading")}</Badge>
    : c.kind === "failed"
      ? (
        <Badge tone="danger" size="sm" icon={c.rolledBack ? <RotateCcwIcon /> : <TriangleAlertIcon />}>
          {t(c.rolledBack ? "devices:upgrade.rolledBack" : c.run.phase === "unknown" ? "devices:upgrade.failedUnknown" : "devices:upgrade.failedNotSwitched")}
        </Badge>
      )
    : c.kind === "manual" && c.behind ? <Badge tone="danger" size="sm">{t("devices:upgrade.manualBadge")}</Badge>
    : c.kind === "offline" ? <Badge tone="neutral" size="sm">{t("devices:upgrade.unknownBadge")}</Badge> : null
  const running = node.running ?? 0
  const busy = actions.upgradeBusy
  return (
    <DCard icon={<ArrowUpCircleIcon />} title={t("device:upgrade.title")} sub={<span data-node-build>{sub}</span>} action={badge} data-node-upgrade={c.kind} data-node-upgrade-reason={u.reason}>
      <div className="flex flex-col gap-4 pb-4">
        {c.kind === "outdated" && (
          <div className="mx-5 flex gap-2.5 rounded-lg bg-attention/10 px-3.5 py-2.5 type-callout text-foreground" data-upgrade-note>
            <ArrowUpCircleIcon className="mt-0.5 size-4 shrink-0 text-attention" aria-hidden />
            <span className="flex min-w-0 flex-col gap-1">
              <span>{t("devices:upgrade.outdatedNote", { from: c.from ?? "?", health: health ? span(health * 1000) : "—" })}</span>
              {c.lastCancelled && (
                <span
                  className="type-footnote text-muted-foreground"
                  data-upgrade-cancelled-hint={canResumeCancelledUpgrade(c.lastCancelled) ? "resume" : "plain"}
                >
                  {t(
                    canResumeCancelledUpgrade(c.lastCancelled)
                      ? "devices:upgrade.cancelledResumeNote"
                      : "devices:upgrade.cancelledNote",
                    { version: c.lastCancelled.version },
                  )}
                </span>
              )}
            </span>
          </div>
        )}
        {(c.kind === "running" || (c.kind === "failed" && c.steps)) && (
          <UpgradeSteps className="px-5" steps={c.kind === "running" ? c.steps : c.steps!} from={c.kind === "failed" ? c.run.from_version : null} />
        )}
        {c.kind === "running" && (() => {
          const xfer = c.run.phase === "staging" ? upgradeTransferSummary(u.transfer) : null
          const rateCap = xfer && u.rate_limit_bps != null ? t("devices:upgrade.rateLimitCap", { rate: formatUpgradeRateLimit(u.rate_limit_bps) }) : null
          const meta = xfer
            ? [
                xfer.percent != null ? `${xfer.percent}%` : null,
                xfer.via ?? null,
                rateCap,
                xfer.restarts > 0 ? t("devices:upgrade.transferRestarts", { count: xfer.restarts }) : null,
              ].filter((x): x is string => Boolean(x))
            : []
          return (
            <div className="mx-5 flex gap-2.5 rounded-lg bg-blue/8 px-3.5 py-2.5 type-callout text-foreground" data-upgrade-drain>
              <ActivityIcon className="mt-0.5 size-4 shrink-0 text-blue" aria-hidden />
              <div className="flex min-w-0 flex-1 flex-col gap-1">
                <span>{["staged", "draining"].includes(c.run.phase) && running > 0 ? t("devices:upgrade.drainNote", { count: running }) : t(`device:upgrade.phase.${c.run.phase as "draining"}`, { defaultValue: c.run.phase })}</span>
                {xfer && (
                  <div className="mt-1 flex flex-col gap-1.5" data-upgrade-transfer>
                    <Progress value={xfer.percent ?? null} aria-label={t("devices:upgrade.transferLabel")} />
                    <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-0.5 type-footnote text-muted-foreground tabular-nums">
                      <span data-upgrade-transfer-bytes>
                        {xfer.unpacking ? `${xfer.line} · ${t("devices:upgrade.transferUnpacking")}` : xfer.line}
                      </span>
                      {meta.length > 0 && (
                        <span data-upgrade-transfer-meta>
                          {meta.map((entry, idx) => (
                            <span key={entry} data-upgrade-transfer-cap={entry === rateCap ? "" : undefined}>
                              {idx > 0 ? " · " : ""}{entry}
                            </span>
                          ))}
                        </span>
                      )}
                    </div>
                  </div>
                )}
                {health ? <span className="type-footnote text-muted-foreground">{t("devices:upgrade.healthNote", { health: span(health * 1000), from: c.run.from_version ?? "?" })}</span> : null}
                {c.run.phase === "draining" && drain ? <span className="type-footnote text-muted-foreground">{t("devices:upgrade.drainLimit", { drain: span(drain * 1000) })}</span> : null}
              </div>
            </div>
          )
        })()}
        {c.kind === "failed" && (() => {
          const reason = upgradeFailureReason(c.run.failure)
          const showResumeHint = canResumeUpgradeFailure(c.run.failure)
          return (
            <div
              className="mx-5 flex gap-2.5 rounded-lg bg-destructive/8 px-3.5 py-3 type-callout"
              role="alert"
              data-upgrade-failed
              data-upgrade-failed-kind={c.rolledBack ? "rolled_back" : c.run.phase === "unknown" ? "unknown" : "pre_switch"}
            >
              <TriangleAlertIcon className="mt-0.5 size-4 shrink-0 text-destructive" aria-hidden />
              <span className="flex min-w-0 flex-col gap-1.5">
                <strong className="font-semibold text-foreground">{upgradeFailureTitle(c.run, v.version)}</strong>
                {reason ? (
                  <p className="text-muted-foreground text-pretty [overflow-wrap:anywhere]" data-node-upgrade-error>{reason}</p>
                ) : c.run.error ? (
                  <code className="type-code whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]" data-node-upgrade-error>{c.run.error}</code>
                ) : null}
                <span className="type-footnote text-muted-foreground" data-upgrade-retry-hint>
                  <RunLine run={c.run} /> · {upgradeRetryHint(u)}
                </span>
                {showResumeHint && (
                  <span className="type-footnote text-muted-foreground" data-upgrade-resume-hint>
                    {t("devices:upgrade.retryResumeNote")}
                  </span>
                )}
              </span>
            </div>
          )
        })()}
        {c.kind === "manual" && (
          <div className="mx-5 flex flex-col gap-2.5 rounded-lg bg-muted/70 px-3.5 py-3 type-callout" data-upgrade-manual>
            <div className="flex gap-2.5">
              <InfoIcon className="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden />
              <span>
                {t(c.behind ? "devices:upgrade.manualBehind" : "devices:upgrade.manual", {
                  archive: `steve-${effectiveHub.trim() || "<version>"}-${manualUpdateTarget(v)}-installer.tar.gz`,
                })}
              </span>
            </div>
            <CodeBlock wrap code={manualUpdateCommand(v, effectiveHub)} language="bash" />
          </div>
        )}
        <div className="border-t border-border/70">
          <DRow
            title={t("device:upgrade.policyTitle")}
            sub={t("devices:upgrade.policySub")}
            className="flex-wrap [&>span:first-child]:basis-48 [&>span:last-child]:max-w-full [&>span:last-child]:justify-start sm:[&>span:last-child]:justify-end"
          >
            <Select align="end" testId="node-upgrade-policy" label={t("device:upgrade.policyTitle")} value={u.own_policy ?? "default"} onChange={(p) => void actions.setUpgradePolicy(p)} disabled={!editable}
              options={[{ v: "default", l: t("device:upgrade.followDefault", { policy: t(`device:upgrade.policy.${upgradeDefault?.policy ?? u.policy}`) }) }, ...policies]} />
          </DRow>
          {(() => {
            const selectVal = customMode ? "custom" : storedRate != null ? String(storedRate) : "unlimited"
            const customBps = customKb != null ? customKb * KB : null
            const customValid = customKb != null && Number.isInteger(customKb) && customKb >= RATE_MIN_KB && customKb <= RATE_MAX_KB
            const customDirty = customValid && customBps !== storedRate
            const rateOptions = [
              { v: "unlimited", l: t("devices:upgrade.rateLimitUnlimited") },
              ...UPGRADE_RATE_LIMIT_PRESETS_BPS.map((bps) => ({ v: String(bps), l: formatUpgradeRateLimit(bps) })),
              { v: "custom", l: t("devices:upgrade.rateLimitCustom") },
            ]
            return (
              <DRow
                title={t("devices:upgrade.rateLimitTitle")}
                sub={t("devices:upgrade.rateLimitSub")}
                className="flex-wrap [&>span:first-child]:basis-48 [&>span:last-child]:max-w-full [&>span:last-child]:justify-start sm:[&>span:last-child]:justify-end"
                data-node-upgrade-rate-limit={storedRate != null ? String(storedRate) : "unlimited"}
              >
                {editable ? (
                  <div className="flex max-w-full flex-wrap items-center justify-start gap-2 sm:justify-end">
                    <Select
                      align="end"
                      testId="node-upgrade-rate-limit-select"
                      label={t("devices:upgrade.rateLimitTitle")}
                      value={selectVal}
                      disabled={actions.rateLimitBusy}
                      options={rateOptions}
                      onChange={(choice) => {
                        if (choice === "unlimited") {
                          setCustomMode(false)
                          if (storedRate != null) void actions.setUpgradeRateLimit(null)
                        } else if (choice === "custom") {
                          setCustomMode(true)
                          setCustomKb(storedRate != null ? Math.round(storedRate / KB) : DEFAULT_CUSTOM_RATE_KB)
                        } else {
                          const nextBps = Number(choice)
                          setCustomMode(false)
                          if (nextBps !== storedRate) void actions.setUpgradeRateLimit(nextBps)
                        }
                      }}
                    />
                    {customMode && (
                      <form
                        className="flex max-w-full flex-wrap items-center gap-2"
                        onSubmit={(e) => {
                          e.preventDefault()
                          if (customDirty && customBps != null) void actions.setUpgradeRateLimit(customBps)
                        }}
                      >
                        <NumberField
                          size="sm"
                          min={RATE_MIN_KB}
                          max={RATE_MAX_KB}
                          step={CUSTOM_RATE_STEP_KB}
                          unit="KB/s"
                          value={customKb}
                          onValueChange={setCustomKb}
                          error={!customValid ? t("devices:upgrade.rateLimitInvalid", { min: RATE_MIN_KB, max: RATE_MAX_KB }) : undefined}
                          disabled={actions.rateLimitBusy}
                          aria-label={t("devices:upgrade.rateLimitCustomLabel")}
                          className="w-48 max-w-full sm:w-44"
                          data-node-upgrade-rate-limit-input
                        />
                        <Button size="xs" type="submit" disabled={actions.rateLimitBusy || !customDirty} data-node-upgrade-rate-limit-save>
                          {actions.rateLimitBusy ? <Spinner className="size-3" /> : null}
                          {t("common:action.save")}
                        </Button>
                      </form>
                    )}
                  </div>
                ) : (
                  <span className="type-callout tabular-nums text-muted-foreground" data-node-upgrade-rate-limit-value>
                    {formatUpgradeRateLimit(storedRate)}
                  </span>
                )}
              </DRow>
            )
          })()}
        </div>
        {editable && (c.kind === "outdated" || c.kind === "failed" || (c.kind === "running" && (canCancelUpgradePhase(c.run.phase) || (["staged", "draining"].includes(c.run.phase) && running > 0)))) && (
          <div className="flex flex-wrap items-center justify-end gap-2 px-5">
            {c.kind === "failed" && c.run.error && (
              <Button size="sm" variant="ghost" onClick={() => void navigator.clipboard?.writeText(c.run.error ?? "").then(() => toast(t("devices:upgrade.copied")))} data-upgrade-copy>
                <CopyIcon />{t("devices:upgrade.copy")}
              </Button>
            )}
            {c.kind === "outdated" && (
              <Button size="sm" variant="ghost" className="text-muted-foreground" disabled={busy} onClick={() => void actions.startUpgrade(true)} data-node-upgrade-force>
                {t("device:upgrade.force")}
              </Button>
            )}
            {c.kind === "running" && canCancelUpgradePhase(c.run.phase) && (
              <Button size="sm" variant="outline" disabled={busy} onClick={() => void actions.cancelUpgrade()} data-node-upgrade-cancel>
                {busy ? <Spinner className="size-3" /> : null}
                {t("devices:upgrade.cancel")}
              </Button>
            )}
            {c.kind === "running" && ["staged", "draining"].includes(c.run.phase) && running > 0 && (
              <Button size="sm" variant="ghost" className="text-destructive" disabled={busy} onClick={() => void actions.switchUpgradeNow()} data-node-upgrade-switch>
                {t("devices:upgrade.switchNow", { count: running })}
              </Button>
            )}
            {u.can && c.kind !== "running" && (
              <Button size="sm" disabled={busy} onClick={() => void actions.startUpgrade(false)} data-node-upgrade-start data-node-upgrade-retry={c.kind === "failed" || (c.kind === "outdated" && c.lastCancelled) ? "true" : undefined}>
                {busy ? <Spinner className="size-3" /> : null}
                {c.kind === "failed" || (c.kind === "outdated" && c.lastCancelled) ? t("devices:upgrade.retry") : t("devices:upgrade.to", { version: c.kind === "outdated" ? c.to : effectiveHub })}
              </Button>
            )}
          </div>
        )}
      </div>
    </DCard>
  )
}

const PHASE_TONE: Record<string, "success" | "danger" | "info" | "warning" | "neutral"> = {
  succeeded: "success",
  rolled_back: "danger",
  failed: "danger",
  abandoned: "warning",
  unknown: "warning",
  preparing: "info",
  staging: "info",
  staged: "info",
  draining: "info",
  switching: "info",
}

/** Recorded upgrade & rollback details from the Hub's latest upgrade operation. */
export function NodeUpgradeHistory({ v }: { v: NodeView }) {
  const t = useT()
  const latest = v.node?.upgrade?.latest ?? null
  const historyReason = upgradeFailureReason(latest?.failure)
  return (
    <DCard icon={<HistoryIcon />} title={t("devices:upgradeHistory.title")} sub={t("devices:upgradeHistory.sub")} data-node-upgrade-history>
      {v.local ? (
        <p className="px-5 pb-5 type-callout text-muted-foreground">{t("devices:upgradeHistory.builtInEmpty")}</p>
      ) : !latest ? (
        <p className="px-5 pb-5 type-callout text-muted-foreground">{t("devices:upgradeHistory.empty")}</p>
      ) : (
        <div className="border-t border-border/70">
          <DRow
            title={
              <>
                <span className="font-mono">{t("devices:upgradeHistory.transition", { from: latest.from_version ?? "?", to: latest.version })}</span>
                <Badge tone={PHASE_TONE[latest.phase] ?? "neutral"} size="sm" dot>
                  {t(`device:upgrade.phase.${latest.phase as "succeeded"}`, { defaultValue: latest.phase })}
                </Badge>
                {latest.force && <Badge tone="warning" size="sm">{t("devices:upgradeHistory.forced")}</Badge>}
              </>
            }
            sub={
              <>
                <span><RunLine run={latest} /></span>
                <span>{t("devices:upgradeHistory.started", { at: date(latest.created, { dateStyle: "short", timeStyle: "short" }) })}</span>
              </>
            }
          />
          {historyReason ? (
            <p className="px-5 pb-3 type-footnote text-muted-foreground text-pretty [overflow-wrap:anywhere]" data-node-upgrade-history-reason>
              {historyReason}
            </p>
          ) : latest.phase === "rolled_back" ? (
            <p className="px-5 pb-3 type-footnote text-muted-foreground">
              {t("devices:upgradeHistory.rollbackHint", { from: latest.from_version ?? "?" })}
            </p>
          ) : null}
          {latest.error && (
            <details className="px-5 pb-4 type-footnote text-muted-foreground">
              <summary className="cursor-pointer hover:text-foreground">{t("devices:upgradeHistory.rawError")}</summary>
              <code className="mt-2 block type-code whitespace-pre-wrap [overflow-wrap:anywhere]">{latest.error}</code>
            </details>
          )}
        </div>
      )}
    </DCard>
  )
}
