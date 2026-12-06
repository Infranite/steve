/** Identity detail drawer and reusable readable identity rows for People / Contacts pages. */
import { useEffect, useRef, useState } from "react"
import { CheckIcon, ChevronRightIcon, CopyIcon, ExternalLinkIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet"
import { useT } from "@/i18n"
import { copyText } from "@/lib/clipboard"
import { go, Meta, Row } from "@/ui"
import { toast } from "@/store"
import { readableAccountText, type IdentityHandleEntry, type IdentityStatusCode, type PersonIdentity } from "@/people/identities"

const COPY_FEEDBACK_MS = 1600

function statusTone(code: IdentityStatusCode): "ok" | "warn" | "muted" {
  if (code.endsWith("_ok")) return "ok"
  if (code.endsWith("_error") || code.endsWith("_reauth")) return "warn"
  return "muted"
}

export function IdentityStatusBadge({ code }: { code: IdentityStatusCode }) {
  const t = useT()
  const tone = statusTone(code)
  const cls = tone === "ok"
    ? "bg-ok/12 text-ok"
    : tone === "warn"
      ? "bg-attention/12 text-attention"
      : "text-muted-foreground"
  return (
    <Badge size="sm" variant="secondary" className={cls} data-identity-status={code}>
      {t(`people:identity.status.${code}`)}
    </Badge>
  )
}

export function identityPrimaryTitle(identity: PersonIdentity, t: ReturnType<typeof useT>): string {
  return identity.primaryText || t("people:identity.unnamed", { system: identity.system.name })
}

/** Single row in the Assets ("我的账号" / "关联账号") section. */
export function PlatformIdentityRow({
  identity,
  onInspect,
}: {
  identity: PersonIdentity
  onInspect: (identity: PersonIdentity) => void
}) {
  const t = useT()
  const titleText = identityPrimaryTitle(identity, t)
  const showDrawer = identity.opaque || identity.handles.length > 1 || identity.accounts.length > 1
  const open = () => {
    if (showDrawer) onInspect(identity)
    else go("#/settings/connections/accounts/" + identity.primaryAccountId)
  }
  const showStatus = identity.connected || identity.statusCode === "disconnected"
  const sub = identity.opaque
    ? (
      <Meta inline>
        <span>{identity.system.name}</span>
        {identity.handles.length > 1 && <span>{t("people:identity.mergedHandles", { count: identity.handles.length })}</span>}
        {!showStatus && identity.sourceLabels[0] && <span>{identity.sourceLabels[0]}</span>}
      </Meta>
    )
    : (
      <Meta inline>
        <span>{identity.system.name}</span>
        {!showStatus && identity.sourceLabels[0] && <span>{t("people:shared.source", { source: identity.sourceLabels[0] })}</span>}
      </Meta>
    )
  return (
    <Row
      title={
        <span className="inline-flex min-w-0 flex-wrap items-center gap-2">
          <span className="truncate">{titleText}</span>
          {showStatus && <IdentityStatusBadge code={identity.statusCode} />}
        </span>
      }
      sub={sub}
      onClick={open}
      data-linked-identity={identity.system.id}
      data-linked-acct={identity.primaryAccountId}
    >
      {showDrawer && (
        <span className="inline-flex shrink-0 items-center gap-0.5 type-footnote text-muted-foreground" data-identity-details-trigger>
          {t("people:identity.details")}
          <ChevronRightIcon className="size-4 text-tertiary" />
        </span>
      )}
      {!showDrawer && <ChevronRightIcon className="size-4 text-tertiary" />}
    </Row>
  )
}

/** Side sheet revealing raw machine identifiers in monospace with one-click copy and account links. */
export function IdentityDetailSheet({
  identity,
  onClose,
}: {
  identity: PersonIdentity | null
  onClose: () => void
}) {
  const t = useT()
  const [copied, setCopied] = useState<string | null>(null)
  const timer = useRef<number | null>(null)
  useEffect(() => () => { if (timer.current !== null) window.clearTimeout(timer.current) }, [])
  useEffect(() => { setCopied(null) }, [identity?.key])

  const onCopy = async (value: string) => {
    const res = await copyText(value)
    if (res.ok) {
      setCopied(value)
      toast(t("people:identity.copied"))
      if (timer.current !== null) window.clearTimeout(timer.current)
      timer.current = window.setTimeout(() => setCopied(null), COPY_FEEDBACK_MS)
    } else {
      toast(t("people:identity.copyFailed"))
    }
  }

  return (
    <Sheet open={!!identity} onOpenChange={(open) => { if (!open) onClose() }}>
      <SheetContent side="right" className="w-full max-w-md overflow-y-auto p-0" data-identity-sheet={identity?.system.id ?? ""}>
        {identity && (
          <div className="flex flex-col gap-6 p-6">
            <SheetHeader className="p-0 pr-8">
              <div className="flex flex-wrap items-center gap-2">
                <SheetTitle>{t("people:identity.drawerTitle")}</SheetTitle>
              </div>
              <SheetDescription>
                {identity.system.name} · {identityPrimaryTitle(identity, t)}
              </SheetDescription>
              <div className="mt-1 flex flex-wrap items-center gap-2">
                <IdentityStatusBadge code={identity.statusCode} />
              </div>
            </SheetHeader>

            <p className="type-footnote text-muted-foreground">{t("people:identity.drawerDesc")}</p>

            <div className="flex flex-col gap-2" data-identity-handles>
              <div className="type-label text-muted-foreground">{t("people:identity.handlesHeading")}</div>
              <div className="flex flex-col divide-y divide-border/60 rounded-xl border bg-card">
                {identity.handles.map((entry: IdentityHandleEntry) => {
                  const isCopied = copied === entry.handle
                  const provenance = [
                    t(`people:identity.handleKind.${entry.kind}`),
                    t(`people:identity.sourceKind.${entry.sourceKind}`),
                    entry.pluginId,
                    entry.sourceLabel,
                  ].filter((v, i, arr): v is string => Boolean(v) && arr.indexOf(v) === i)
                  return (
                    <div key={entry.handle} className="flex items-start justify-between gap-2 px-3 py-2.5" data-identity-handle-row={entry.handle}>
                      <div className="min-w-0 flex-1">
                        <div className="break-all font-mono text-xs text-foreground">{entry.handle}</div>
                        <div className="mt-1 flex flex-wrap items-center gap-1.5 type-footnote text-muted-foreground">
                          {provenance.map((tag) => <span key={tag}>{tag}</span>)}
                        </div>
                      </div>
                      <Button
                        size="icon-xs"
                        variant="ghost"
                        aria-label={`${t("people:identity.copy")} ${entry.handle}`}
                        onClick={() => void onCopy(entry.handle)}
                        data-copy-handle={entry.handle}
                      >
                        {isCopied ? <CheckIcon className="size-3.5 text-ok" /> : <CopyIcon className="size-3.5" />}
                      </Button>
                    </div>
                  )
                })}
              </div>
            </div>

            <div className="flex flex-col gap-2" data-identity-accounts>
              <div className="type-label text-muted-foreground">{t("people:identity.accountsHeading")}</div>
              <div className="flex flex-col divide-y divide-border/60 rounded-xl border bg-card">
                {identity.accounts.map((account) => {
                  const sub = [
                    account.connection?.plugin_id,
                    account.source_label,
                  ].filter(Boolean).join(" · ")
                  return (
                    <div key={account.id} className="flex items-center justify-between gap-2 px-3 py-2.5">
                      <div className="min-w-0 flex-1">
                        <div className="truncate type-callout text-foreground">
                          {readableAccountText(account) || identity.system.name}
                        </div>
                        {sub && <div className="truncate type-footnote text-muted-foreground">{sub}</div>}
                      </div>
                      <Button
                        size="xs"
                        variant="ghost"
                        onClick={() => { onClose(); go("#/settings/connections/accounts/" + account.id) }}
                        data-open-account={account.id}
                      >
                        {t("people:identity.openAccount")}
                        <ExternalLinkIcon className="size-3" />
                      </Button>
                    </div>
                  )
                })}
              </div>
            </div>
          </div>
        )}
      </SheetContent>
    </Sheet>
  )
}
