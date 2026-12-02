/* 断开 and 清理记录 on the 接入 page, for any provider. Disconnecting an identity stops it (credential destroyed, long
 * connection or poller stopped, settings removed); its groups and messages stay unless you choose a cleanup level.
 * A cleanup always shows a dry run first (counts, what is kept and why) and needs an explicit confirmation; the Hub
 * backs up the database before it purges. Data: DELETE /connections/:id, /connections/:id/usage, /channels/cleanup*. */
import { useEffect, useRef, useState } from "react"
import { CheckIcon, CopyIcon, TriangleAlertIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { useT } from "@/i18n"
import { copyText } from "@/lib/clipboard"
import { toast } from "@/store"
import { report } from "@/accounts/load"
import { accountsApi, type RUsage } from "@/api/accounts"
import { cleanupApi, LEVEL_TEXT, type CleanupLevel, type CleanupPlan, type CleanupTarget } from "@/api/cleanup"
import {
  completedOutcomes,
  createDisconnectProgress,
  executeDisconnectBatch,
  summarizePostDisconnect,
  summarizePreDisconnect,
  type DisconnectProgress,
  type PostDisconnectSummary,
  type UpstreamPreItem,
} from "@/integrations/disconnect-upstream"
import { SectionLabel, DiscChevron, SUMMARY } from "@/ui"

/** one identity being disconnected: `stops` says what it no longer does */
export type Leaving = { id: string; label: string; stops: string }
/** parameters for opening `DisconnectDialog` from a higher-level route so SSE reloads never unmount it */
export type DisconnectRequest = { title: string; name: string; leaving: Leaving[]; keptNote?: string }
type Choice = "keep" | CleanupLevel

function sum(plans: CleanupPlan[]): CleanupPlan {
  return plans.reduce((a, p) => ({ ...a, messages_purged: (a.messages_purged ?? 0) + (p.messages_purged ?? 0), decisions: (a.decisions ?? 0) + (p.decisions ?? 0), decision_ids: [...(a.decision_ids ?? []), ...(p.decision_ids ?? [])], spaces: a.spaces + p.spaces, messages: a.messages + p.messages, contacts: a.contacts + p.contacts, accounts: a.accounts + p.accounts, kept: [...a.kept, ...p.kept], kept_count: a.kept_count + p.kept_count }),
    { previews: plans, name: plans[0]?.name ?? "", spaces: 0, messages: 0, contacts: 0, accounts: 0, kept: [], kept_count: 0 })
}

/** “将删除 N 个群、M 条消息、K 个联系人；保留 X 个（…）” */
export function PlanSummary({ plan, level }: { plan: CleanupPlan; level: CleanupLevel }) {
  const t = useT(), sep = t("integrations:list.sep")
  const gone = level === "text"
    ? [t("integrations:cleanup.goneText", { count: plan.messages })]
    : ([[plan.spaces, "goneSpaces"], [plan.messages, "goneMessages"], [plan.contacts, "goneContacts"], [plan.decisions ?? 0, "goneDecisions"], [plan.messages_purged ?? 0, "gonePurged"]] as const)
      .filter(([n]) => n !== 0).map(([count, k]) => t(`integrations:cleanup.${k}`, { count }))
  // kept rows by kind; the kind is the Hub's value, the label is ours
  const KIND: Record<string, "keptSpaces" | "keptMessages" | "keptContacts"> = { space: "keptSpaces", message: "keptMessages", contact: "keptContacts" }
  const keptBy = Object.entries(plan.kept.reduce<Record<string, number>>((m, k) => ({ ...m, [k.kind]: (m[k.kind] ?? 0) + 1 }), {})).map(([k, count]) => t(`integrations:cleanup.${KIND[k] ?? "keptItems"}`, { count }))
  const reasons = [...new Set(plan.kept.map((k) => k.reason))]
  const head = gone.length && (plan.messages || plan.spaces || plan.contacts || plan.messages_purged || plan.decisions) ? t("integrations:cleanup.willDelete", { list: gone.join(sep) }) : t("integrations:cleanup.nothing")
  const kept = plan.kept.length === plan.kept_count && keptBy.length ? keptBy.join(sep) : t("integrations:cleanup.keptItems", { count: plan.kept_count })
  const sentence = plan.kept_count <= 0 ? t("integrations:cleanup.sentence", { head })
    : reasons.length ? t("integrations:cleanup.sentenceKeptWhy", { head, kept, reasons: reasons.slice(0, 2).join(sep) }) : t("integrations:cleanup.sentenceKept", { head, kept })
  return (
    <div className="flex flex-col gap-2 rounded-xl bg-muted/60 px-4 py-3 type-callout" data-cleanup-plan data-plan-spaces={plan.spaces} data-plan-messages={plan.messages} data-plan-contacts={plan.contacts} data-plan-kept={plan.kept_count}>
      <div>{sentence}</div>
      {(plan.decisions ?? 0) > 0 && <div className="type-footnote text-muted-foreground" data-cleanup-undo-note>{t("integrations:cleanup.undoNote")}</div>}
      {plan.kept.length > 0 && <details className="group/disc type-footnote text-muted-foreground"><summary className={SUMMARY}><DiscChevron className="size-3" />{t("integrations:cleanup.showKept")}</summary>
        <ul className="mt-1 flex max-h-40 flex-col gap-0.5 overflow-y-auto">{plan.kept.map((k) => <li key={k.kind + k.id}>{k.name || k.id} · {k.reason}</li>)}</ul></details>}
    </div>
  )
}

function Choices({ value, onChange, allowKeep, disabled }: { value: Choice; onChange: (v: Choice) => void; allowKeep: boolean; disabled?: boolean }) {
  const t = useT()
  const opts: Choice[] = allowKeep ? ["keep", "text", "all"] : ["text", "all"]
  return (
    <RadioGroup value={value} disabled={disabled} onValueChange={(v) => !disabled && onChange(v as Choice)} className="gap-2" aria-label={t("integrations:cleanup.history")}>
      {opts.map((o) => (
        <label key={o} className={"flex items-start gap-2.5 rounded-lg px-3 py-2.5 transition-[background-color,box-shadow] duration-180 ease-(--ease-out) " + (disabled ? "cursor-not-allowed opacity-60 " : "cursor-pointer ") + (value === o ? "bg-primary/8 ring-1 ring-primary/40" : "bg-muted/60 hover:bg-accent")} data-cleanup-choice={o}>
          <RadioGroupItem value={o} disabled={disabled} className="mt-0.5" />
          <span className="min-w-0"><span className={"type-body " + (o === "all" ? "text-destructive" : "")}>{LEVEL_TEXT[o][0]}</span><span className="block type-footnote text-muted-foreground">{LEVEL_TEXT[o][1]}</span></span>
        </label>))}
    </RadioGroup>
  )
}

/** The dry run belongs to the current targets and cleanup level. */
function usePlan(targets: CleanupTarget[], level: Choice) {
  const [result, setResult] = useState<{ key: string; plan?: CleanupPlan; error?: string }>()
  const [attempt, setAttempt] = useState(0)
  const key = JSON.stringify([targets, level, attempt])
  useEffect(() => {
    setResult(undefined)
    if (level === "keep") return
    let stop = false
    Promise.all(targets.map((t) => cleanupApi.preview(t, level))).then(
      (ps) => { if (!stop) setResult({ key, plan: sum(ps) }) },
      (e: Error) => { if (!stop) setResult({ key, error: e.message }) },
    )
    return () => { stop = true }
  }, [key])
  return { ...(result?.key === key ? result : undefined), retry: () => setAttempt((n) => n + 1) }
}

function CleanupPreview({ plan, error, retry, level }: { plan?: CleanupPlan; error?: string; retry: () => void; level: CleanupLevel }) {
  const t = useT()
  if (error) return <div role="alert" className="flex flex-wrap items-center gap-2 type-footnote text-destructive">{error}<Button variant="outline" size="sm" onClick={retry}>{t("common:action.retry")}</Button></div>
  if (plan) return <PlanSummary plan={plan} level={level} />
  return <div role="status" className="flex items-center gap-2 type-footnote text-muted-foreground"><Spinner className="size-3" />{t("integrations:cleanup.counting")}</div>
}

export function CopyableInstruction({ text, isCommand }: { text: string; isCommand: boolean }) {
  const t = useT()
  const [copied, setCopied] = useState(false)
  const onCopy = async () => {
    const res = await copyText(text)
    if (res.ok) {
      setCopied(true)
      toast(t("common:action.copied"))
      window.setTimeout(() => setCopied(false), 1800)
    } else {
      toast(t("common:action.copyFailed"))
    }
  }
  return (
    <div className="flex items-start gap-2 rounded-lg border border-border/80 bg-background/90 px-2.5 py-2">
      <div
        className={"min-w-0 flex-1 break-all " + (isCommand ? "font-mono type-footnote" : "type-footnote text-foreground")}
        data-upstream-copy-text
      >
        {text}
      </div>
      <Button
        type="button"
        variant="outline"
        size="sm"
        className="h-7 shrink-0 gap-1 px-2 type-footnote"
        onClick={() => void onCopy()}
        data-upstream-copy-btn
      >
        {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
        {copied ? t("common:action.copied") : t("common:action.copy")}
      </Button>
    </div>
  )
}

/** Shared opt-in upstream credential toggle + pre-disconnect guidance for Integrations and Account detail dialogs. */
export function UpstreamPreDisconnectSection({
  revokeUpstream,
  onRevokeChange,
  disabled,
  items,
}: {
  revokeUpstream: boolean
  onRevokeChange: (checked: boolean) => void
  disabled?: boolean
  items: UpstreamPreItem[] | null
}) {
  const t = useT()
  return (
    <div className="flex flex-col gap-2 type-callout" data-disconnect-upstream>
      <SectionLabel className="mb-0">{t("integrations:cleanup.upstreamTitle")}</SectionLabel>
      <label className={"flex items-start gap-2.5 rounded-xl bg-muted/60 px-3.5 py-2.5 " + (disabled ? "cursor-not-allowed opacity-60" : "cursor-pointer hover:bg-accent")}>
        <Checkbox
          checked={revokeUpstream}
          disabled={disabled}
          onCheckedChange={(v) => onRevokeChange(Boolean(v))}
          className="mt-0.5"
          data-disconnect-revoke-upstream
        />
        <span className="min-w-0 flex-1">
          <span className="block type-body text-foreground">{t("integrations:cleanup.revokeUpstream")}</span>
          <span className="block type-footnote text-muted-foreground">{t("integrations:cleanup.revokeUpstreamSub")}</span>
        </span>
      </label>
      {revokeUpstream && items && items.map((item) => (
        <div
          key={item.id}
          className={
            "flex flex-col gap-2 rounded-xl px-3.5 py-2.5 " +
            (item.supportsRevoke
              ? "bg-muted/60 text-muted-foreground"
              : "border border-amber-500/35 bg-amber-500/10 text-foreground")
          }
          data-upstream-supports-revoke={item.supportsRevoke ? "true" : "false"}
        >
          <div className="flex items-start gap-2">
            {!item.supportsRevoke && <TriangleAlertIcon className="mt-0.5 size-4 shrink-0 text-amber-600 dark:text-amber-400" />}
            <div className="min-w-0 flex-1">
              {items.length > 1 && <span className="mr-1 font-medium text-foreground">{item.label}</span>}
              <span>{item.note}</span>
            </div>
          </div>
          {!item.supportsRevoke && item.copyText && (
            <CopyableInstruction text={item.copyText} isCommand={Boolean(item.manualHint)} />
          )}
        </div>
      ))}
    </div>
  )
}

/** Shared post-disconnect modal showing manual upstream credential revocation instructions. */
export function UpstreamFollowUpDialog({ summary, onDone }: { summary: PostDisconnectSummary; onDone: () => void }) {
  const t = useT()
  return (
    <Dialog open onOpenChange={(o) => !o && onDone()}>
      <DialogContent className="max-h-[90dvh] gap-4 overflow-y-auto rounded-2xl" style={{ maxWidth: 520 }} data-disconnect-dialog data-disconnect-upstream-result>
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2 type-headline">
            <TriangleAlertIcon className="size-4 shrink-0 text-amber-600 dark:text-amber-400" />
            {t("integrations:cleanup.upstreamResultTitle")}
          </DialogTitle>
          <DialogDescription className="type-callout">{t("integrations:cleanup.upstreamResultDesc")}</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-2.5">
          {summary.items.map((item) => (
            <div
              key={item.id}
              className={
                "flex flex-col gap-2 rounded-xl px-3.5 py-3 type-callout " +
                (item.status === "revoked"
                  ? "bg-muted/60"
                  : "border border-amber-500/35 bg-amber-500/10")
              }
              data-upstream-result-status={item.status}
            >
              {summary.items.length > 1 && <div className="font-medium text-foreground">{item.label}</div>}
              <div className="text-foreground">{item.summary}</div>
              {item.error && <div className="type-footnote text-destructive" data-upstream-result-error>{item.error}</div>}
              {item.copyText && <CopyableInstruction text={item.copyText} isCommand={Boolean(item.manualHint)} />}
            </div>
          ))}
        </div>
        <DialogFooter>
          <Button onClick={onDone} data-disconnect-finish>{t("integrations:cleanup.upstreamResultDone")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/** 断开: one identity, or the whole installation (all its identities, you first) */
export function DisconnectDialog({ title, name, leaving, keptNote, onClose, onDone }: { title: string; name: string; leaving: Leaving[]; keptNote?: string; onClose: () => void; onDone: () => void }) {
  const t = useT()
  const [usage, setUsage] = useState<RUsage[] | null>(null), [choice, setChoice] = useState<Choice>("keep"), [typed, setTyped] = useState(""), [busy, setBusy] = useState(false)
  const [revokeUpstream, setRevokeUpstream] = useState(false)
  const [followUp, setFollowUp] = useState<PostDisconnectSummary | null>(null)
  const [partialCount, setPartialCount] = useState(0)
  const progressRef = useRef<DisconnectProgress>(createDisconnectProgress())
  useEffect(() => { Promise.all(leaving.map((l) => accountsApi.usage(l.id))).then(setUsage, () => setUsage([])) }, [])
  const targets = leaving.map((l) => ({ connection_id: l.id }))
  const preview = usePlan(targets, choice), { plan } = preview
  const used = (usage ?? []).flatMap((u) => [...u.flows.map((f) => t("integrations:cleanup.usageFlow", { name: f.name })), ...u.sources.map((x) => t("integrations:cleanup.usageSource", { name: x.name }))])
  const spaces = (usage ?? []).reduce((n, u) => n + (u.spaces || 0), 0)
  const upstreamPre = usage ? summarizePreDisconnect(leaving, usage) : null
  const needName = choice === "all", ok = !needName || typed.trim() === name.trim()
  const locked = busy || partialCount > 0
  const handleCancel = () => {
    if (busy) return
    if (progressRef.current.completed.size > 0) {
      const partial = summarizePostDisconnect(completedOutcomes(leaving, progressRef.current), choice !== "keep")
      if (partial.needsFollowUp) {
        setFollowUp(partial)
        return
      }
      onDone()
      return
    }
    onClose()
  }
  const go = async () => {
    setBusy(true)
    try {
      const outcomes = await executeDisconnectBatch(leaving, progressRef.current, {
        runCleanup: choice === "keep" ? undefined : async (_id, i) => {
          await cleanupApi.run(targets[i], choice, plan?.previews?.[i]?.decision_ids)
        },
        disconnect: (id) => accountsApi.disconnect(id, { revokeUpstream }),
      })
      const summary = summarizePostDisconnect(outcomes, choice !== "keep")
      toast(summary.toast)
      if (summary.needsFollowUp) setFollowUp(summary)
      else onDone()
    } catch (e) { report(e) } finally {
      setPartialCount(progressRef.current.completed.size)
      setBusy(false)
    }
  }
  if (followUp) {
    return <UpstreamFollowUpDialog summary={followUp} onDone={onDone} />
  }
  return (
    <Dialog open onOpenChange={(o) => !o && handleCancel()}>
      <DialogContent className="max-h-[90dvh] gap-4 overflow-y-auto rounded-2xl" style={{ maxWidth: 520 }} data-disconnect-dialog>
        <DialogHeader><DialogTitle className="type-headline">{title}</DialogTitle>
          <DialogDescription className="type-callout">{t("integrations:cleanup.desc")}</DialogDescription></DialogHeader>
        <div className="flex flex-col gap-1.5 type-callout" data-disconnect-effects>
          <SectionLabel className="mb-0">{t("integrations:cleanup.stops")}</SectionLabel>
          <ul className="list-disc pl-5 text-muted-foreground">
            {leaving.map((l) => <li key={l.id}>{t("integrations:cleanup.stopLine", { label: l.label, stops: l.stops })}</li>)}
            {used.map((u) => <li key={u}>{u}</li>)}
          </ul>
          <SectionLabel className="mb-0 mt-2">{t("integrations:cleanup.keeps")}</SectionLabel>
          <ul className="list-disc pl-5 text-muted-foreground">
            <li>{spaces ? t("integrations:cleanup.keptChats", { count: spaces }) : t("integrations:cleanup.keptChatsAny")}</li>
            <li>{t("integrations:cleanup.keptRefs")}</li>
            {keptNote && <li>{keptNote}</li>}
          </ul>
        </div>
        {usage && (
          <UpstreamPreDisconnectSection
            revokeUpstream={revokeUpstream}
            onRevokeChange={setRevokeUpstream}
            disabled={locked}
            items={upstreamPre}
          />
        )}
        <div className="flex flex-col gap-2"><SectionLabel className="mb-0">{t("integrations:cleanup.history")}</SectionLabel>
          <Choices value={choice} onChange={setChoice} allowKeep disabled={locked} />
          {choice !== "keep" && <CleanupPreview {...preview} level={choice} />}
          {needName && <label className="flex flex-col gap-1 type-footnote text-muted-foreground">{t("integrations:cleanup.typeToConfirm", { name })}<Input className="rounded-lg" value={typed} disabled={locked} onChange={(e) => setTyped(e.target.value)} aria-label={t("integrations:cleanup.typeAria", { name })} data-cleanup-typed /></label>}
          {choice !== "keep" && <div className="type-footnote text-muted-foreground">{t("integrations:cleanup.backupFirst")}</div>}
        </div>
        <DialogFooter className="gap-2"><Button variant="outline" disabled={busy} onClick={handleCancel}>{t("common:action.cancel")}</Button>
          <Button variant="destructive" disabled={busy || !usage || !ok || (choice !== "keep" && !plan)} onClick={() => void go()} data-disconnect-confirm>{busy && <Spinner />}{choice === "keep" ? t("integrations:cleanup.disconnect") : t("integrations:cleanup.disconnectDelete")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/** 清理记录 without disconnecting (or for an identity already disconnected) */
export function CleanupDialog({ target, name, onClose, onDone }: { target: CleanupTarget; name: string; onClose: () => void; onDone: () => void }) {
  const t = useT()
  const [choice, setChoice] = useState<Choice>("text"), [typed, setTyped] = useState(""), [busy, setBusy] = useState(false)
  const preview = usePlan([target], choice), { plan } = preview
  const level = choice as CleanupLevel, ok = level !== "all" || typed.trim() === name.trim()
  const empty = !!plan && !plan.messages && !plan.spaces && !plan.contacts && !plan.messages_purged && !plan.decisions
  const go = async () => {
    setBusy(true)
    try { const r = await cleanupApi.run(target, level, plan?.decision_ids); toast(r.backup ? t("integrations:cleanup.cleanedBackup") : t("integrations:cleanup.cleaned")); onDone() } catch (e) { report(e) } finally { setBusy(false) }
  }
  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="max-h-[90dvh] gap-4 overflow-y-auto rounded-2xl" style={{ maxWidth: 500 }} data-cleanup-dialog>
        <DialogHeader><DialogTitle className="type-headline">{t("integrations:cleanup.title", { name })}</DialogTitle>
          <DialogDescription className="type-callout">{t("integrations:cleanup.cleanupDesc")}</DialogDescription></DialogHeader>
        <Choices value={choice} onChange={setChoice} allowKeep={false} />
        <CleanupPreview {...preview} level={level} />
        {level === "all" && <label className="flex flex-col gap-1 type-footnote text-muted-foreground">{t("integrations:cleanup.typeToConfirm", { name })}<Input className="rounded-lg" value={typed} onChange={(e) => setTyped(e.target.value)} aria-label={t("integrations:cleanup.typeAria", { name })} data-cleanup-typed /></label>}
        <DialogFooter className="gap-2"><Button variant="outline" disabled={busy} onClick={onClose}>{t("common:action.cancel")}</Button>
          <Button variant="destructive" disabled={busy || !plan || empty || !ok} onClick={() => void go()} data-cleanup-confirm>{busy && <Spinner />}{t("common:action.delete")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
