/* Execution policy section for Node Access tab:
 * - Plain-language description + risk note for all 4 policy.json fields (exec, max_permissions, full_network, jobs).
 * - Safe-direction tightening ("off" / lower ceiling) applies immediately without host confirmation or passkey.
 * - Widening uses a host-approved Node-verified WebAuthn passkey (with plain-language risk confirmation modal)
 *   whenever a passkey is enrolled for this origin, while always keeping host-local confirmation available.
 * - Passkey enrollment (queued for `steve node policy approve`) and revocation live alongside the policy items.
 * - Per-item single-line CLI commands replace full JSON edits and restart advice. */
import { useEffect, useState } from "react"
import { AlertTriangleIcon, FingerprintIcon, KeyRoundIcon, ShieldAlertIcon, ShieldCheckIcon, WifiOffIcon } from "lucide-react"
import {
  api,
  type NodePolicyChange,
  type NodePolicyChangeDirection,
  type NodePolicyKey,
  type NodePolicyPasskeyEnrollmentView,
  type NodePolicyPasskeyView,
  type NodePolicyPermission,
  type NodePolicyRequestView,
  type NodePolicyState,
  type NodePolicyView,
} from "@/api"
import { AutonomyChoice } from "@/components/affect/agent-permissions"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { CodeBlock } from "@/components/ui/code-block"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { TextField } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import type { NodeView } from "@/device-model"
import { useDevices } from "@/devices-data"
import type { NodeActions } from "@/devices-node-actions"
import { useT } from "@/i18n"
import { date } from "@/i18n/format"
import { st, toast, useStore } from "@/store"
import { createPasskey, getAssertion, webauthnAvailable, webauthnError } from "@/vault/webauthn"

const PERMISSION_MODES: NodePolicyPermission[] = ["plan", "ask", "accept_edits", "auto", "full_access"]

function defaultDeviceLabel(): string {
  if (typeof navigator === "undefined") return "This device"
  const u = navigator.userAgent
  if (/iPhone/.test(u)) return "iPhone"
  if (/iPad/.test(u)) return "iPad"
  if (/Mac/.test(u)) return "MacBook / Mac"
  if (/Windows/.test(u)) return "Windows PC"
  if (/Android/.test(u)) return "Android"
  return "Browser passkey"
}

export function classifyChange(current: NodePolicyView, change: NodePolicyChange): NodePolicyChangeDirection {
  if (change.key === "max_permissions") {
    const curRank = PERMISSION_MODES.indexOf(current.max_permissions)
    const nextRank = PERMISSION_MODES.indexOf(change.value)
    if (nextRank === curRank) return "no_op"
    return nextRank > curRank ? "widen" : "tighten"
  }
  const curVal = current[change.key]
  if (change.value === curVal) return "no_op"
  return change.value ? "widen" : "tighten"
}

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

function currentFieldChange(policy: NodePolicyView, key: NodePolicyKey): NodePolicyChange {
  switch (key) {
    case "max_permissions":
      return { key: "max_permissions", value: policy.max_permissions }
    case "exec":
      return { key: "exec", value: policy.exec }
    case "full_network":
      return { key: "full_network", value: policy.full_network }
    case "jobs":
      return { key: "jobs", value: policy.jobs }
  }
}

function assignmentForChange(change: NodePolicyChange): string {
  if (change.key === "max_permissions") return `max_permissions=${change.value}`
  return `${change.key}=${change.value ? "on" : "off"}`
}

function rawValueForChange(change: NodePolicyChange): string {
  if (change.key === "max_permissions") return change.value
  return String(change.value)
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
  const [overrideState, setOverrideState] = useState<NodePolicyState | null>(null)
  const [busyKey, setBusyKey] = useState<NodePolicyKey | "cancel" | "enroll" | "revoke" | null>(null)
  const [errorMsg, setErrorMsg] = useState("")
  const [relaxTarget, setRelaxTarget] = useState<NodePolicyChange | null>(null)
  const [relaxBusy, setRelaxBusy] = useState(false)
  const [relaxError, setRelaxError] = useState("")
  const [enrollLabel, setEnrollLabel] = useState(defaultDeviceLabel)

  useEffect(() => {
    setOverrideState(null)
    setErrorMsg("")
  }, [v.id, hostPolicy])

  useEffect(() => {
    setRelaxTarget(null)
    setRelaxError("")
  }, [v.id])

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
  const canRequest = st.owner && configurable && busyKey === null && !relaxBusy
  const passkeySupported = !!livePolicy?.passkey_supported
  const currentOrigin = typeof window !== "undefined" ? window.location.origin : ""
  const enrolledPasskeys: NodePolicyPasskeyView[] = livePolicy?.passkeys ?? []
  const pendingEnrollments: NodePolicyPasskeyEnrollmentView[] = livePolicy?.pending_passkey_enrollments ?? []
  const matchingOriginPasskeys = enrolledPasskeys.filter((k) => k.origin === currentOrigin)
  const browserWebAuthn = webauthnAvailable()
  const canPasskeyRelax = passkeySupported && browserWebAuthn && matchingOriginPasskeys.length > 0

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

  const tightenChange = async (change: NodePolicyChange) => {
    if (!canRequest) return
    setBusyKey(change.key)
    setErrorMsg("")
    try {
      const res = await api.tightenNodePolicy(v.id, change)
      setOverrideState(res.policy)
      reloadNodes()
      toast(t("devices:sandbox.policy.tightenedToast", { assignment: assignmentForChange(change) }))
    } catch (e) {
      setErrorMsg((e as Error).message)
    } finally {
      setBusyKey(null)
    }
  }

  const cancelRequest = async (requestId: string) => {
    if (!st.owner || !v.linked || busyKey !== null || relaxBusy) return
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

  const openRelaxDialog = (change: NodePolicyChange) => {
    if (!canRequest) return
    setRelaxError("")
    setRelaxTarget(change)
  }

  const confirmRelaxWithPasskey = async () => {
    if (!relaxTarget || relaxBusy) return
    setRelaxBusy(true)
    setRelaxError("")
    try {
      const challenge = await api.startNodePolicyRelax(v.id, relaxTarget)
      const assertion = await getAssertion(challenge.options)
      const res = await api.finishNodePolicyRelax(v.id, {
        challenge_id: challenge.challenge_id,
        change: relaxTarget,
        assertion,
      })
      const assignment = assignmentForChange(relaxTarget)
      setRelaxTarget(null)
      setOverrideState(res.policy)
      reloadNodes()
      toast(t("devices:sandbox.policy.relaxedToast", { assignment }))
    } catch (e) {
      setRelaxError(e instanceof DOMException ? webauthnError(e) : (e as Error).message)
    } finally {
      setRelaxBusy(false)
    }
  }

  const enrollPasskey = async () => {
    if (!canRequest || !browserWebAuthn) return
    const label = enrollLabel.trim() || defaultDeviceLabel()
    setBusyKey("enroll")
    setErrorMsg("")
    try {
      const challenge = await api.startNodePolicyPasskeyRegister(v.id, label)
      const credential = await createPasskey(challenge.options)
      const res = await api.finishNodePolicyPasskeyRegister(v.id, {
        challenge_id: challenge.challenge_id,
        credential,
      })
      setOverrideState(res.policy)
      reloadNodes()
      toast(t("devices:sandbox.policy.passkeys.queuedToast", { label }))
    } catch (e) {
      setErrorMsg(e instanceof DOMException ? webauthnError(e) : (e as Error).message)
    } finally {
      setBusyKey(null)
    }
  }

  const revokePasskey = async (keyId: string) => {
    if (!canRequest) return
    setBusyKey("revoke")
    setErrorMsg("")
    try {
      const res = await api.revokeNodePolicyPasskey(v.id, keyId)
      setOverrideState(res.policy)
      reloadNodes()
      toast(t("devices:sandbox.policy.passkeys.revokedToast"))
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
        <CodeBlock code={approveCmd} language="bash" />
        {st.owner && v.linked && (
          <div className="flex justify-end">
            <Button
              size="sm"
              variant="outline"
              disabled={busyKey !== null || relaxBusy}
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
    const change: NodePolicyChange =
      key === "exec"
        ? { key: "exec", value: nextValue }
        : key === "full_network"
          ? { key: "full_network", value: nextValue }
          : { key: "jobs", value: nextValue }
    const direction = classifyChange(currentPolicy, change)
    const samePending = pending != null && pending.change.key !== "max_permissions" && pending.change.value === nextValue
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
            <div className="flex flex-wrap items-center justify-end gap-2">
              {direction === "tighten" && passkeySupported ? (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={!canRequest}
                  onClick={() => void tightenChange(change)}
                  data-policy-tighten={key}
                >
                  {busyKey === key && <Spinner className="size-3.5" />}
                  {t("devices:sandbox.policy.tightenDisable")}
                </Button>
              ) : direction === "widen" && canPasskeyRelax ? (
                <>
                  <Button
                    size="sm"
                    variant="default"
                    disabled={!canRequest}
                    onClick={() => openRelaxDialog(change)}
                    data-policy-relax={key}
                  >
                    <FingerprintIcon className="size-3.5" />
                    {t("devices:sandbox.policy.relaxWithPasskey")}
                  </Button>
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={!canRequest || samePending}
                    onClick={() => void submitChange(change)}
                    data-policy-request={key}
                  >
                    {busyKey === key && <Spinner className="size-3.5" />}
                    {t("devices:sandbox.policy.confirmOnHost")}
                  </Button>
                </>
              ) : (
                <Button
                  size="sm"
                  variant={nextValue ? "default" : "outline"}
                  disabled={!canRequest || samePending}
                  onClick={() => void submitChange(change)}
                  data-policy-request={key}
                >
                  {busyKey === key && <Spinner className="size-3.5" />}
                  {t(nextValue ? "devices:sandbox.policy.requestEnable" : "devices:sandbox.policy.requestDisable")}
                </Button>
              )}
            </div>
          )}
        </div>
        {pending && renderPendingBox(pending)}
        <div className="flex flex-col gap-1" data-policy-cli={key}>
          <span className="type-caption text-muted-foreground">{t("devices:sandbox.policy.localCliLabel")}</span>
          <CodeBlock code={cliCmd} language="bash" />
        </div>
      </div>
    )
  }

  const maxPermPending = pendingFor("max_permissions")
  const maxPermChange: NodePolicyChange = { key: "max_permissions", value: selectedPerm }
  const maxPermDirection = classifyChange(currentPolicy, maxPermChange)
  const sameMaxPermPending = maxPermPending?.change.key === "max_permissions" && maxPermPending.change.value === selectedPerm
  const maxPermCli = `steve node policy set max_permissions=${selectedPerm}`

  const relaxFromChange = relaxTarget ? currentFieldChange(currentPolicy, relaxTarget.key) : null

  return (
    <div className="flex flex-col gap-3 border-t border-border/70 px-5 py-4" data-node-execution-policy={execStatus}>
      <Dialog open={!!relaxTarget} onOpenChange={(open) => { if (!open && !relaxBusy) setRelaxTarget(null) }}>
        <DialogContent data-policy-relax-dialog>
          {relaxTarget && relaxFromChange && (
            <>
              <DialogHeader>
                <DialogTitle>{t("devices:sandbox.policy.relaxDialog.title")}</DialogTitle>
                <DialogDescription>
                  {t("devices:sandbox.policy.relaxDialog.sub", { name: v.name, id: v.id })}
                </DialogDescription>
              </DialogHeader>
              <div className="flex flex-col gap-3">
                <div className="rounded-xl border border-border/70 bg-muted/30 p-3.5 space-y-2" data-policy-relax-summary>
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="type-callout font-medium text-foreground">
                      {t(`devices:sandbox.policy.fields.${relaxTarget.key}.title`)}
                    </span>
                    <code className="rounded bg-muted px-1.5 py-0.5 font-mono type-caption text-foreground">
                      {assignmentForChange(relaxTarget)}
                    </code>
                  </div>
                  <div className="flex flex-wrap items-center gap-2 type-callout">
                    <Badge tone="neutral" size="sm">
                      {policyValueText(t, relaxFromChange)} ({rawValueForChange(relaxFromChange)})
                    </Badge>
                    <span className="text-muted-foreground" aria-hidden>→</span>
                    <Badge tone="warning" size="sm">
                      {policyValueText(t, relaxTarget)} ({rawValueForChange(relaxTarget)})
                    </Badge>
                  </div>
                  <p className="type-footnote text-muted-foreground">
                    {t(`devices:sandbox.policy.fields.${relaxTarget.key}.what`)}
                  </p>
                  <p className="type-caption text-warning-foreground/90">
                    {t(`devices:sandbox.policy.fields.${relaxTarget.key}.risk`)}
                  </p>
                </div>

                <div
                  className="flex items-start gap-2 rounded-lg border border-warning/35 bg-warning/8 px-3 py-2.5 type-footnote text-foreground"
                  data-policy-relax-residual-warning
                >
                  <ShieldAlertIcon className="mt-0.5 size-4 shrink-0 text-warning" />
                  <span>{t("devices:sandbox.policy.relaxDialog.residualRiskNotice")}</span>
                </div>

                {relaxError && (
                  <div
                    className="rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2 type-footnote text-destructive"
                    data-policy-relax-error
                  >
                    {relaxError}
                  </div>
                )}
              </div>
              <DialogFooter>
                <Button variant="ghost" disabled={relaxBusy} onClick={() => setRelaxTarget(null)}>
                  {t("common:action.cancel")}
                </Button>
                <Button
                  variant="outline"
                  disabled={relaxBusy || busyKey !== null}
                  onClick={() => {
                    const target = relaxTarget
                    setRelaxTarget(null)
                    void submitChange(target)
                  }}
                  data-policy-relax-fallback-host
                >
                  {t("devices:sandbox.policy.relaxDialog.fallbackHost")}
                </Button>
                <Button
                  disabled={relaxBusy}
                  onClick={() => void confirmRelaxWithPasskey()}
                  data-policy-relax-confirm
                >
                  {relaxBusy ? <Spinner className="size-3.5" /> : <FingerprintIcon className="size-3.5" />}
                  {t("devices:sandbox.policy.relaxDialog.confirm")}
                </Button>
              </DialogFooter>
            </>
          )}
        </DialogContent>
      </Dialog>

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
            <div className="flex flex-wrap items-center justify-end gap-2">
              {maxPermDirection === "tighten" && passkeySupported ? (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={!canRequest}
                  onClick={() => void tightenChange(maxPermChange)}
                  data-policy-tighten="max_permissions"
                >
                  {busyKey === "max_permissions" && <Spinner className="size-3.5" />}
                  {t("devices:sandbox.policy.tightenLower")}
                </Button>
              ) : maxPermDirection === "widen" && canPasskeyRelax ? (
                <>
                  <Button
                    size="sm"
                    variant="default"
                    disabled={!canRequest}
                    onClick={() => openRelaxDialog(maxPermChange)}
                    data-policy-relax="max_permissions"
                  >
                    <FingerprintIcon className="size-3.5" />
                    {t("devices:sandbox.policy.relaxWithPasskey")}
                  </Button>
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={!canRequest || sameMaxPermPending}
                    onClick={() => void submitChange(maxPermChange)}
                    data-policy-request="max_permissions"
                  >
                    {busyKey === "max_permissions" && <Spinner className="size-3.5" />}
                    {t("devices:sandbox.policy.confirmOnHost")}
                  </Button>
                </>
              ) : (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={!canRequest || maxPermDirection === "no_op" || sameMaxPermPending}
                  onClick={() => void submitChange(maxPermChange)}
                  data-policy-request="max_permissions"
                >
                  {busyKey === "max_permissions" && <Spinner className="size-3.5" />}
                  {t("devices:sandbox.policy.requestChange")}
                </Button>
              )}
            </div>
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
          <CodeBlock code={maxPermCli} language="bash" />
        </div>
      </div>

      {renderBoolRow(boolItems[1])}
      {renderBoolRow(boolItems[2])}

      {(passkeySupported || enrolledPasskeys.length > 0 || pendingEnrollments.length > 0) && (
        <div className="flex flex-col gap-3 rounded-xl border border-border/70 bg-muted/20 p-3.5" data-policy-passkeys>
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div className="space-y-0.5">
              <div className="flex flex-wrap items-center gap-2">
                <KeyRoundIcon className="size-4 text-muted-foreground" aria-hidden />
                <span className="type-callout font-medium text-foreground">{t("devices:sandbox.policy.passkeys.title")}</span>
                <Badge tone={enrolledPasskeys.length > 0 ? "info" : "neutral"} size="sm">
                  {t("devices:sandbox.policy.passkeys.count", { n: enrolledPasskeys.length })}
                </Badge>
              </div>
              <p className="type-footnote text-muted-foreground">{t("devices:sandbox.policy.passkeys.sub")}</p>
            </div>
          </div>

          {enrolledPasskeys.length > 0 ? (
            <ul className="flex flex-col gap-2">
              {enrolledPasskeys.map((k) => {
                const originMatch = k.origin === currentOrigin
                return (
                  <li
                    key={k.id}
                    className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border/70 bg-background/60 px-3 py-2"
                    data-policy-passkey={k.id}
                  >
                    <div className="min-w-0 flex-1 space-y-0.5">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="type-callout font-medium text-foreground">{k.label}</span>
                        <Badge tone={originMatch ? "success" : "neutral"} size="sm">{k.rp_id}</Badge>
                        {!originMatch && (
                          <Badge tone="warning" size="sm">{t("devices:sandbox.policy.passkeys.otherOriginBadge")}</Badge>
                        )}
                      </div>
                      <div className="flex flex-wrap gap-x-2.5 gap-y-0.5 type-caption text-muted-foreground">
                        <span className="font-mono">{k.fingerprint}</span>
                        <span>{t("devices:sandbox.policy.passkeys.enrolledAt", { at: date(k.enrolled_at, { dateStyle: "short", timeStyle: "short" }) })}</span>
                        <span>
                          {k.last_used_at
                            ? t("devices:sandbox.policy.passkeys.lastUsedAt", { at: date(k.last_used_at, { dateStyle: "short", timeStyle: "short" }) })
                            : t("devices:sandbox.policy.passkeys.neverUsed")}
                        </span>
                      </div>
                    </div>
                    {st.owner && (
                      <Button
                        size="xs"
                        variant="outline"
                        disabled={!v.linked || v.state !== "active" || busyKey !== null || relaxBusy}
                        onClick={() => void revokePasskey(k.id)}
                        data-policy-passkey-revoke={k.id}
                      >
                        {busyKey === "revoke" && <Spinner className="size-3" />}
                        {t("devices:sandbox.policy.passkeys.revoke")}
                      </Button>
                    )}
                  </li>
                )
              })}
            </ul>
          ) : (
            <p className="type-footnote text-muted-foreground" data-policy-passkeys-empty>
              {t("devices:sandbox.policy.passkeys.empty")}
            </p>
          )}

          {enrolledPasskeys.length > 0 && matchingOriginPasskeys.length === 0 && (
            <p className="type-caption text-warning-foreground/90" data-policy-passkeys-origin-mismatch>
              {t("devices:sandbox.policy.passkeys.originMismatch", { origin: currentOrigin })}
            </p>
          )}

          {pendingEnrollments.map((p) => {
            const approveCmd = `steve node policy approve ${p.request_id}`
            return (
              <div
                key={p.request_id}
                className="flex flex-col gap-2 rounded-lg border border-warning/35 bg-warning/8 px-3 py-2.5"
                data-policy-passkey-pending={p.request_id}
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge tone="warning" size="sm" dot>{t("devices:sandbox.policy.pendingBadge")}</Badge>
                    <span className="type-footnote font-medium text-foreground">
                      {t("devices:sandbox.policy.passkeys.pendingTitle", { label: p.label })}
                    </span>
                    <span className="font-mono type-caption text-muted-foreground">{p.fingerprint}</span>
                  </div>
                  <span className="type-caption text-muted-foreground">
                    {t("devices:sandbox.policy.pendingExpires", { mins: formatExpiryMins(p.expires_at) })}
                  </span>
                </div>
                <p className="type-caption text-muted-foreground">{t("devices:sandbox.policy.passkeys.pendingHint")}</p>
                <CodeBlock code={approveCmd} language="bash" />
                {st.owner && v.linked && (
                  <div className="flex justify-end">
                    <Button
                      size="sm"
                      variant="outline"
                      disabled={busyKey !== null || relaxBusy}
                      onClick={() => void cancelRequest(p.request_id)}
                      data-policy-cancel={p.request_id}
                    >
                      {busyKey === "cancel" && <Spinner className="size-3.5" />}
                      {t("devices:sandbox.policy.cancelRequest")}
                    </Button>
                  </div>
                )}
              </div>
            )
          })}

          {st.owner && passkeySupported && (
            !browserWebAuthn ? (
              <p className="type-footnote text-muted-foreground" data-policy-passkey-unavailable>
                {t("devices:sandbox.policy.passkeys.unavailable")}
              </p>
            ) : (
              <form
                className="flex flex-wrap items-center gap-2"
                onSubmit={(e) => {
                  e.preventDefault()
                  void enrollPasskey()
                }}
                data-policy-passkey-enroll-form
              >
                <TextField
                  size="sm"
                  className="min-w-[12rem] flex-1"
                  aria-label={t("devices:sandbox.policy.passkeys.labelAria")}
                  maxLength={64}
                  value={enrollLabel}
                  onChange={(e) => setEnrollLabel(e.target.value)}
                  placeholder={t("devices:sandbox.policy.passkeys.labelPlaceholder")}
                  disabled={!canRequest}
                  data-policy-passkey-label
                />
                <Button
                  size="sm"
                  variant="outline"
                  type="submit"
                  disabled={!canRequest || !enrollLabel.trim()}
                  data-policy-passkey-enroll
                >
                  {busyKey === "enroll" ? <Spinner className="size-3.5" /> : <FingerprintIcon className="size-3.5" />}
                  {t("devices:sandbox.policy.passkeys.enroll")}
                </Button>
              </form>
            )
          )}
        </div>
      )}
    </div>
  )
}
