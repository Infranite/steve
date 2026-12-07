import { useEffect, useState } from "react"
import { api, type RAdminNode, type RAdminNodeAction } from "@/api"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Spinner } from "@/components/ui/spinner"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { agoText } from "@/device-model"
import { useDevices } from "@/devices-data"
import { Chip } from "@/devices-ui"
import { adminNodeActions, adminNodeOwnerLabel, adminNodeStatus, sortAdminNodes, type AdminNodeStatus } from "@/hub-admin-nodes-model"
import { useT } from "@/i18n"
import { toast } from "@/store"
import { Blank, Panel, Section } from "@/ui"

const STATUS_TONE: Record<AdminNodeStatus, "success" | "warning" | "danger" | "info" | "neutral"> = {
  online: "success",
  offline: "neutral",
  paused: "warning",
  pending: "info",
  revoked: "danger",
}

const STATUS_KEY = {
  online: "manage:hubDevices.allNodesStatusOnline",
  offline: "manage:hubDevices.allNodesStatusOffline",
  paused: "manage:hubDevices.allNodesStatusPaused",
  pending: "manage:hubDevices.allNodesStatusPending",
  revoked: "manage:hubDevices.allNodesStatusRevoked",
} as const satisfies Record<AdminNodeStatus, string>

const TOAST_KEY = {
  pause: "manage:hubDevices.allNodesPausedToast",
  resume: "manage:hubDevices.allNodesResumedToast",
  revoke: "manage:hubDevices.allNodesRevokedToast",
} as const satisfies Record<RAdminNodeAction, string>

type PendingAction = { node: RAdminNode; action: RAdminNodeAction }

export function HubAdminNodesSection() {
  const t = useT()
  const { adminNodes, adminNodesOff, adminNodesError, refreshAdminNodes, acquireAdminNodes } = useDevices()
  const [pending, setPending] = useState<PendingAction | null>(null)
  const [busy, setBusy] = useState(false)
  const [submitError, setSubmitError] = useState("")

  useEffect(() => acquireAdminNodes(), [acquireAdminNodes])

  const ownerLabels = {
    systemOwner: t("manage:hubDevices.allNodesSystemOwner"),
    unnamed: t("manage:hubDevices.allNodesUnnamed"),
  }
  const sorted = adminNodes ? sortAdminNodes(adminNodes) : []

  const openConfirm = (node: RAdminNode, action: RAdminNodeAction) => {
    setSubmitError("")
    setPending({ node, action })
  }

  const closeConfirm = () => {
    if (busy) return
    setSubmitError("")
    setPending(null)
  }

  const confirmAction = async () => {
    if (!pending || busy) return
    setBusy(true)
    setSubmitError("")
    try {
      await api.adminNodeAction(pending.node.node_id, pending.action)
      await refreshAdminNodes()
      toast(t(TOAST_KEY[pending.action], { name: pending.node.name }))
      setPending(null)
    } catch (e) {
      setSubmitError((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  const renderOwnerMeta = (n: RAdminNode) => {
    const ownerLabel = adminNodeOwnerLabel(n, ownerLabels)
    const showAdminTag = !n.local && n.owner_role === "owner" && !n.is_mine
    return (
      <span className="inline-flex min-w-0 flex-wrap items-center gap-1.5">
        <span className="text-foreground [overflow-wrap:anywhere]">{ownerLabel}</span>
        {n.is_mine && <Chip tone="info">{t("manage:hubDevices.allNodesOwnerMine")}</Chip>}
        {showAdminTag && <Chip tone="neutral">{t("manage:hubDevices.allNodesOwnerRoleAdmin")}</Chip>}
      </span>
    )
  }

  const renderButtons = (n: RAdminNode, justifyEnd: boolean) => {
    const actions = adminNodeActions(n)
    if (actions.length === 0) {
      return justifyEnd ? <span className="type-footnote text-muted-foreground">—</span> : null
    }
    return (
      <div className={justifyEnd ? "flex flex-wrap items-center justify-end gap-1.5" : "flex flex-wrap items-center gap-1.5"}>
        {actions.includes("pause") && (
          <Button
            size="xs"
            variant="outline"
            onClick={() => openConfirm(n, "pause")}
            data-admin-node-pause={n.node_id}
          >
            {t("manage:hubDevices.allNodesActionPause")}
          </Button>
        )}
        {actions.includes("resume") && (
          <Button
            size="xs"
            variant="outline"
            onClick={() => openConfirm(n, "resume")}
            data-admin-node-resume={n.node_id}
          >
            {t("manage:hubDevices.allNodesActionResume")}
          </Button>
        )}
        {actions.includes("revoke") && (
          <Button
            size="xs"
            variant="ghost"
            className="text-destructive hover:bg-destructive/10 hover:text-destructive"
            onClick={() => openConfirm(n, "revoke")}
            data-admin-node-revoke={n.node_id}
          >
            {t("manage:hubDevices.allNodesActionRevoke")}
          </Button>
        )}
      </div>
    )
  }

  let body: React.ReactNode
  if (adminNodesOff) {
    body = <Blank>{t("manage:hubDevices.allNodesOff")}</Blank>
  } else if (adminNodesError && adminNodes === null) {
    body = <Blank className="border-destructive/30 text-destructive">{adminNodesError}</Blank>
  } else if (adminNodes === null) {
    body = <Blank>{t("manage:hubDevices.allNodesLoading")}</Blank>
  } else if (sorted.length === 0) {
    body = <Blank>{t("manage:hubDevices.allNodesEmpty")}</Blank>
  } else {
    body = (
      <div className="flex min-w-0 flex-col gap-3">
        {adminNodesError && (
          <div className="rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 type-footnote text-destructive">
            {adminNodesError}
          </div>
        )}
        <div className="hidden md:block">
          <Panel className="overflow-hidden">
            <Table data-admin-nodes-table>
              <TableHeader>
                <TableRow className="hover:bg-transparent">
                  <TableHead className="px-4">{t("manage:hubDevices.allNodesColComputer")}</TableHead>
                  <TableHead className="px-3">{t("manage:hubDevices.allNodesColOwner")}</TableHead>
                  <TableHead className="px-3">{t("manage:hubDevices.allNodesColStatus")}</TableHead>
                  <TableHead className="px-3">{t("manage:hubDevices.allNodesColVersion")}</TableHead>
                  <TableHead className="px-3">{t("manage:hubDevices.allNodesColLastSeen")}</TableHead>
                  <TableHead className="px-4 text-right">{t("manage:hubDevices.allNodesColActions")}</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {sorted.map((n) => {
                  const status = adminNodeStatus(n)
                  const lastSeenText = n.last_seen != null
                    ? agoText(n.last_seen)
                    : t("manage:hubDevices.allNodesNeverSeen")
                  return (
                    <TableRow key={n.node_id} data-admin-node={n.node_id} data-admin-node-state={n.state}>
                      <TableCell className="px-4 py-2.5 whitespace-normal">
                        <div className="flex min-w-0 flex-col gap-0.5">
                          <span className="flex min-w-0 flex-wrap items-center gap-1.5 font-medium text-foreground [overflow-wrap:anywhere]">
                            <span>{n.name}</span>
                            {n.local && <Chip tone="neutral">{t("manage:hubDevices.allNodesLocalTag")}</Chip>}
                          </span>
                          {n.state === "revoked" && n.revoked_by_name && (
                            <span className="type-footnote text-muted-foreground">
                              {t("manage:hubDevices.allNodesRevokedBy", { actor: n.revoked_by_name })}
                            </span>
                          )}
                        </div>
                      </TableCell>
                      <TableCell className="px-3 py-2.5 whitespace-normal">
                        {renderOwnerMeta(n)}
                      </TableCell>
                      <TableCell className="px-3 py-2.5">
                        <Badge tone={STATUS_TONE[status]} size="sm" dot>
                          {t(STATUS_KEY[status])}
                        </Badge>
                      </TableCell>
                      <TableCell className="px-3 py-2.5 type-code text-muted-foreground">
                        {n.node_version || t("manage:hubDevices.allNodesVersionUnknown")}
                      </TableCell>
                      <TableCell className="px-3 py-2.5 type-footnote text-muted-foreground">
                        {lastSeenText}
                      </TableCell>
                      <TableCell className="px-4 py-2.5 text-right">
                        {renderButtons(n, true)}
                      </TableCell>
                    </TableRow>
                  )
                })}
              </TableBody>
            </Table>
          </Panel>
        </div>

        <div className="flex min-w-0 flex-col gap-2 md:hidden">
          {sorted.map((n) => {
            const status = adminNodeStatus(n)
            const lastSeenText = n.last_seen != null
              ? agoText(n.last_seen)
              : t("manage:hubDevices.allNodesNeverSeen")
            return (
              <Panel
                key={n.node_id}
                className="flex min-w-0 flex-col gap-2 px-4 py-3"
                data-admin-node-mobile={n.node_id}
                data-admin-node-state={n.state}
              >
                <div className="flex min-w-0 items-start justify-between gap-2">
                  <div className="flex min-w-0 flex-wrap items-center gap-1.5 font-medium text-foreground [overflow-wrap:anywhere]">
                    <span>{n.name}</span>
                    {n.local && <Chip tone="neutral">{t("manage:hubDevices.allNodesLocalTag")}</Chip>}
                  </div>
                  <Badge tone={STATUS_TONE[status]} size="sm" dot className="shrink-0">
                    {t(STATUS_KEY[status])}
                  </Badge>
                </div>
                <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 type-footnote text-muted-foreground">
                  {renderOwnerMeta(n)}
                  <span className="type-code">{n.node_version || t("manage:hubDevices.allNodesVersionUnknown")}</span>
                  <span>{lastSeenText}</span>
                </div>
                {n.state === "revoked" && n.revoked_by_name && (
                  <div className="type-footnote text-muted-foreground">
                    {t("manage:hubDevices.allNodesRevokedBy", { actor: n.revoked_by_name })}
                  </div>
                )}
                {renderButtons(n, false)}
              </Panel>
            )
          })}
        </div>
      </div>
    )
  }

  return (
    <Section label={t("manage:hubDevices.allNodesTitle")} data-hub-all-nodes-slot>
      {body}
      {pending && (
        <AdminNodeConfirmDialog
          pending={pending}
          ownerLabel={adminNodeOwnerLabel(pending.node, ownerLabels)}
          busy={busy}
          error={submitError}
          onClose={closeConfirm}
          onConfirm={() => void confirmAction()}
        />
      )}
    </Section>
  )
}

function AdminNodeConfirmDialog({
  pending,
  ownerLabel,
  busy,
  error,
  onClose,
  onConfirm,
}: {
  pending: PendingAction
  ownerLabel: string
  busy: boolean
  error: string
  onClose: () => void
  onConfirm: () => void
}) {
  const t = useT()
  const { node, action } = pending
  const isSelf = node.is_mine

  const title = action === "pause"
    ? t("manage:hubDevices.allNodesPauseTitle")
    : action === "resume"
      ? t("manage:hubDevices.allNodesResumeTitle")
      : t("manage:hubDevices.allNodesRevokeTitle")

  const desc = action === "pause"
    ? t(isSelf ? "manage:hubDevices.allNodesPauseDescMine" : "manage:hubDevices.allNodesPauseDescOther", { owner: ownerLabel, name: node.name })
    : action === "resume"
      ? t(isSelf ? "manage:hubDevices.allNodesResumeDescMine" : "manage:hubDevices.allNodesResumeDescOther", { owner: ownerLabel, name: node.name })
      : t(isSelf ? "manage:hubDevices.allNodesRevokeDescMine" : "manage:hubDevices.allNodesRevokeDescOther", { owner: ownerLabel, name: node.name })

  const confirmText = action === "pause"
    ? t("manage:hubDevices.allNodesPauseConfirm")
    : action === "resume"
      ? t("manage:hubDevices.allNodesResumeConfirm")
      : t("manage:hubDevices.allNodesRevokeConfirm")

  const dialogMarker = action === "pause"
    ? { "data-admin-node-pause-dialog": "" }
    : action === "resume"
      ? { "data-admin-node-resume-dialog": "" }
      : { "data-admin-node-revoke-dialog": "" }

  const confirmMarker = action === "pause"
    ? { "data-admin-node-pause-confirm": "" }
    : action === "resume"
      ? { "data-admin-node-resume-confirm": "" }
      : { "data-admin-node-revoke-confirm": "" }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="sm:max-w-md" {...dialogMarker}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{desc}</DialogDescription>
        </DialogHeader>
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 rounded-lg border border-border/70 bg-muted/40 px-3 py-2.5 type-footnote">
          <dt className="text-muted-foreground">{t("manage:hubDevices.allNodesColOwner")}</dt>
          <dd className="min-w-0 font-medium text-foreground [overflow-wrap:anywhere]">{ownerLabel}</dd>
          <dt className="text-muted-foreground">{t("manage:hubDevices.allNodesColComputer")}</dt>
          <dd className="min-w-0 font-medium text-foreground [overflow-wrap:anywhere]">{node.name}</dd>
        </dl>
        {error && (
          <p className="type-footnote text-destructive [overflow-wrap:anywhere]">{error}</p>
        )}
        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={busy}>
            {t("common:action.cancel")}
          </Button>
          <Button
            variant={action === "revoke" ? "destructive" : "default"}
            onClick={onConfirm}
            disabled={busy}
            {...confirmMarker}
          >
            {busy ? <Spinner className="size-4" /> : confirmText}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
