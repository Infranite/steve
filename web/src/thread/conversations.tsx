import { useOpenDecisions } from "@/data/sync"
import { Textarea } from "@/components/ui/textarea"
import { Markdown } from "@/components/markdown"
/* IM conversations in 对话 (channels-personas.md §2.12, #243, #706): the data of one IM conversation (its turns and the
 * chat's whole record), the channel accounts you see, and the parts the IM page (channels/im.tsx) shares with the rest:
 * reply drafts waiting for you, what Steve did with a message, the read-only note, the earlier-messages control. */
import { useCallback, useEffect, useRef, useState } from "react"
import { cn } from "cn"
import { ChevronDownIcon, LoaderIcon, ExternalLinkIcon, SquareIcon } from "lucide-react"
import { conversationsApi, type ChannelEntry, type ConvBadge, type ConvMessage, type ConvRecord, type Handling, type RecordAfterCursor, type RecordAroundFallback, type RecordBeforeCursor, type RecordRemoteCursor, type RecordRemoteStatus, type SkipDetail } from "@/api/conversations"
import { deriveOlderPagingState, handlingDetail, handlingTone, hasSkipBasis, hasSkipDetails, mergeLiveRecordReload, mergeNewerRecords, mergeOlderRecords, shownUpTo, skipConnectionHref, UNDO_TICK_MS, workingHandlingLabel } from "@/thread/channel-record"
import { st, msgOf, discardOut, decide, editReplyDraft, optionLabel, toast, useHubEvents, type Msg } from "@/store"
import { Badge } from "@/components/ui/badge"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { OutContext } from "@/channels/out-context"
import { matchesSpace } from "@/live-utils"
import { inboxDecisionHref } from "@/inbox-link"
import { go } from "@/ui"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { t as tr, useT } from "@/i18n"
import { HubError } from "@/api"
import { hubBase } from "@/hub"
import { MessageOpenInSourceApp } from "@/channels/open-in-app"

/** records asked for at a time when paging a channel conversation */
const RECORD_PAGE = 100
/** fired once you were shown a conversation up to its newest message: the switcher's counts change */
export const READ_EV = "steve-conversation-read"

/** one IM conversation, its messages as the chat renders them plus what only IM turns have, and its full record (#243):
 *  every message of the chat you may see, newest page first (or centered around `focusMessage` when anchored from a
 *  decision card), with older and newer pages on demand. Showing up to the newest end moves your read marker. */
export function useConversation(
  space: string | undefined,
  focusMessage?: string,
  opts?: { readingOlder?: () => boolean },
) {
  type Data = {
    badge: ConvBadge
    msgs: Msg[]
    raw: Map<string, ConvMessage>
    records: ConvRecord[]
    next: RecordBeforeCursor | null
    remoteMore: boolean
    remoteNext: RecordRemoteCursor | null
    historyEnd: boolean
    remoteStatus?: RecordRemoteStatus
    newer: RecordAfterCursor | null
    aroundFallback: RecordAroundFallback | null
    anchoredTo?: string
  }
  const focus = focusMessage?.trim() || undefined
  const workspace = st.workspace?.id, hub = hubBase()
  const scope = JSON.stringify([hub, workspace, space])
  const [state, setState] = useState<{ scope: string; data?: Data | null; error: boolean; loading: boolean; older: boolean; olderError: string; emptyAutoAttempts: number; newer: boolean }>({ scope, error: false, loading: !!space, older: false, olderError: "", emptyAutoAttempts: 0, newer: false })
  const request = useRef(0), scopeEpoch = useRef(0), current = useRef(scope), marked = useRef({ scope, at: 0 }), olderInFlight = useRef(false)
  const readingOlderRef = useRef(opts?.readingOlder)
  readingOlderRef.current = opts?.readingOlder
  current.current = scope
  /* what is on screen now, for a reload whose record failed */
  const shown = useRef<typeof state>(state); shown.current = state
  const sameScope = useCallback(() => current.current === scope && st.workspace?.id === workspace && hubBase() === hub, [scope, workspace, hub])
  const active = useCallback((id: number) => id === request.current && sameScope(), [sameScope])
  const markRead = useCallback((d: Data) => {
    if (!space || d.newer) return
    const at = shownUpTo(d.msgs, d.records)
    if (marked.current.scope !== scope) marked.current = { scope, at: 0 }
    if (!at || at <= marked.current.at) return
    marked.current.at = at
    conversationsApi.read(space, at).then(() => window.dispatchEvent(new CustomEvent(READ_EV, { detail: { space } })), () => {})
  }, [space, scope])
  const load = useCallback((loadOpts?: { reset?: boolean }) => {
    const id = ++request.current
    if (!space) return
    const reset = !!loadOpts?.reset
    if (reset) {
      scopeEpoch.current++
      olderInFlight.current = false
    }
    setState(old => old.scope === scope
      ? { ...old, error: false, loading: true, newer: false, ...(reset ? { older: false, olderError: "", emptyAutoAttempts: 0 } : {}) }
      : { scope, data: undefined, error: false, loading: true, older: false, olderError: "", emptyAutoAttempts: 0, newer: false })
    /* the record only adds to the conversation: when it fails, what was shown of it stays and the turns still load */
    const recordReq = focus
      ? conversationsApi.recordAround(space, focus)
      : conversationsApi.record(space, undefined, RECORD_PAGE)
    const record = recordReq.then((r) => ({ ok: true as const, r }), () => ({ ok: false as const }))
    Promise.all([conversationsApi.messages(space), record]).then(([r, rec]) => {
      if (!active(id)) return
      let bumpedHead = false
      setState(old => {
        const before = !reset && old.scope === scope ? old.data ?? undefined : undefined
        const keepOldest = !reset && readingOlderRef.current?.() === true
        const merged = !rec.ok
          ? {
              records: before?.records ?? [],
              next: before?.next ?? null,
              remoteMore: before?.remoteMore ?? false,
              remoteNext: before?.remoteNext ?? null,
              historyEnd: before?.historyEnd ?? false,
              remoteStatus: before?.remoteStatus,
              newer: before?.newer ?? null,
            }
          : focus
            ? { records: rec.r?.records ?? [], ...deriveOlderPagingState(rec.r), newer: null }
            : mergeLiveRecordReload(before && before.anchoredTo === focus ? before : undefined, rec.r, undefined, keepOldest)
        const headChanged = !reset && rec.ok && !!before && (before.records[0]?.id ?? null) !== (merged.records[0]?.id ?? null)
        if (headChanged && !bumpedHead) {
          bumpedHead = true
          scopeEpoch.current++
          olderInFlight.current = false
        }
        const invalidatesOlder = reset || headChanged
        const newer = rec.ok ? (merged.newer ?? (rec.r?.has_newer ? rec.r.newer ?? null : null)) : before?.newer ?? null
        const aroundFallback: RecordAroundFallback | null = !!focus && rec.ok && rec.r?.around_found === false
          ? (rec.r.around_reason === "purged" ? "purged" : "missing")
          : null
        const data: Data = {
          badge: r.conversation,
          msgs: r.messages.map(msgOf),
          raw: new Map(r.messages.map((m) => [m.id, m])),
          records: merged.records,
          next: merged.next,
          remoteMore: merged.remoteMore,
          remoteNext: merged.remoteNext,
          historyEnd: merged.historyEnd,
          remoteStatus: merged.remoteStatus,
          newer,
          aroundFallback,
          anchoredTo: focus,
        }
        queueMicrotask(() => markRead(data))
        return {
          scope,
          data,
          error: false,
          loading: false,
          older: old.scope === scope && !invalidatesOlder ? old.older : false,
          olderError: old.scope === scope && !invalidatesOlder ? old.olderError : "",
          emptyAutoAttempts: old.scope === scope && !reset ? old.emptyAutoAttempts : 0,
          newer: false,
        }
      })
    }).catch((e) => {
      if (!active(id)) return
      // Other failures are retryable and retain the loaded messages.
      if (e instanceof HubError && e.status === 404) setState({ scope, data: null, error: false, loading: false, older: false, olderError: "", emptyAutoAttempts: 0, newer: false })
      else setState(old => old.scope === scope
        ? { ...old, error: true, loading: false, newer: false }
        : { scope, data: undefined, error: true, loading: false, older: false, olderError: "", emptyAutoAttempts: 0, newer: false })
    })
  }, [space, scope, focus, active, markRead])
  /** the page before the oldest record shown (local first, then bounded remote cursor paging) */
  const older = useCallback((opts?: { manual?: boolean }) => {
    const s = shown.current
    const d = s?.scope === scope ? s.data : undefined
    if (!space || !d || olderInFlight.current) return
    const manual = !!opts?.manual
    const isRemote = !d.next && d.remoteMore
    if (!d.next && !isRemote) return
    const expectedHeadId = d.records[0]?.id ?? null
    const localBefore = d.next ?? (d.records[0] ? { before: d.records[0].created, before_id: d.records[0].id } : null)
    const remoteCursor: RecordRemoteCursor | undefined = isRemote
      ? (d.remoteNext ?? (d.records[0] ? { before_ms: d.records[0].created, page_token: null } : undefined))
      : undefined
    const myEpoch = scopeEpoch.current
    olderInFlight.current = true
    setState(old => ({
      ...old,
      older: true,
      olderError: "",
      ...(manual ? { emptyAutoAttempts: 0 } : {}),
    }))
    const req = isRemote
      ? conversationsApi.record(space, localBefore, RECORD_PAGE, {
          includeRemote: true,
          before: remoteCursor?.before_ms,
          pageToken: remoteCursor?.page_token,
        })
      : conversationsApi.record(space, d.next, RECORD_PAGE)
    req.then((rec) => {
      if (myEpoch !== scopeEpoch.current || !sameScope()) return
      olderInFlight.current = false
      setState(old => {
        if (myEpoch !== scopeEpoch.current) return old
        if (old.scope !== scope || !old.data) return { ...old, older: false }
        if ((old.data.records[0]?.id ?? null) !== expectedHeadId) return { ...old, older: false }
        if (isRemote && (rec?.remote_status === "error" || rec?.remote_status === "unavailable")) {
          const { records, trimmedNewer } = mergeOlderRecords(old.data.records, rec?.records ?? [])
          return {
            ...old,
            older: false,
            olderError: tr("thread:record.olderFailed"),
            data: {
              ...old.data,
              records,
              remoteMore: true,
              remoteNext: rec.remote_next ?? remoteCursor ?? old.data.remoteNext,
              historyEnd: false,
              remoteStatus: rec.remote_status,
              newer: trimmedNewer ?? old.data.newer,
            },
          }
        }
        const { records, addedCount, trimmedNewer } = mergeOlderRecords(old.data.records, rec?.records ?? [])
        const paging = deriveOlderPagingState(rec)
        const emptyAutoAttempts = addedCount > 0 || manual
          ? 0
          : !paging.historyEnd && (!!paging.next || paging.remoteMore)
            ? old.emptyAutoAttempts + 1
            : old.emptyAutoAttempts
        return {
          ...old,
          older: false,
          olderError: "",
          emptyAutoAttempts,
          data: {
            ...old.data,
            records,
            next: paging.next,
            remoteMore: paging.remoteMore,
            remoteNext: paging.remoteNext,
            historyEnd: paging.historyEnd,
            remoteStatus: paging.remoteStatus,
            newer: trimmedNewer ?? old.data.newer,
          },
        }
      })
    }).catch(() => {
      if (myEpoch !== scopeEpoch.current || !sameScope()) return
      olderInFlight.current = false
      setState(old => (myEpoch === scopeEpoch.current && old.scope === scope
        ? { ...old, older: false, olderError: tr("thread:record.olderFailed") }
        : old))
    })
  }, [space, scope, sameScope])
  /** the page after the newest record shown when viewing a historical anchored slice */
  const loadNewer = useCallback(() => {
    const s = shown.current
    const d = s?.scope === scope ? s.data : undefined
    if (!space || !d?.newer || s.newer) return
    const id = request.current
    setState(old => ({ ...old, newer: true }))
    conversationsApi.recordAfter(space, d.newer).then((rec) => {
      if (!active(id)) return
      let updatedForRead: Data | null = null
      let bumpedTrim = false
      setState(old => {
        if (old.scope !== scope || !old.data) return { ...old, newer: false }
        const { records, trimmedOlder } = mergeNewerRecords(old.data.records, rec?.records ?? [])
        if (trimmedOlder && !bumpedTrim) {
          bumpedTrim = true
          scopeEpoch.current++
          olderInFlight.current = false
        }
        const nextNewer = rec?.has_newer ? rec.newer ?? null : null
        const nextData: Data = {
          ...old.data,
          records,
          newer: nextNewer,
          ...(trimmedOlder ? {
            next: trimmedOlder,
            remoteMore: false,
            remoteNext: null,
            historyEnd: false,
            remoteStatus: "idle" as const,
          } : {}),
        }
        if (!nextNewer) updatedForRead = nextData
        return { ...old, newer: false, ...(trimmedOlder ? { older: false } : {}), data: nextData }
      })
      if (updatedForRead) markRead(updatedForRead)
    }).catch(() => { if (active(id)) setState(old => ({ ...old, newer: false })) })
  }, [space, scope, active, markRead])
  useEffect(() => {
    olderInFlight.current = false
    scopeEpoch.current++
    load()
    return () => {
      scopeEpoch.current++
      request.current++
      olderInFlight.current = false
    }
  }, [load])
  const reload = useCallback(() => load(), [load])
  const jumpToLatest = useCallback(() => load({ reset: true }), [load])
  const liveReload = useCallback(() => {
    if (shown.current?.scope === scope && shown.current.data?.newer) return
    load()
  }, [scope, load])
  /* a chat message's event names its space (`sp_…`), the conversation is `chan:sp_…` */
  useHubEvents(["message", "chan_message"], liveReload, 250, { filter: (e) =>
    !!space && (e.type === "message" ? e.space === space : matchesSpace(e as { space_id?: string }, space.replace(/^chan:/, ""))) })
  // Hide the previous scope immediately, before the new effect starts its request.
  const mine = state.scope === scope
  return {
    data: mine ? state.data : undefined,
    error: mine && state.error,
    loading: mine ? state.loading : !!space,
    reload,
    older,
    loadingOlder: mine && state.older,
    olderError: mine ? state.olderError : "",
    emptyAutoAttempts: mine ? state.emptyAutoAttempts : 0,
    loadNewer,
    jumpToLatest,
    loadingNewer: mine && state.newer,
  }
}

/** The channel accounts you see, for the switcher and the list's filter. */
export function useChannels() {
  const [list, setList] = useState<ChannelEntry[] | undefined>()
  const [error, setError] = useState("")
  const scope = st.workspace?.id, hub = hubBase()
  const request = useRef(0)
  const load = useCallback(() => {
    const id = ++request.current
    const active = () => id === request.current && st.workspace?.id === scope && hubBase() === hub
    conversationsApi.channels().then(
      (c) => { if (active()) { setList(c); setError("") } },
      (e: Error) => { if (active()) setError(e.message) },
    )
  }, [scope, hub])
  useEffect(() => { setList(undefined); setError(""); load(); return () => { request.current++ } }, [load])
  useEffect(() => { window.addEventListener(READ_EV, load); return () => window.removeEventListener(READ_EV, load) }, [load])
  useHubEvents(["chan_message", "space", "connection"], load, 1000, { maxWait: 5000 })
  return { channels: list, error, retry: load }
}

/* a chan_out status from the Hub to its label; an unknown status shows as it is */
const CHAN_OUT = { sent: "thread:chanOut.sent", checking: "thread:chanOut.checking", pending: "thread:chanOut.pending", draft: "thread:chanOut.draft", failed: "thread:chanOut.failed", blocked: "thread:chanOut.blocked", unknown: "thread:chanOut.unknown", discarded: "thread:chanOut.discarded", disconnected: "thread:chanOut.disconnected", skipped: "thread:chanOut.notSent" } as const

/** Keeps wall-clock `now` fresh once per second only while an approved outbound `send_at` countdown is active. */
export function useUndoCountdown(active: boolean, sendAt?: number | null): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const start = Date.now()
    setNow(start)
    if (!active || sendAt == null || !Number.isFinite(sendAt) || sendAt <= start) return
    const id = window.setInterval(() => {
      const tick = Date.now()
      setNow(tick)
      if (tick >= sendAt) window.clearInterval(id)
    }, UNDO_TICK_MS)
    return () => window.clearInterval(id)
  }, [active, sendAt])
  return now
}

/** Open channel reply drafts living directly inside the conversation (#213, #268 multi-topic splits).
 *  Shows every open `tier === "draft"` decision for this space with recipient/speaker/why/disclosure context,
 *  in-place editing, send, rewrite, and discard controls. */
export function ConversationDraft({ conv, decisionIds, provider }: { conv: string; decisionIds: ReadonlySet<string>; provider?: string | null }) {
  const decisions = useOpenDecisions()
  const spaceId = conv.replace(/^chan:/, "")
  const drafts = decisions.filter((d) => d.tier === "draft" && (d.space_id === spaceId || decisionIds.has(d.id)))
  if (!drafts.length) return null
  return <div className="flex flex-col gap-3" data-conversation-drafts>
    {drafts.map((d, idx) => (
      <DraftBubble key={d.id} id={d.id} subjectId={d.subject_id} text={d.draft} options={d.options}
        index={drafts.length > 1 ? idx + 1 : undefined} total={drafts.length > 1 ? drafts.length : undefined} provider={provider} />
    ))}
  </div>
}

function DraftBubble({ id, subjectId, text, options, index, total, provider }: {
  id: string; subjectId: string; text: string; options: string[]
  index?: number; total?: number; provider?: string | null
}) {
  const t = useT(), [edit, setEdit] = useState<{ previous: string; text: string } | null>(null)
  const [busy, setBusy] = useState(false)
  const run = async (action: () => Promise<unknown>) => {
    setBusy(true)
    try { if (await action()) setEdit(null) } finally { setBusy(false) }
  }
  const extraOpts = options.filter((o) => o !== "yes" && o !== "no")
  return <section className="flex w-full max-w-[600px] flex-col gap-2.5 self-end rounded-2xl border border-dashed border-blue/50 bg-blue/5 p-3.5" data-conversation-draft={id}>
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="flex items-center gap-2 type-footnote font-semibold text-blue">
        <span>{t("thread:chanOut.draftBubble")}</span>
        {index !== undefined && total !== undefined && <span className="rounded-md bg-blue/10 px-1.5 py-0.5 tabular-nums">{t("thread:chanOut.draftPart", { index, total })}</span>}
      </div>
      <MessageOpenInSourceApp message={subjectId} provider={provider} />
    </div>
    <OutContext id={subjectId} />
    {edit ? <Textarea autoFocus aria-label={t("thread:chanOut.draftBubble")} value={edit.text} maxLength={4000}
      onChange={(e) => setEdit({ ...edit, text: e.target.value })} />
      : <div className="rounded-xl bg-card/80 px-3 py-2"><Markdown text={text} /></div>}
    <div className="flex flex-wrap justify-end gap-2">
      {edit ? <>
        <Button size="sm" variant="ghost" disabled={busy} onClick={() => setEdit(null)}>{t("common:action.cancel")}</Button>
        <Button size="sm" disabled={busy || !edit.text.trim()} onClick={() => void run(() => editReplyDraft(id, edit.previous, edit.text))}>{t("common:action.save")}</Button>
      </> : <>
        <Button size="sm" variant="ghost" disabled={busy} onClick={() => void run(() => discardOut(id))} data-draft-skip>{t("thread:chanOut.discard")}</Button>
        {extraOpts.map((o) => (
          <Button key={o} size="sm" variant="ghost" disabled={busy} onClick={() => void run(() => decide("", o, undefined, id))} data-draft-choice={o}>{optionLabel("chan_message", o)}</Button>
        ))}
        <Button size="sm" variant="outline" disabled={busy} onClick={() => setEdit({ previous: text, text })} data-draft-edit>{t("common:action.edit")}</Button>
        <Button size="sm" disabled={busy || !text.trim()} onClick={() => void run(() => decide("", "yes", text, id))} data-draft-send>{t("thread:chanOut.send")}</Button>
      </>}
    </div>
  </section>
}

/** in place of the composer: this conversation is read here, said there (one quiet line and the way to the chat's page) */
export function ImReadOnly({ b }: { b: ConvBadge }) {
  const t = useT()
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-1 type-footnote text-muted-foreground" data-im-readonly>
      <span className="min-w-0 flex-1">{t(b.dm ? "thread:conv.readOnlyDm" : "thread:conv.readOnlyGroup")}</span>
      <Button size="xs" variant="ghost" className="shrink-0 text-muted-foreground" onClick={() => go("#/channels/space/" + b.space_id)} data-open-space>
        <ExternalLinkIcon />{t(b.dm ? "thread:conv.openDm" : "thread:conv.openGroup")}
      </Button>
    </div>
  )
}

/* a handling's name; read when it renders so it follows the language */
const HANDLING: Record<Exclude<Handling["state"], "none">, `thread:record.${string}`> = {
  answered: "thread:record.answered", drafted: "thread:record.drafted", blocked: "thread:record.blocked", unknown: "thread:record.unknown", recalled: "thread:record.recalled", local: "thread:record.local", waiting: "thread:record.waiting", item: "thread:record.item", working: "thread:record.working",
  failed: "thread:record.failed", skipped: "thread:record.skipped", decided: "thread:record.decided", recorded: "thread:record.recorded",
}

/** what Steve did with a received message (#243): its state as a badge, the reason after it, expandable interception
 *  details when a safety/policy gate held back a reply, stop control for active work, and links to its item, open card, or main conversation. */
export function HandlingLine({ h, side = "end", spaceId, connectionId, onReload, onStop, stopping = false }: {
  h?: Handling; side?: "start" | "end"; spaceId?: string; connectionId?: string | null; onReload?: () => void; onStop?: () => void; stopping?: boolean
}) {
  const t = useT()
  const [open, setOpen] = useState(false)
  const now = useUndoCountdown(h?.state === "working" && h.out_status === "pending", h?.out_send_at)
  if (!h || h.state === "none") return null
  const tone = handlingTone(h.state, h.skip) ?? "neutral", detail = handlingDetail(h)
  const skip = h.state === "skipped" && hasSkipDetails(h.skip) ? h.skip! : null
  const badgeLabel = h.state === "working" ? workingHandlingLabel(h, now) : t(HANDLING[h.state] as "thread:record.answered")
  const decisionId = h.decision
  const row = (
    <div className={cn("flex min-w-0 max-w-full flex-wrap items-center gap-x-2 gap-y-1 type-footnote", side === "end" ? "justify-end self-end text-right" : "self-start")} data-handling={h.state} data-handling-out-status={h.out_status ?? undefined}>
      <Badge tone={tone} dot live={h.state === "working"}>{badgeLabel}</Badge>
      {h.state === "working" && onStop && (
        <Button size="xs" variant="outline" className="shrink-0 whitespace-nowrap" disabled={stopping} onClick={onStop} data-handling-stop>
          {stopping ? <Spinner className="size-3" /> : <SquareIcon className="size-3" />}
          {t(stopping ? "thread:record.stopping" : "thread:record.stop")}
        </Button>
      )}
      {h.state === "failed" && h.out_status === "sent" && <span className="text-muted-foreground">{t("thread:record.failureNoticeSent")}</span>}
      {detail && <span className={cn("min-w-0 break-words", h.state === "failed" ? "text-destructive" : "text-muted-foreground")} data-handling-detail>{detail}</span>}
      {skip && (
        <CollapsibleTrigger render={
          <Button size="xs" variant="ghost" className="text-muted-foreground" data-skip-toggle>
            {open ? t("thread:record.skipHide") : t("thread:record.skipInspect")}
            <ChevronDownIcon className={cn("size-3.5 transition-transform", open && "rotate-180")} />
          </Button>
        } />
      )}
      {h.item && <Button size="xs" variant="ghost" className="font-mono tabular-nums" onClick={() => go("#/items/" + h.item)} data-handling-item={h.item}>{h.item}</Button>}
      {decisionId && <Button size="xs" variant="outline" onClick={() => go(inboxDecisionHref(decisionId))} data-handling-decision={decisionId}>{t("thread:record.open")}</Button>}
      {h.main_turn && <Button size="xs" variant="ghost" onClick={() => go("#/")} data-handling-main={h.main_turn}>{t("thread:record.inMain", { name: st.bots.steve?.n ?? "Steve" })}</Button>}
    </div>
  )
  if (!skip) return row
  return (
    <Collapsible open={open} onOpenChange={setOpen} className={cn("flex w-full min-w-0 flex-col", side === "end" ? "items-end" : "items-start")}>
      {row}
      <CollapsibleContent className="mt-1.5 w-full max-w-[600px]">
        <SkipDetailPanel skip={skip} spaceId={spaceId} connectionId={connectionId} onReload={onReload} />
      </CollapsibleContent>
    </Collapsible>
  )
}

function SkipDetailPanel({ skip, spaceId, connectionId, onReload }: { skip: SkipDetail; spaceId?: string; connectionId?: string | null; onReload?: () => void }) {
  const t = useT()
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")
  const [promoted, setPromoted] = useState(false)
  useEffect(() => {
    setPromoted(false)
    setErr("")
  }, [skip.source_message_id])
  const promoteToDraft = async () => {
    if (!skip.source_message_id || busy) return
    setBusy(true); setErr("")
    try {
      const res = await conversationsApi.draftSkipped(skip.source_message_id)
      if (res.status === "draft") {
        setPromoted(true)
        toast(t("thread:record.skipDraftCreated"))
      } else {
        setErr(t("thread:record.skipDraftUnexpected", { status: outStatusLabel(res.status) }))
      }
      onReload?.()
    } catch (e) {
      setErr(e instanceof Error ? e.message : t("thread:record.skipDraftFailed"))
    } finally {
      setBusy(false)
    }
  }
  const actions = skip.actions ?? []
  const canDraft = actions.includes("draft_for_approval") && !!skip.source_message_id && !promoted
  const canSpace = actions.includes("inspect_space") && !!spaceId
  const canConn = actions.includes("view_connection")
  const showBasis = hasSkipBasis(skip)
  return (
    <div className="flex flex-col gap-2.5 rounded-xl border border-border/70 bg-card/90 p-3 text-left shadow-xs" data-skip-panel={skip.code}>
      {showBasis && (
        <div className="flex flex-col gap-1" data-skip-basis>
          <div className="type-label text-muted-foreground">{t("thread:record.skipBasisHeading")}</div>
          {skip.audience_summary && (
            <div className="type-footnote text-foreground/85" data-skip-audience>
              {t("thread:record.skipAudience", { audience: skip.audience_summary })}
            </div>
          )}
          {skip.audience_member_count === 0 && (
            <div className="type-footnote text-attention" data-skip-member-hint>
              {t("thread:record.skipMemberCountUnknown")}
            </div>
          )}
          {skip.audience_external === true && (
            <div className="type-footnote text-attention" data-skip-external-hint>
              {t("thread:record.skipAudienceExternal")}
            </div>
          )}
          {skip.summary && (
            <div className="break-words type-footnote text-muted-foreground" data-skip-summary>{skip.summary}</div>
          )}
          {!!skip.flagged_spans?.length && (
            <ul className="mt-1 flex flex-col gap-1.5" data-skip-spans>
              {skip.flagged_spans.map((span, idx) => (
                <li key={`${idx}:${span.text}`} className="rounded-lg bg-muted/45 px-2.5 py-1.5 type-footnote">
                  {span.text && <div className="break-words font-medium text-foreground/90">“{span.text}”</div>}
                  {span.reason && <div className="break-words text-muted-foreground">{span.reason}</div>}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
      {skip.draft_text && (
        <div className="flex flex-col gap-1" data-skip-draft>
          <div className="type-label text-muted-foreground">{t("thread:record.skipDraftHeading")}</div>
          <div className="whitespace-pre-wrap break-words rounded-lg bg-muted/50 px-2.5 py-2 type-callout text-foreground/90">
            {skip.draft_text}
          </div>
        </div>
      )}
      {err && <p role="alert" className="type-footnote text-destructive" data-skip-error>{err}</p>}
      {(canDraft || canSpace || canConn) && (
        <div className="flex flex-wrap items-center gap-2 pt-0.5" data-skip-actions>
          {canDraft && (
            <Button size="xs" variant="outline" disabled={busy} onClick={() => void promoteToDraft()} data-skip-action="draft_for_approval">
              {busy && <LoaderIcon className="size-3 animate-spin" />}
              {t("thread:record.skipActionDraft")}
            </Button>
          )}
          {canSpace && (
            <Button size="xs" variant="ghost" onClick={() => go("#/channels/space/" + spaceId)} data-skip-action="inspect_space">
              <ExternalLinkIcon className="size-3" />
              {t("thread:record.skipActionSpace")}
            </Button>
          )}
          {canConn && (
            <Button size="xs" variant="ghost" onClick={() => go(skipConnectionHref(connectionId))} data-skip-action="view_connection">
              <ExternalLinkIcon className="size-3" />
              {t("thread:record.skipActionConnection")}
            </Button>
          )}
        </div>
      )}
    </div>
  )
}

/* a sent message's status → its label; an unknown status shows as it is */
const OUT_LABEL = { ...CHAN_OUT, recalled: "thread:chanOut.recalled" } as const
export function outStatusLabel(status: string): string {
  return status in OUT_LABEL ? tr(OUT_LABEL[status as keyof typeof OUT_LABEL]) : status
}

/** the top of a channel conversation: earlier messages of the chat, a page at a time */
export function OlderRecords({
  more,
  remote,
  loading,
  historyEnd,
  error,
  hasRecords,
  onMore,
}: {
  more: boolean
  remote?: boolean
  loading: boolean
  historyEnd?: boolean
  error?: string
  hasRecords?: boolean
  onMore: () => void
}) {
  const t = useT()
  if (more || error) {
    return (
      <div className="my-2 flex flex-col items-center justify-center gap-1.5" data-record-older={loading ? "loading" : error ? "error" : "more"}>
        {loading
          ? <span className="flex items-center gap-2 type-footnote text-muted-foreground"><LoaderIcon className="size-3.5 animate-spin" />{t("pages:chat.loadingOlder")}</span>
          : <>
            {error && <p role="alert" className="type-footnote text-destructive" data-record-older-error>{error}</p>}
            <Button size="xs" variant="outline" onClick={onMore}>
              {error ? t("common:action.retry") : t(remote ? "thread:record.olderRemote" : "thread:record.older")}
            </Button>
          </>}
      </div>
    )
  }
  if (historyEnd && hasRecords) {
    return (
      <div className="my-2 flex items-center justify-center gap-2 type-footnote text-tertiary" data-record-history-end>
        <span className="h-px w-8 bg-border/70" />
        <span>{t("thread:record.historyEnd")}</span>
        <span className="h-px w-8 bg-border/70" />
      </div>
    )
  }
  return null
}

/** bottom of an anchored historical slice: load newer messages or jump back to the latest end */
export function NewerRecords({ more, loading, onMore, onJumpLatest }: {
  more: boolean; loading: boolean; onMore: () => void; onJumpLatest: () => void
}) {
  const t = useT()
  if (!more) return null
  return (
    <div className="mt-5 flex flex-wrap items-center justify-center gap-2 type-footnote text-tertiary" data-record-newer={loading ? "loading" : "more"}>
      {loading
        ? <span className="flex items-center gap-2"><LoaderIcon className="size-3.5 animate-spin" />{t("thread:record.loadingNewer")}</span>
        : <>
          <Button size="xs" variant="ghost" className="text-muted-foreground" onClick={onMore} data-record-newer-more>{t("thread:record.newer")}</Button>
          <Button size="xs" variant="outline" onClick={onJumpLatest} data-jump-latest>{t("thread:record.jumpLatest")}</Button>
        </>}
    </div>
  )
}
