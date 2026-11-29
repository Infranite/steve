import { useEffect, useMemo, useState } from "react"
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Spinner } from "@/components/ui/spinner"
import { useT } from "@/i18n"
import { clip } from "@/thread/topics"

const NEW_CYCLE_GOAL_PREVIEW_CHARS = 120

export type ItemConfirmAction =
  | { kind: "pause"; itemId: string }
  | { kind: "resume"; itemId: string }
  | { kind: "drop"; itemId: string }
  | { kind: "done"; itemId: string }
  | { kind: "new_cycle"; itemId: string; goal?: string }
  | { kind: "bulk_pause"; ids: string[] }
  | { kind: "bulk_resume"; ids: string[] }
  | { kind: "bulk_drop"; ids: string[] }

/**
 * Shared confirmation dialog guarding every state-changing action on items
 * (pause, resume, drop, mark done, start new cycle, and bulk pause/resume/drop)
 * across ItemView, DecisionCard, RunningNowPill, and ItemsView.
 */
export function ItemActionConfirmDialog({
  action,
  onClose,
  onConfirm,
}: {
  action: ItemConfirmAction | null
  onClose: () => void
  onConfirm: (action: ItemConfirmAction) => Promise<void> | void
}) {
  const t = useT()
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    if (!action) setBusy(false)
  }, [action])

  const copy = useMemo(() => {
    if (!action) return null
    switch (action.kind) {
      case "pause":
        return {
          title: t("views:item.confirm.pauseTitle", { id: action.itemId }),
          desc: t("views:item.confirm.pauseDesc"),
          ok: t("views:item.confirm.pauseOk"),
          destructive: false,
        }
      case "resume":
        return {
          title: t("views:item.confirm.resumeTitle", { id: action.itemId }),
          desc: t("views:item.confirm.resumeDesc"),
          ok: t("views:item.confirm.resumeOk"),
          destructive: false,
        }
      case "drop":
        return {
          title: t("views:item.dropTitle", { id: action.itemId }),
          desc: t("views:item.dropDesc"),
          ok: t("views:item.confirm.dropOk"),
          destructive: true,
        }
      case "done":
        return {
          title: t("views:item.confirm.doneTitle", { id: action.itemId }),
          desc: t("views:item.confirm.doneDesc"),
          ok: t("views:item.confirm.doneOk"),
          destructive: false,
        }
      case "new_cycle": {
        const trimmed = action.goal?.trim()
        return {
          title: t("views:item.confirm.newCycleTitle", { id: action.itemId }),
          desc: trimmed
            ? t("views:item.confirm.newCycleWithGoalDesc", { goal: clip(trimmed, NEW_CYCLE_GOAL_PREVIEW_CHARS) })
            : t("views:item.confirm.newCycleDesc"),
          ok: t("views:item.confirm.newCycleOk"),
          destructive: false,
        }
      }
      case "bulk_pause":
        return {
          title: t("views:item.confirm.bulkPauseTitle", { count: action.ids.length }),
          desc: t("views:item.confirm.bulkPauseDesc"),
          ok: t("views:item.confirm.pauseOk"),
          destructive: false,
        }
      case "bulk_resume":
        return {
          title: t("views:item.confirm.bulkResumeTitle", { count: action.ids.length }),
          desc: t("views:item.confirm.bulkResumeDesc"),
          ok: t("views:item.confirm.resumeOk"),
          destructive: false,
        }
      case "bulk_drop":
        return {
          title: t("views:item.confirm.bulkDropTitle", { count: action.ids.length }),
          desc: t("views:item.confirm.bulkDropDesc"),
          ok: t("views:item.confirm.dropOk"),
          destructive: true,
        }
    }
  }, [action, t])

  const submit = async () => {
    if (!action || busy) return
    setBusy(true)
    try {
      await onConfirm(action)
      onClose()
    } finally {
      setBusy(false)
    }
  }

  return (
    <AlertDialog open={!!action} onOpenChange={(o) => { if (!o && !busy) onClose() }}>
      <AlertDialogContent
        size="sm"
        data-confirm-dialog={action?.kind}
        data-drop-popover={action?.kind === "drop" || action?.kind === "bulk_drop" ? "" : undefined}
      >
        <AlertDialogHeader>
          <AlertDialogTitle>{copy?.title}</AlertDialogTitle>
          <AlertDialogDescription>{copy?.desc}</AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={busy} data-confirm-cancel>
            {t("common:action.cancel")}
          </AlertDialogCancel>
          <AlertDialogAction
            variant={copy?.destructive ? "destructive" : "default"}
            disabled={busy}
            onClick={() => void submit()}
            data-confirm-ok={action?.kind}
            data-drop-confirm={action?.kind === "drop" || action?.kind === "bulk_drop" ? "" : undefined}
          >
            {busy && <Spinner className="size-3.5" />}
            {copy?.ok}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}
