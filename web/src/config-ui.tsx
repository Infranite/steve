/* 对话式配置的界面：每个配置页顶部的“告诉 Steve”，以及改动草稿卡（也用在主对话里）。
 * Steve drafts a field-level change on the Hub; you apply it there, and it can be undone. */
import { useState } from "react"
import { cn } from "cn"
import { SparklesIcon, ArrowRightIcon, CheckIcon, ArrowUpIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Spinner } from "@/components/ui/spinner"
import { canDropProposal, isWorkspaceOwner, proposalMemberSettingLocked, proposalOf, proposalRequiresInstanceAdmin, proposalRequiresWorkspaceOwner, st, toast, useShellStore } from "@/store"
import { api } from "@/api"
import { go } from "@/ui"
import { diffWords } from "@/components/affect/inline-diff-clean"
import { useT } from "@/i18n"
import enShell from "@/i18n/locales/en/shell.ts"

export type Ctx = { kind: "bot" | "project" | "settings" | "models" | "tags" | "global"; id?: string }

export function ProposalCard({ p, inChat = false, disabled = false, settled }: { p: any; inChat?: boolean; disabled?: boolean; settled?: React.ReactNode }) {
  const [busy, setBusy] = useState(false), t = useT()
  useShellStore()
  const empty = (v: string) => !v || v === t("shell:config.emptyValue", { lng: "zh-CN" }) || v === enShell.config.emptyValue
  const added = p.changes.filter((c: any) => empty(c.from) && !empty(c.to)).length
  const removed = p.changes.filter((c: any) => !empty(c.from) && empty(c.to)).length
  const modified = p.changes.length - added - removed
  const done = p.state === "applied", dropped = p.state === "dropped"
  const adminLocked = !st.owner && proposalRequiresInstanceAdmin(p)
  const wsOwnerLocked = !isWorkspaceOwner() && proposalRequiresWorkspaceOwner(p)
  const memberSelfLocked = proposalMemberSettingLocked(p)
  const applyUndoLocked = adminLocked || wsOwnerLocked || memberSelfLocked
  const targetObj = p.targetRef ?? (typeof p.target === "object" && p.target !== null ? p.target : undefined)
  const applyUndoOwnerMsg = adminLocked
    ? t("shell:config.mainBotModelOwnerOnly")
    : wsOwnerLocked
      ? t(targetObj?.kind === "settings" ? "shell:config.settingsOwnerOnly" : "shell:config.modelsOwnerOnly")
      : t("shell:config.memberSettingSelfOnly")
  const dropLocked = !done && !dropped && !canDropProposal(p)
  const run = async (f: () => Promise<void>) => { setBusy(true); try { await f() } finally { setBusy(false) } }
  const [open, setOpen] = useState(false)
  /* settled in the conversation: one line (what it changed, how it ended), the full card on demand */
  if (inChat && (done || dropped) && !open) {
    const first = p.changes[0], more = p.changes.length - 1
    return (
      <div className="flex w-[min(520px,88vw)] min-w-0 flex-col gap-1" data-proposal={p.state} data-proposal-line>
        <div className="flex min-w-0 items-center gap-2 rounded-lg bg-muted/50 py-1 pl-3 pr-1 type-callout">
          {done ? <CheckIcon className="size-3.5 shrink-0 text-success" /> : <SparklesIcon className="size-3.5 shrink-0 text-tertiary" />}
          <button type="button" onClick={() => setOpen(true)} className={cn("flex min-h-7 min-w-0 flex-1 items-baseline gap-1.5 text-left hover:text-foreground", dropped ? "text-muted-foreground" : "text-foreground/85")} aria-expanded={false} data-proposal-open>
            <span className="shrink-0">{p.title}</span>
            {first && <span className="min-w-0 truncate text-muted-foreground">· {first.label} → {first.to}{more > 0 ? " " + t("shell:config.more", { count: more }) : ""}</span>}
          </button>
          <span className="shrink-0 type-footnote text-tertiary">{done ? t("shell:config.applied") : t("shell:config.dropped")}</span>
          {done && !settled && <Button size="xs" variant="ghost" className="shrink-0 text-muted-foreground" disabled={busy || disabled || applyUndoLocked} onClick={() => run(p.undo)} data-undo>{t("shell:config.undo")}</Button>}
        </div>
        {done && !settled && applyUndoLocked && <p className="px-3 type-footnote text-muted-foreground" data-proposal-owner-only>{applyUndoOwnerMsg}</p>}
      </div>
    )
  }
  return (
    <Card size="sm" className={cn("gap-0 py-0", inChat ? "w-[min(520px,88vw)]" : "", dropped && "opacity-60")} data-proposal={p.state}>
      <div className="flex items-center gap-2 px-4 pb-1.5 pt-3 type-footnote text-muted-foreground"><SparklesIcon className="size-3.5" />{t("shell:config.drafted", { title: p.title })}
        {inChat && <span className="ml-auto flex gap-3"><button type="button" onClick={() => go(p.href)} className="hover:text-foreground">{t("shell:config.openSettings")}</button>
          {open && <button type="button" onClick={() => setOpen(false)} className="hover:text-foreground" data-proposal-close>{t("thread:card.collapse")}</button>}</span>}</div>
      <div className="px-4 pb-1 type-footnote text-muted-foreground" data-change-counts>{t("shell:config.counts", { added, modified, removed })}</div>
      <div className="flex flex-col px-4 pb-3">{p.changes.map((c: any, n: number) => (
        <div key={n} className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5 border-t py-2 first:border-t-0 type-callout" data-change={c.label}>
          <span className="w-full type-footnote text-muted-foreground sm:w-40 sm:shrink-0">{c.label}</span>
          {Math.max(c.from.length, c.to.length) > 120 ? <LongChange before={c.from} after={c.to} /> : <><span className="min-w-0 break-words text-muted-foreground line-through decoration-tertiary">{c.from}</span><ArrowRightIcon className="size-3 shrink-0 self-center text-tertiary" /><span className="min-w-0 break-words text-foreground">{c.to}</span></>}
        </div>))}</div>
      {applyUndoLocked && !dropped && !settled && <div className="border-t bg-muted/30 px-3 py-2 type-footnote text-muted-foreground" data-proposal-owner-only>{applyUndoOwnerMsg}</div>}
      {dropLocked && !settled && <div className="border-t bg-muted/30 px-3 py-2 type-footnote text-muted-foreground" data-proposal-drop-owner-only>{t("shell:config.dropOwnerOnly")}</div>}
      <div className="flex items-center justify-end gap-2 border-t px-3 py-2.5">
        {settled ?? (done ? <><span className="mr-auto inline-flex items-center gap-1.5 type-footnote text-muted-foreground"><CheckIcon className="size-3.5 text-success" />{t("shell:config.applied")}</span><Button variant="ghost" disabled={busy || disabled || applyUndoLocked} onClick={() => run(p.undo)} data-undo>{t("shell:config.undo")}</Button></>
          : dropped ? <span className="mr-auto type-footnote text-muted-foreground">{t("shell:config.dropped")}</span>
          : <><Button variant="ghost" disabled={busy || disabled || dropLocked} onClick={() => run(p.drop)} data-drop>{t("shell:config.drop")}</Button><Button disabled={busy || disabled || applyUndoLocked} onClick={() => run(p.apply)} data-apply>{busy && <Spinner className="size-3.5" />}{t("shell:config.apply")}</Button></>)}
      </div>
    </Card>
  )
}

/** the “just tell Steve” bar at the top of a config page */
export function AskSteve({ ctx, placeholder, className }: { ctx: Ctx; placeholder: string; className?: string }) {
  const [v, setV] = useState(""), [busy, setBusy] = useState(false), [p, setP] = useState<any>(null), [note, setNote] = useState(""), t = useT()
  const send = async () => {
    const text = v.trim(); if (!text || busy) return
    setBusy(true); setP(null); setNote("")
    try { const r = await api.draft(ctx, text); if (r.changes.length) { setP(proposalOf(r)); setV("") } else setNote(t("shell:config.noChange", { title: r.title })) }
    catch (e) { toast((e as Error).message) } finally { setBusy(false) }
  }
  return (
    <div className={cn("flex flex-col gap-3", className)} data-ask-steve>
      <div className="flex items-center gap-2 rounded-xl bg-card py-1.5 pl-3.5 pr-1.5 shadow-[var(--lift)] transition-shadow duration-180 ease-(--ease-out) focus-within:shadow-[var(--lift-hover),0_0_0_3px_color-mix(in_srgb,var(--ring)_22%,transparent)]">
        <SparklesIcon className="size-4 shrink-0 text-blue" strokeWidth={1.75} />
        <input value={v} onChange={(e) => setV(e.target.value)} onKeyDown={(e) => { if (e.key === "Enter" && !e.nativeEvent.isComposing) void send() }} placeholder={placeholder}
          className="h-8 min-w-0 flex-1 bg-transparent type-body outline-none placeholder:text-tertiary" data-ask-input />
        <Button size="icon-sm" className="rounded-full" disabled={!v.trim() || busy} onClick={() => void send()} aria-label={t("shell:config.askDraft")} data-ask-send>{busy ? <Spinner className="size-3.5" /> : <ArrowUpIcon className="size-4" />}</Button>
      </div>
      {busy && <div className="px-1 type-footnote text-muted-foreground shimmer">{t("shell:config.drafting")}</div>}
      {note && <div className="px-1 type-footnote text-muted-foreground anim-in">{note}</div>}
      {p && <div className="anim-in"><ProposalCard p={p} /></div>}
    </div>
  )
}

/** Reuse affectUI's word differ, without its per-word accept/reject controls: Steve applies
 * the stored changeset atomically, so local visual decisions must not pretend to edit it. */
function ProseDiff({ before, after }: { before: string; after: string }) {
  return diffWords(before, after).map((x, i) => x.type === "equal" ? <span key={i}>{x.text}</span> : <span key={i}>{x.remove && <del className="bg-destructive/10 text-destructive">{x.remove}</del>}{x.insert && <ins className="bg-success/10 text-success no-underline">{x.insert}</ins>}</span>)
}
function LongChange({ before, after }: { before: string; after: string }) {
  const [open, setOpen] = useState(false), t = useT()
  return <details className="min-w-0 w-full" data-long-change onToggle={e => setOpen(e.currentTarget.open)}>
    <summary className="cursor-pointer text-muted-foreground">{t("shell:config.textDiff")}</summary>
    {open && <div className="mt-2 whitespace-pre-wrap break-words leading-relaxed" data-word-diff><ProseDiff before={before} after={after} /></div>}
  </details>
}
