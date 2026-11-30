/* One-step CLI Device Flow sign-in modal (affectUI Dialog): launches login on the Node over RPC,
 * surfaces the verification URL + one-time user code without exposing tokens, and polls to completion. */
import { useCallback, useEffect, useRef, useState } from "react"
import { CheckCircle2Icon, CheckIcon, CopyIcon, ExternalLinkIcon, RefreshCwIcon } from "lucide-react"
import { api } from "@/api"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import type { HarnessLoginView } from "@/gen"
import { useT } from "@/i18n"

const POLL_MS = 1500
const COPY_MS = 1800

function countdown(expiresAt: number | undefined, now: number): string {
  if (!expiresAt) return ""
  const sec = Math.max(0, Math.floor((expiresAt - now) / 1000))
  return `${Math.floor(sec / 60)}:${String(sec % 60).padStart(2, "0")}`
}

export function HarnessLoginDialog({
  open,
  onClose,
  nodeId,
  nodeName,
  toolId,
  toolName,
  onSucceeded,
}: {
  open: boolean
  onClose: () => void
  nodeId: string
  nodeName: string
  toolId: string
  toolName: string
  onSucceeded: () => void
}) {
  const t = useT()
  const [session, setSession] = useState<HarnessLoginView | null>(null)
  const [error, setError] = useState("")
  const [copied, setCopied] = useState(false)
  const [now, setNow] = useState(Date.now())
  const opRef = useRef<string | null>(null)
  const notifiedSuccess = useRef(false)

  const start = useCallback(async () => {
    setError("")
    setSession(null)
    notifiedSuccess.current = false
    try {
      const s = await api.startNodeHarnessLogin(nodeId, toolId)
      opRef.current = s.operation
      setSession(s)
    } catch (e) {
      setError((e as Error).message)
    }
  }, [nodeId, toolId])

  useEffect(() => {
    if (!open) return
    void start()
    return () => {
      opRef.current = null
    }
  }, [open, start])

  useEffect(() => {
    if (!open) return
    const tick = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(tick)
  }, [open])

  const active = session != null && (session.state === "starting" || session.state === "awaiting_user")

  useEffect(() => {
    if (!open || !session?.operation || !active) return
    let live = true
    const poll = setInterval(async () => {
      try {
        const next = await api.getNodeHarnessLogin(nodeId, toolId, session.operation)
        if (!live) return
        setSession(next)
        if (next.state === "succeeded" && !notifiedSuccess.current) {
          notifiedSuccess.current = true
          onSucceeded()
        }
      } catch (e) {
        if (live) setError((e as Error).message)
      }
    }, POLL_MS)
    return () => {
      live = false
      clearInterval(poll)
    }
  }, [open, session?.operation, active, nodeId, toolId, onSucceeded])

  const cancelAndClose = async () => {
    const op = opRef.current ?? session?.operation
    if (op && active) {
      await api.cancelNodeHarnessLogin(nodeId, toolId, op).catch(() => {})
    }
    onClose()
  }

  const copyCode = async () => {
    if (!session?.user_code) return
    try {
      await navigator.clipboard.writeText(session.user_code)
      setCopied(true)
      setTimeout(() => setCopied(false), COPY_MS)
    } catch {
      // Clipboard blocked in non-HTTPS test contexts
    }
  }

  return (
    <Dialog open={open} onOpenChange={(next) => { if (!next) void cancelAndClose() }}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("devices:harnessLogin.title", { tool: toolName })}</DialogTitle>
          <DialogDescription>{t("devices:harnessLogin.desc", { node: nodeName })}</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-4" data-harness-login-dialog={toolId}>
          {error && (
            <p role="alert" className="rounded-lg bg-destructive/10 px-3 py-2 type-callout text-destructive" data-harness-login-error>
              {error}
            </p>
          )}

          {!error && (!session || session.state === "starting") && (
            <div className="flex items-center gap-2.5 py-2 type-callout text-muted-foreground" data-harness-login-state="starting">
              <Spinner />
              <span>{t("devices:harnessLogin.starting")}</span>
            </div>
          )}

          {session?.state === "awaiting_user" && (
            <div className="flex flex-col gap-3" data-harness-login-state="awaiting_user">
              {session.verification_url && (
                <div className="flex flex-col gap-1">
                  <span className="type-footnote text-muted-foreground">{t("devices:harnessLogin.stepOpen")}</span>
                  <a
                    href={session.verification_url}
                    target="_blank"
                    rel="noopener noreferrer"
                    className="devices-link inline-flex w-fit items-center gap-1.5 break-all type-callout font-medium"
                    data-harness-login-url
                  >
                    <span>{session.verification_url}</span>
                    <ExternalLinkIcon className="size-3.5 shrink-0" aria-hidden />
                  </a>
                </div>
              )}
              {session.user_code && (
                <div className="flex flex-col gap-1.5">
                  <span className="type-footnote text-muted-foreground">{t("devices:harnessLogin.stepCode")}</span>
                  <div className="flex items-center justify-between gap-3 rounded-lg bg-muted/70 px-3.5 py-2.5">
                    <code className="font-mono text-lg font-semibold tracking-wider text-foreground" data-harness-login-code>
                      {session.user_code}
                    </code>
                    <Button size="xs" variant="outline" onClick={() => void copyCode()} data-harness-login-copy>
                      {copied ? <CheckIcon /> : <CopyIcon />}
                      {t(copied ? "devices:harnessLogin.copied" : "devices:harnessLogin.copy")}
                    </Button>
                  </div>
                </div>
              )}
              <div className="flex items-center justify-between type-footnote tabular-nums text-muted-foreground">
                <span className="inline-flex items-center gap-1.5">
                  <Spinner className="size-3" />
                  {t("devices:harnessLogin.waiting")}
                </span>
                {session.expires_at && (
                  <span>{t("devices:harnessLogin.expires", { time: countdown(session.expires_at, now) })}</span>
                )}
              </div>
            </div>
          )}

          {session?.state === "succeeded" && (
            <div className="flex items-center gap-2 rounded-lg bg-success/10 px-3 py-2.5 type-callout text-success" data-harness-login-state="succeeded">
              <CheckCircle2Icon className="size-4 shrink-0" aria-hidden />
              <span>{t("devices:harnessLogin.succeeded", { tool: toolName })}</span>
            </div>
          )}

          {session?.state === "failed" && !error && (
            <p role="alert" className="rounded-lg bg-destructive/10 px-3 py-2 type-callout text-destructive" data-harness-login-state="failed">
              {session.message || t("devices:harnessLogin.failed")}
            </p>
          )}
        </div>
        <DialogFooter>
          {session?.state === "succeeded" ? (
            <Button size="sm" onClick={onClose} data-harness-login-done>{t("devices:add.done")}</Button>
          ) : (
            <>
              {(error || session?.state === "failed" || session?.state === "cancelled") && (
                <Button size="sm" variant="outline" onClick={() => void start()} data-harness-login-retry>
                  <RefreshCwIcon />{t("devices:upgrade.retry")}
                </Button>
              )}
              <Button size="sm" variant="outline" onClick={() => void cancelAndClose()} data-harness-login-cancel>
                {t("common:action.cancel")}
              </Button>
            </>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
