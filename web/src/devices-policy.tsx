/* Execution policy section for Node Access tab:
 * - Plain-language description + risk note for all 4 policy.json fields (exec, max_permissions, full_network, jobs).
 * - Hub/Web can submit proposals (awaiting host confirmation) or cancel them; host local confirmation via CLI is mandatory.
 * - Per-item single-line CLI commands with copy buttons (never full JSON overwrite or restart advice). */
import { useEffect, useState } from "react"
import { AlertTriangleIcon, ShieldCheckIcon, WifiOffIcon } from "lucide-react"
import {
  api,
  type NodePolicyChange,
  type NodePolicyKey,
  type NodePolicyPermission,
  type NodePolicyRequestView,
  type NodePolicyState,
  type NodePolicyView,
} from "@/api"
import { AutonomyChoice } from "@/components/affect/agent-permissions"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { CodeBlock } from "@/components/ui/code-block"
import { Spinner } from "@/components/ui/spinner"
import type { NodeView } from "@/device-model"
import { useDevices } from "@/devices-data"
import type { NodeActions } from "@/devices-node-actions"
import { useT } from "@/i18n"
import { st, useStore } from "@/store"

const PERMISSION_MODES: NodePolicyPermission[] = ["plan", "ask", "accept_edits", "auto", "full_access"]

function policyValueText(t: ReturnType<typeof useT>, change: NodePolicyChange): string {
  switch (change.key) {
    case "max_permissions":
      return t(`devices:sandbox.policy.permissionModes.${change.value}.name`)
    case "exec":
    case "full_network":
    case "jobs":
      return t(change.value ? "devices:sandbox.policy.stateOn" : "devices:sandbox.policy.stateOff")
  }
}

function assignmentForChange(change: NodePolicyChange): string {
  if (change.key === "max_permissions") return `max_permissions=${change.value}`
  return `${change.key}=${change.value ? "on" : "off"}`
}

function formatExpiryMins(expiresAt: number): number {
  return Math.max(1, Math.ceil((expiresAt - Date.now()) / 60_000))
}

export function NodeExecutionPolicySection({ v, actions }: { v: NodeView; actions: NodeActions }) {
  useStore()
  const t = useT()
  const { harnesses, reloadNodes } = useDevices()
  const report = harnesses?.[v.id]

  const hostPolicy = v.node?.host?.policy ?? null
  const hostPolicyKey = hostPolicy ? JSON.stringify(hostPolicy) : ""
  const [overrideState, setOverrideState] = useState<NodePolicyState | null>(null)
  const [busyKey, setBusyKey] = useState<NodePolicyKey | "cancel" | null>(null)
  const [errorMsg, setErrorMsg] = useState("")

  useEffect(() => {
    setErrorMsg("")
  }, [v.id])

  useEffect(() => {
    setOverrideState(null)
  }, [v.id, hostPolicyKey])

  const livePolicy = overrideState ?? hostPolicy
  const execAllowed: boolean | null = v.local
    ? true
    : livePolicy
      ? livePolicy.policy.exec
      : report?.exec_allowed != null
        ? report.exec_allowed
        : actions.harnessUpdates.data?.report?.harnesses.some((h) => h.blocked_reason === "exec_denied")
          ? false
          : null
  const execStatus = execAllowed === true ? "allowed" : execAllowed === false ? "denied" : "unknown"

  const currentPolicy: NodePolicyView = livePolicy?.policy ?? {
    max_permissions: "auto",
    full_network: true,
    exec: execAllowed === true,
    jobs: false,
  }
  const [selectedPerm, setSelectedPerm] = useState<NodePolicyPermission>(currentPolicy.max_permissions)
  useEffect(() => {
    setSelectedPerm(currentPolicy.max_permissions)
  }, [v.id, currentPolicy.max_permissions])

  if (v.local) {
    return (
      <div className="flex flex-col gap-2 border-t border-border/70 px-5 py-3.5" data-node-execution-policy={execStatus}>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="type-callout font-medium text-foreground">{t("devices:sandbox.execPolicyTitle")}</span>
          <Badge tone="success" size="sm" dot>{t("devices:sandbox.execPolicyState.allowed")}</Badge>
        </div>
        <p className="type-footnote text-muted-foreground">{t("devices:sandbox.execPolicyLocalDesc")}</p>
      </div>
    )
  }

  const configurable = !!livePolicy?.configurable && v.linked && v.state === "active"
  const canRequest = st.owner && configurable && busyKey === null
  const pendingList: NodePolicyRequestView[] = livePolicy?.pending_requests ?? []
  const pendingFor = (key: NodePolicyKey) => pendingList.find((r) => r.change.key === key)

  const submitChange = async (change: NodePolicyChange) => {
    if (!canRequest) return
    setBusyKey(change.key)
    setErrorMsg("")
    try {
      const res = await api.requestNodePolicyChange(v.id, change)
      setOverrideState(res.policy)
      reloadNodes()
    } catch (e) {
      setErrorMsg((e as Error).message)
    } finally {
      setBusyKey(null)
    }
  }

  const cancelRequest = async (requestId: string) => {
    if (!st.owner || !v.linked || busyKey !== null) return
    setBusyKey("cancel")
    setErrorMsg("")
    try {
      const res = await api.cancelNodePolicyRequest(v.id, requestId)
      setOverrideState(res.policy)
      reloadNodes()
    } catch (e) {
      setErrorMsg((e as Error).message)
    } finally {
      setBusyKey(null)
    }
  }

  const boolItems: Array<{ key: "exec" | "full_network" | "jobs"; current: boolean }> = [
    { key: "exec", current: currentPolicy.exec },
    { key: "full_network", current: currentPolicy.full_network },
    { key: "jobs", current: currentPolicy.jobs },
  ]

  const renderPendingBox = (req: NodePolicyRequestView) => {
    const approveCmd = `steve node policy approve ${req.request_id}`
    return (
      <div
        className="flex flex-col gap-2 rounded-lg border border-warning/35 bg-warning/8 px-3 py-2.5"
        data-policy-pending={req.change.key}
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <Badge tone="warning" size="sm" dot>{t("devices:sandbox.policy.pendingBadge")}</Badge>
            <span className="type-footnote font-medium text-foreground">
              {t("devices:sandbox.policy.pendingTarget", {
                target: policyValueText(t, req.change),
                assignment: assignmentForChange(req.change),
              })}
            </span>
          </div>
          <span className="type-caption text-muted-foreground">
            {t("devices:sandbox.policy.pendingExpires", { mins: formatExpiryMins(req.expires_at) })}
          </span>
        </div>
        <p className="type-caption text-muted-foreground">{t("devices:sandbox.policy.pendingApproveHint")}</p>
        <CodeBlock wrap code={approveCmd} language="bash" />
        {st.owner && v.linked && (
          <div className="flex justify-end">
            <Button
              size="sm"
              variant="outline"
              disabled={busyKey !== null}
              onClick={() => void cancelRequest(req.request_id)}
              data-policy-cancel={req.request_id}
            >
              {busyKey === "cancel" && <Spinner className="size-3.5" />}
              {t("devices:sandbox.policy.cancelRequest")}
            </Button>
          </div>
        )}
      </div>
    )
  }

  const renderBoolRow = ({ key, current }: { key: "exec" | "full_network" | "jobs"; current: boolean }) => {
    const pending = pendingFor(key)
    const nextValue = !current
    const cliCmd = `steve node policy set ${key}=${nextValue ? "on" : "off"}`
    return (
      <div key={key} className="flex flex-col gap-2 rounded-xl border border-border/70 bg-muted/20 p-3.5" data-policy-item={key}>
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div className="min-w-0 flex-1 space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <span className="type-callout font-medium text-foreground">{t(`devices:sandbox.policy.fields.${key}.title`)}</span>
              <Badge tone={current ? "success" : "neutral"} size="sm" dot>
                {t(current ? "devices:sandbox.policy.stateOn" : "devices:sandbox.policy.stateOff")}
              </Badge>
            </div>
            <p className="type-footnote text-muted-foreground">{t(`devices:sandbox.policy.fields.${key}.what`)}</p>
            <p className="type-caption text-warning-foreground/90">{t(`devices:sandbox.policy.fields.${key}.risk`)}</p>
          </div>
          {st.owner && (
            <Button
              size="sm"
              variant={nextValue ? "default" : "outline"}
              disabled={!canRequest || (pending != null && pending.change.key !== "max_permissions" && pending.change.value === nextValue)}
              onClick={() => {
                const change: NodePolicyChange =
                  key === "exec"
                    ? { key: "exec", value: nextValue }
                    : key === "full_network"
                      ? { key: "full_network", value: nextValue }
                      : { key: "jobs", value: nextValue }
                void submitChange(change)
              }}
              data-policy-request={key}
            >
              {busyKey === key && <Spinner className="size-3.5" />}
              {t(nextValue ? "devices:sandbox.policy.requestEnable" : "devices:sandbox.policy.requestDisable")}
            </Button>
          )}
        </div>
        {pending && renderPendingBox(pending)}
        <div className="flex flex-col gap-1" data-policy-cli={key}>
          <span className="type-caption text-muted-foreground">{t("devices:sandbox.policy.localCliLabel")}</span>
          <CodeBlock wrap code={cliCmd} language="bash" />
        </div>
      </div>
    )
  }

  const maxPermPending = pendingFor("max_permissions")
  const maxPermCli = `steve node policy set max_permissions=${selectedPerm}`

  return (
    <div className="flex flex-col gap-3 border-t border-border/70 px-5 py-4" data-node-execution-policy={execStatus}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="space-y-0.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="type-callout font-medium text-foreground">{t("devices:sandbox.execPolicyTitle")}</span>
            <Badge
              tone={execStatus === "allowed" ? "success" : execStatus === "denied" ? "warning" : "neutral"}
              size="sm"
              dot={execStatus !== "unknown"}
            >
              {t(`devices:sandbox.execPolicyState.${execStatus}`)}
            </Badge>
          </div>
          <p className="type-footnote text-muted-foreground" data-policy-security-note>
            {t("devices:sandbox.policy.securityBoundaryNote")}
          </p>
        </div>
      </div>

      {!v.linked && (
        <div className="flex items-start gap-2 rounded-lg border border-warning/35 bg-warning/8 px-3 py-2.5 type-footnote text-foreground" data-policy-banner="offline">
          <WifiOffIcon className="mt-0.5 size-4 shrink-0 text-warning" />
          <span>{t("devices:sandbox.policy.offlineBanner")}</span>
        </div>
      )}

      {v.linked && !livePolicy?.configurable && (
        <div className="flex items-start gap-2 rounded-lg border border-border bg-muted/40 px-3 py-2.5 type-footnote text-muted-foreground" data-policy-banner="legacy">
          <ShieldCheckIcon className="mt-0.5 size-4 shrink-0" />
          <span>{t("devices:sandbox.policy.legacyBanner")}</span>
        </div>
      )}

      {livePolicy?.reload_error && (
        <div className="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2.5 type-footnote text-destructive" data-policy-banner="reload_error">
          <AlertTriangleIcon className="mt-0.5 size-4 shrink-0" />
          <span>{t("devices:sandbox.policy.reloadErrorBanner", { error: livePolicy.reload_error })}</span>
        </div>
      )}

      {errorMsg && (
        <div className="rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2 type-footnote text-destructive" data-policy-error>
          {errorMsg}
        </div>
      )}

      {/* exec is first because missing exec blocks one-click installs/upgrades and commands */}
      {renderBoolRow(boolItems[0])}

      {/* max_permissions ceiling uses affectUI AutonomyChoice */}
      <div className="flex flex-col gap-2.5 rounded-xl border border-border/70 bg-muted/20 p-3.5" data-policy-item="max_permissions">
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div className="min-w-0 flex-1 space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <span className="type-callout font-medium text-foreground">{t("devices:sandbox.policy.fields.max_permissions.title")}</span>
              <Badge tone={currentPolicy.max_permissions === "full_access" ? "warning" : "info"} size="sm" dot>
                {t(`devices:sandbox.policy.permissionModes.${currentPolicy.max_permissions}.name`)}
              </Badge>
            </div>
            <p className="type-footnote text-muted-foreground">{t("devices:sandbox.policy.fields.max_permissions.what")}</p>
            <p className="type-caption text-warning-foreground/90">{t("devices:sandbox.policy.fields.max_permissions.risk")}</p>
          </div>
          {st.owner && (
            <Button
              size="sm"
              variant="outline"
              disabled={!canRequest || selectedPerm === currentPolicy.max_permissions}
              onClick={() => void submitChange({ key: "max_permissions", value: selectedPerm })}
              data-policy-request="max_permissions"
            >
              {busyKey === "max_permissions" && <Spinner className="size-3.5" />}
              {t("devices:sandbox.policy.requestChange")}
            </Button>
          )}
        </div>
        <AutonomyChoice<NodePolicyPermission>
          testId="node-policy-max-permissions"
          label={t("devices:sandbox.policy.fields.max_permissions.title")}
          value={selectedPerm}
          onChange={setSelectedPerm}
          disabled={!st.owner}
          options={PERMISSION_MODES.map((mode) => ({
            value: mode,
            name: t(`devices:sandbox.policy.permissionModes.${mode}.name`),
            text: t(`devices:sandbox.policy.permissionModes.${mode}.text`),
          }))}
          means={
            selectedPerm === "full_access"
              ? t("devices:sandbox.policy.permissionFullAccessMeans")
              : t("devices:sandbox.policy.permissionCurrentMeans", {
                  mode: t(`devices:sandbox.policy.permissionModes.${currentPolicy.max_permissions}.name`),
                })
          }
        />
        {maxPermPending && renderPendingBox(maxPermPending)}
        <div className="flex flex-col gap-1" data-policy-cli="max_permissions">
          <span className="type-caption text-muted-foreground">{t("devices:sandbox.policy.localCliLabel")}</span>
          <CodeBlock wrap code={maxPermCli} language="bash" />
        </div>
      </div>

      {renderBoolRow(boolItems[1])}
      {renderBoolRow(boolItems[2])}
    </div>
  )
}
