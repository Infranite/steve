import { isThinking } from "@/store"
import { getItems, itemOf } from "@/store"
import { allItemViews, useArchived } from "@/data/sync"
/* The composer every page writes with: the main conversation, an item's page and a session's.
 * Steve's own behaviour – the marked text (items, mentions, commands), the #/@// menus, drafts that survive a reload,
 * uploads, idempotent sends – inside affectUI's Chat Composer card, with Run Controls' buttons at its end: Send when
 * the other side is idle; while it works Stop (or Esc), and once something is typed 排队 (and, where a running turn
 * takes a note, 插话: Enter steers, ⌥ Enter queues). What waits for the turn sits in the card above the field. */
import { Fragment, useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react"
import { AtSignIcon, BotIcon, ClipboardListIcon, FileTextIcon, FolderPlusIcon, HashIcon, PaperclipIcon, SlashIcon, XIcon } from "lucide-react"
import { cn } from "cn"
import { cue } from "@/bus"
import { useT } from "@/i18n"
import { formatBotName, st } from "@/store"
import { itemDisplayStatus } from "@/store"
import { useMentions } from "@/people/mention"
import { readDraft, saveDraft, draftToSend, clearSentDraft } from "@/composer-draft"
import { useUploads, PendingList, ACCEPT } from "@/attach"
import type { RFile } from "@/api"
import type { ItemRelationKind, ThreadRef } from "@/gen"
import { Select } from "@/components/affect/select-clean"
import { CommandMenu } from "@/components/affect/command-menu-clean"
import { Kbd } from "@/components/ui/kbd"
import { ChatComposer, type ComposerAddRow } from "@/components/affect/chat-composer-clean"
import { RunActions, RunContext, runKey, type RunActionsLabels } from "@/components/affect/run-controls-clean"
import { ItemNo, Status, useLinger } from "@/ui"
import { ActorAvatar } from "@/components/actor-avatar"

/** Maximum structured item references per conversation message (`steve_types::MAX_THREAD_REFS`). */
const MAX_THREAD_REFS = 10
/** Maximum character length for structured reference `title` / `why` (`steve-hub` `MAX_THREAD_REF_TEXT_LEN`). */
const MAX_THREAD_REF_TEXT_LEN = 200
const clipRefText = (s?: string) => {
  const trimmed = s?.trim()
  return trimmed ? Array.from(trimmed).slice(0, MAX_THREAD_REF_TEXT_LEN).join("") : undefined
}
const sanitizeItemRefs = (refs: ThreadRef[]): ThreadRef[] =>
  refs.map((r) => ({ ...r, title: clipRefText(r.title), why: clipRefText(r.why) }))
/** the composer's slash commands: [the token the Hub reads after "/", the command id]; label and description by id */
export const COMMANDS: [string, "newItem" | "newProject" | "digest" | "newBot"][] = [["新事项", "newItem"], ["新项目", "newProject"], ["汇报", "digest"], ["新 Bot", "newBot"]]
const CMD_ICON = { newItem: FileTextIcon, newProject: FolderPlusIcon, digest: ClipboardListIcon, newBot: BotIcon }
type MenuKind = "#" | "@" | "/"
/* the key that queues while a turn runs (runKey takes altKey): Option (⌥) on a Mac, Alt elsewhere */
const mac = typeof navigator !== "undefined" && /mac|iphone|ipad|ipod/i.test((navigator as Navigator & { userAgentData?: { platform?: string } }).userAgentData?.platform || navigator.platform || navigator.userAgent)
const ALT = mac ? { glyph: "⌥", name: "Option" } : { glyph: "Alt ", name: "Alt" }
/* what the composer marks in its text: the same tokens the Hub reads (an item id, “@名字”, a leading “/命令”), plus the one being typed */
type Mark = "item" | "bot" | "party" | "cmd" | "typing"
const MARK: Record<Mark, string> = {
  item: "bg-blue/12 text-blue ring-blue/12", bot: "bg-blue/12 text-blue ring-blue/12",
  party: "bg-foreground/10 text-foreground ring-foreground/10", cmd: "bg-foreground/10 text-foreground ring-foreground/10",
  typing: "bg-foreground/[0.05] text-muted-foreground ring-foreground/[0.05]",
}
const TOKEN = /(?<![\w@#-])#?[A-Za-z]{1,6}-\d+(?![\w-])|(?<!\S)@[^\s#@]+|^\/\S+/g
export function markText(v: string, at: (ins: string) => "bot" | "party" | undefined, typing?: [number, number] | null): [string, Mark | null][] {
  const rs: [number, number, Mark][] = []
  for (const m of v.matchAll(TOKEN)) {
    const t = m[0], k: Mark | undefined = t[0] === "@" ? at(t) : t[0] === "/" ? (COMMANDS.some(([n]) => "/" + n.replace(/\s+/g, "") === t.replace(/\s+/g, "")) ? "cmd" : undefined)
      : getItems().some((i) => i.id === t.replace(/^#/, "").toUpperCase()) ? "item" : undefined
    if (k) rs.push([m.index, m.index + t.length, k])
  }
  if (typing && typing[1] > typing[0] && !rs.some(([a, b]) => a < typing[1] && typing[0] < b)) rs.push([typing[0], typing[1], "typing"])
  rs.sort((a, b) => a[0] - b[0])
  const out: [string, Mark | null][] = []
  let at0 = 0
  for (const [a, b, k] of rs) { if (a > at0) out.push([v.slice(at0, a), null]); out.push([v.slice(a, b), k]); at0 = b }
  if (at0 < v.length) out.push([v.slice(at0), null])
  return out
}
/** what a page may do with its composer: a withdrawn queued message goes back into it when it is empty */
export type ComposerHandle = { empty: () => boolean; fill: (text: string, files: RFile[]) => void; focus: () => void }
/** how a message sent while the other side works goes: 插话 (into the running turn) or 排队 (after it) */
export type SendHow = "steer" | "queue"
export type ComposerProps = {
  handle?: { current: ComposerHandle | null }
  draftKey?: string
  /** `clientId`: the same for every retry of one unchanged draft (send idempotency); `how`: set while `busy` */
  placeholder: string; onSend: (t: string, files: string[], refs: RFile[], mentions: { kind: "party" | "bot"; id: string }[], clientId: string, how?: SendHow, itemRefs?: ThreadRef[]) => void | boolean | Promise<void | boolean>
  /** where the message goes (harness · model), a quiet label */
  model?: string
  /** the harness's mark before that label */
  modelIcon?: ReactNode
  /** the page's own toggles, after the plus */
  left?: ReactNode; autoFocus?: boolean; className?: string; testId?: string; disabled?: boolean
  /** `busy`: the other side is working. With `onStop` there is a stop button (and Esc), and sending still works: the
   * page queues what is sent meanwhile – or, with `steers`, Enter puts it into the running turn and ⌥ Enter queues it */
  busy?: boolean; onStop?: () => void | Promise<void>; steers?: boolean; onCommand?: (c: string) => void
  /** in the card above the field: what waits for the turn */
  queue?: ReactNode
  /** the share of the context window in use (0–1) and what it means, as a ring */
  context?: { value: number; title: string }
}
/** the run buttons' words (also the showroom's) */
export const runLabels = (tr: ReturnType<typeof useT>, steers?: boolean): RunActionsLabels => ({
  send: tr("core:composer.send"), sending: tr("core:composer.submitting"), stop: tr("core:composer.stop"), stopping: tr("core:composer.stopping"), stopTip: tr("core:composer.stopTip"),
  queue: tr("core:composer.queue"), queueTip: steers ? tr("core:composer.queueTipSteer", { key: ALT.glyph + "⏎" }) : tr("core:composer.queueSendTip"), steer: tr("core:composer.steer"), steerTip: tr("core:composer.steerTip"),
})
export function Composer(props: ComposerProps) {
  return <ComposerInput key={props.draftKey} {...props} />
}
function ComposerInput({ placeholder, onSend, model, modelIcon, left, autoFocus, className, testId, disabled, busy, onStop, steers, onCommand, handle, draftKey, queue, context }: ComposerProps) {
  const tr = useT()
  const [initial] = useState(() => readDraft(draftKey))
  const [v, setV] = useState(initial.text)
  const [itemRefs, setItemRefs] = useState<ThreadRef[]>(() => initial.itemRefs ?? [])
  const [sending, setSending] = useState(false)
  /* stop was pressed and the turn has not ended yet; a stop that never lands frees the button again */
  const [stopping, setStopping] = useState(false)
  useEffect(() => { if (!busy) setStopping(false) }, [busy])
  useEffect(() => { if (!stopping) return; const t = setTimeout(() => setStopping(false), 10_000); return () => clearTimeout(t) }, [stopping])
  const stop = () => { if (!onStop || stopping) return; setStopping(true); void Promise.resolve(onStop()).catch(() => setStopping(false)) }
  const queues = !!busy && !!onStop
  const inFlight = useRef(false)
  const up = useUploads(initial.files, draftKey, (files) => {
    const draft = readDraft(draftKey)
    saveDraft(draftKey, { ...draft, files })
  })
  const [drag, setDrag] = useState(0)
  const [menu, setMenu] = useState<{ kind: MenuKind; q: string; start: number; end: number } | null>(null)
  const [sel, setSel] = useState(0)
  const ta = useRef<HTMLTextAreaElement>(null)
  const fileInput = useRef<HTMLInputElement>(null)
  const chat = testId === "chat"
  const men = useMentions(chat && menu?.kind === "@" ? menu.q : null, initial.mentions)
  const archivedItems = useArchived(chat && menu?.kind === "@")
  useEffect(() => { saveDraft(draftKey, { text: v, files: up.ready, mentions: men.snapshot(), ...(itemRefs.length ? { itemRefs } : {}) }) }, [draftKey, v, up.list, itemRefs])
  /* attachments go by id once uploaded; sending waits until every upload has finished (failed ones are just left out) */
  const live = useRef({ v, n: up.list.length, r: itemRefs.length }); live.current = { v, n: up.list.length, r: itemRefs.length }
  useEffect(() => {
    if (!handle) return
    handle.current = { empty: () => !live.current.v.trim() && !live.current.n && !live.current.r, focus: () => ta.current?.focus(), fill: (t, fs) => { setV(t); up.put(fs); requestAnimationFrame(() => { ta.current?.focus(); ta.current?.setSelectionRange(t.length, t.length) }) } }
    return () => { handle.current = null }
  }, [handle])
  const has = !!v.trim() || up.ready.length > 0
  const canSend = !disabled && !up.uploading && has
  const send = async (how?: SendHow) => {
    const t = v.trim()
    if (disabled || (busy && !onStop) || inFlight.current || up.uploading || (!t && !up.ready.length)) return
    const cleanedRefs = itemRefs.length ? sanitizeItemRefs(itemRefs) : undefined
    const sentDraft = draftToSend(draftKey, { text: v, files: up.ready, mentions: men.snapshot(), ...(cleanedRefs ? { itemRefs: cleanedRefs } : {}) })
    inFlight.current = true; setSending(true)
    try {
      const sent = await onSend(t || "（附件）", up.ready.map((f) => f.id), up.ready, men.take(t), sentDraft.clientId, queues ? how ?? (steers ? "steer" : "queue") : undefined, cleanedRefs)
      if (sent === false) return
      if (clearSentDraft(draftKey, sentDraft)) { setV(""); up.clear(); men.clear(); setItemRefs([]); setMenu(null) }
    } catch { /* the action reports its error; keep the draft for retry */ }
    finally {
      inFlight.current = false; setSending(false)
      requestAnimationFrame(() => {
        const el = ta.current, active = document.activeElement
        if (!el) return
        if (!active || active === document.body || active === document.documentElement || active === el || el.closest("[data-composer]")?.contains(active)) el.focus()
      })
    }
  }
  const takeFiles = (fs: FileList | File[] | null | undefined) => { if (!disabled && !inFlight.current && fs && fs.length) { up.add(fs); return true } return false }
  const isFileDrag = (e: React.DragEvent) => [...(e.dataTransfer?.types ?? [])].includes("Files")
  type Opt = { id: string; label: ReactNode; ins: string; cmd?: string; item?: { id: string; title: string } }
  const head = menu?.kind === "#" ? <><HashIcon className="size-3.5" />{tr("core:composer.headItem")}</> : menu?.kind === "@" ? <><AtSignIcon className="size-3.5" />{tr("core:composer.headMention")}</> : <><SlashIcon className="size-3.5" />{tr("core:composer.headCommand")}</>
  const itemHead = <><HashIcon className="size-3.5" />{tr("core:composer.headItems")}</>
  const atQ = menu?.kind === "@" ? menu.q.toLowerCase() : ""
  const atItemPool = menu?.kind === "@"
    ? (() => {
        const seen = new Set<string>()
        const pool = []
        for (const item of getItems()) {
          if (!seen.has(item.id)) { seen.add(item.id); pool.push(item) }
        }
        for (const view of [...allItemViews().filter((x) => x.archived), ...archivedItems.rows]) {
          if (!seen.has(view.id)) { seen.add(view.id); pool.push(itemOf(view)) }
        }
        return pool
      })()
    : []
  const atItemOpts: Opt[] = menu?.kind === "@"
    ? atItemPool
        .filter((i) => !itemRefs.some((r) => r.id === i.id) && (!atQ || i.id.toLowerCase().includes(atQ) || i.t.toLowerCase().includes(atQ)))
        .slice(0, 6)
        .map((i) => ({
          id: "item:" + i.id,
          ins: "",
          item: { id: i.id, title: i.t },
          label: <><ItemNo id={i.id} className="min-w-[7.5ch]" /><span className="min-w-0 flex-1 truncate type-callout">{i.t}</span><Status s={itemDisplayStatus(i)} /></>,
        }))
    : []
  const fallbackBotOpts: Opt[] = menu?.kind === "@"
    ? Object.keys(st.bots)
        .filter((k) => st.bots[k].on && !st.bots[k].main && (!menu.q || st.bots[k].n.includes(menu.q)))
        .map((k) => ({ id: "bot:" + k, ins: "@" + st.bots[k].n.replace(/\s+/g, ""), label: <><ActorAvatar actorId={k} size={18} tooltip={false} /><span className="type-callout">{formatBotName(st.bots[k].n, st.bots[k].main)}</span><span className="min-w-0 flex-1 truncate type-footnote text-muted-foreground">{tr("core:composer.handTo", { role: st.bots[k].role })}</span></> }))
    : []
  const atMentionOpts: Opt[] = menu?.kind === "@" ? (men.opts ?? fallbackBotOpts) : []
  const atMentionGroups = menu?.kind === "@"
    ? (men.opts ? men.groups(atMentionOpts) : [{ head, xs: fallbackBotOpts }])
    : []
  const atItemFirst = Boolean(menu?.kind === "@" && (/^[a-z]{1,6}-?\d*$/i.test(menu.q) || (atItemOpts.length > 0 && atMentionOpts.length === 0)))
  const atGroups = menu?.kind === "@"
    ? (atItemFirst ? [{ head: itemHead, xs: atItemOpts }, ...atMentionGroups] : [atMentionGroups[0], { head: itemHead, xs: atItemOpts }, ...atMentionGroups.slice(1)].filter(Boolean))
    : []
  const opts: Opt[] = !menu ? [] : menu.kind === "#"
    ? getItems().filter((i) => !i.arch && (!menu.q || i.id.toLowerCase().includes(menu.q.toLowerCase()) || i.t.includes(menu.q))).slice(0, 6).map((i) => ({ id: i.id, ins: i.id, label: <><ItemNo id={i.id} className="min-w-[7.5ch]" /><span className="min-w-0 flex-1 truncate type-callout">{i.t}</span><Status s={itemDisplayStatus(i)} /></> }))
    : menu.kind === "@"
    ? atGroups.flatMap((g) => g.xs)
    : COMMANDS.filter(([n, c]) => !menu.q || n.includes(menu.q) || tr(`core:cmd.${c}`).toLowerCase().includes(menu.q.toLowerCase())).map(([, c]) => ({ id: c, ins: "", cmd: c, label: <><SlashIcon className="size-3.5 text-muted-foreground" /><span className="type-callout">{tr(`core:cmd.${c}`)}</span><span className="min-w-0 flex-1 truncate type-footnote text-muted-foreground">{tr(`core:cmd.${c}Desc`)}</span></> }))
  const activeSel = opts.length ? Math.min(sel, opts.length - 1) : 0
  const track = (val: string, caret: number) => {
    const before = val.slice(0, caret)
    const m = before.match(/#([^\s#@]{0,24})$/) || (chat ? before.match(/(?:^|\s)@([^\s#@]{0,32})$/) : null) || (chat ? before.match(/^\/(\S{0,12})$/) : null)
    const kind: MenuKind | null = !m ? null : m[0].trim().startsWith("#") ? "#" : m[0].trim().startsWith("@") ? "@" : "/"
    if (kind === "#" && !menu && chat) cue("inspect")
    setMenu(m && kind ? { kind, q: m[1], start: caret - m[0].trimStart().length, end: caret } : null); setSel(0)
  }
  const insert = (o: Opt) => {
    if (!menu) return
    if (o.item) {
      const pickedItem = o.item
      const rawBefore = v.slice(0, menu.start), rawAfter = v.slice(menu.end)
      const trimmedAfter = (!rawBefore || /\s$/.test(rawBefore)) ? rawAfter.replace(/^\s+/, "") : rawAfter
      const nv = rawBefore + trimmedAfter, pos = rawBefore.length
      setItemRefs((prev) => (prev.some((r) => r.id === pickedItem.id) || prev.length >= MAX_THREAD_REFS ? prev : [...prev, { kind: "item", id: pickedItem.id, title: clipRefText(pickedItem.title) }]))
      setV(nv); setMenu(null); requestAnimationFrame(() => { ta.current?.focus(); ta.current?.setSelectionRange(pos, pos) })
      return
    }
    men.pick(o)
    if (o.cmd) { setV(""); setMenu(null); onCommand?.(o.cmd); return }
    const nv = v.slice(0, menu.start) + o.ins + " " + v.slice(menu.end), pos = menu.start + o.ins.length + 1
    setV(nv); setMenu(null); requestAnimationFrame(() => { ta.current?.focus(); ta.current?.setSelectionRange(pos, pos) })
  }
  /* the plus menu's “#” and “@”: the trigger goes in at the caret (after a space), and its menu opens as if typed */
  const typeTrigger = (c: "#" | "@") => {
    const el = ta.current, at = el?.selectionStart ?? v.length, end = el?.selectionEnd ?? at
    const pre = v.slice(0, at), ins = (pre && !/\s$/.test(pre) ? " " : "") + c, nv = pre + ins + v.slice(end), pos = at + ins.length
    setV(nv); track(nv, pos)
    requestAnimationFrame(() => { ta.current?.focus(); ta.current?.setSelectionRange(pos, pos) })
  }
  const add: { title?: string; rows: ComposerAddRow[] }[] = [
    { rows: [
      { id: "files", label: tr("core:composer.addFiles"), description: tr("core:composer.addFilesDesc"), icon: <PaperclipIcon strokeWidth={1.75} /> },
      { id: "#", label: tr("core:composer.addItem"), description: "#", icon: <HashIcon strokeWidth={1.75} /> },
      ...(chat ? [{ id: "@", label: tr("core:composer.addMention"), description: "@", icon: <AtSignIcon strokeWidth={1.75} /> }] : []),
    ] },
    ...(chat && onCommand ? [{ title: tr("core:composer.headCommand"), rows: COMMANDS.map(([, c]) => { const I = CMD_ICON[c]; return { id: "cmd:" + c, label: tr(`core:cmd.${c}`), description: tr(`core:cmd.${c}Desc`), icon: <I strokeWidth={1.75} /> } }) }] : []),
  ]
  const onAdd = (id: string) => {
    if (id === "files") { fileInput.current?.click(); return }
    if (id === "#" || id === "@") { typeTrigger(id); return }
    if (id.startsWith("cmd:")) onCommand?.(id.slice(4))
  }
  /* the textarea's own text is transparent; this copy behind it, laid out the same way, shows the marks */
  const mirror = useRef<HTMLDivElement>(null)
  const atKind = (ins: string): "bot" | "party" | undefined => {
    const m = men.known(ins); if (m) return m.kind
    const n = ins.slice(1)
    if (Object.values(st.bots).some((b) => b.on && [b.n, b.n + "Bot"].map((x) => x.replace(/\s+/g, "")).includes(n))) return "bot"
  }
  const marked = markText(v, atKind, menu && [menu.start, menu.end])
  useLayoutEffect(() => { if (mirror.current && ta.current) mirror.current.scrollTop = ta.current.scrollTop })
  const mentionError = menu?.kind === "@" ? men.error : null
  const [floating, leaving] = useLinger(menu && (opts.length > 0 || !!mentionError) && { kind: menu.kind, opts, groups: menu.kind === "@" ? atGroups : [{ head, xs: opts }] })
  const refCapsules = itemRefs.length > 0 && (
    <div className="flex flex-wrap items-center gap-1.5" data-composer-refs>
      {itemRefs.map((r) => (
        <div
          key={r.id}
          className="inline-flex max-w-full items-center gap-1.5 rounded-md bg-[var(--aui-info-soft)] py-0.5 pl-2 pr-1 text-[12px] font-medium leading-4 text-[var(--aui-info)]"
          data-composer-ref={r.id}
        >
          <ItemNo id={r.id} className="shrink-0 font-mono text-[11px]" />
          {r.title && <span className="max-w-36 truncate">{r.title}</span>}
          <Select
            size="sm"
            aria-label={tr("core:composer.itemRefRole")}
            value={r.relation ?? "supplement"}
            disabled={inFlight.current || sending}
            data-ref-relation={r.id}
            listMinWidth={96}
            className="inline-flex shrink-0 [--h:20px] [--px:6px] [--fs:11px]"
            triggerClassName="h-5! w-auto! gap-1! rounded! bg-background/70! px-1.5! py-0! font-medium text-foreground! shadow-none!"
            onChange={(val) => {
              const relation: ItemRelationKind | undefined =
                val === "blocks" || val === "relates" || val === "from" ? val : undefined
              setItemRefs((prev) => prev.map((x) => (x.id === r.id ? { ...x, relation } : x)))
            }}
            options={[
              { value: "supplement", label: tr("core:composer.itemRefDefault") },
              { value: "blocks", label: tr("core:composer.itemRefBlocks") },
              { value: "relates", label: tr("core:composer.itemRefRelates") },
              { value: "from", label: tr("core:composer.itemRefFrom") },
            ]}
          />
          <button
            type="button"
            aria-label={tr("core:composer.itemRefRemove", { item: r.id })}
            disabled={inFlight.current || sending}
            data-ref-remove={r.id}
            onClick={() => setItemRefs((prev) => prev.filter((x) => x.id !== r.id))}
            className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-full text-current/75 hover:bg-background/50 hover:text-current"
          >
            <XIcon className="size-3" />
          </button>
        </div>
      ))}
    </div>
  )
  /* the keys, said once in the row and only while typing: while a turn runs what Enter does, else the # reference and
   * how to send (the chat says all its menus instead) */
  const hint = queues ? (steers ? <><Kbd>⏎</Kbd>{tr("core:composer.steer")}<Kbd>{ALT.glyph}⏎</Kbd>{tr("core:composer.queue")}</> : <><Kbd>Esc</Kbd>{tr("core:composer.stop")}</>)
    : chat ? <><Kbd>#</Kbd>{tr("core:composer.hintItem")}<Kbd>@</Kbd>Bot<Kbd>/</Kbd>{tr("core:composer.hintCommand")}</>
    : <><Kbd>#</Kbd>{tr("core:composer.hintItem")}<Kbd>⏎</Kbd>{tr("core:composer.hintSend")}</>
  const keysHelp = queues ? (steers ? tr("core:composer.keysSteer", { alt: ALT.name }) : tr("core:composer.keysQueue")) : tr("core:composer.keysSend")
  return (
    <div className="group/composer relative" data-dropzone
      onDragEnter={(e) => { if (isFileDrag(e)) { e.preventDefault(); setDrag((n) => n + 1) } }}
      onDragOver={(e) => { if (isFileDrag(e)) { e.preventDefault(); e.dataTransfer.dropEffect = "copy" } }}
      onDragLeave={(e) => { if (isFileDrag(e)) setDrag((n) => Math.max(0, n - 1)) }}
      onDrop={(e) => { if (isFileDrag(e)) { e.preventDefault(); setDrag(0); takeFiles(e.dataTransfer.files) } }}
      onKeyDown={(e) => { if (e.key === "Escape" && queues && !menu && !e.nativeEvent.isComposing && !e.defaultPrevented && (e.target as HTMLElement).closest("[data-composer]")) { e.preventDefault(); stop() } }}>
      {floating && (
        <div className="absolute inset-x-2 bottom-full z-30 mb-2 max-w-md origin-bottom-left overflow-hidden rounded-2xl bg-popover shadow-[var(--lift-hover)] anim-float" data-ref-menu={leaving ? undefined : floating.kind} data-leaving={leaving || undefined} aria-hidden={leaving || undefined}>
          {mentionError && <p role="alert" className="px-3 py-2 type-footnote text-destructive">{mentionError}</p>}
          {floating.opts.length > 0 && (
            <CommandMenu
              bare
              showSearch={false}
              showFooter={false}
              shouldFilter={false}
              preventFocus
              activeId={floating.opts[Math.min(sel, Math.max(0, floating.opts.length - 1))]?.id}
              onActiveIdChange={(id) => { const idx = floating.opts.findIndex((o) => o.id === id); if (idx >= 0) setSel(idx) }}
              groups={floating.groups.filter((g) => g.xs.length).map((g, k) => ({
                id: `g${k}`,
                label: "",
                header: <span className="inline-flex items-center gap-1.5">{g.head}</span>,
                commands: g.xs.map((o) => ({
                  id: o.id,
                  label: o.id,
                  content: <span className="flex min-w-0 flex-1 items-center gap-2.5">{o.label}</span>,
                  data: { "data-ref-opt": o.id },
                })),
              }))}
              onRun={(id) => { const o = floating.opts.find((x) => x.id === id); if (o) insert(o) }}
            />
          )}
        </div>
      )}
      <input ref={fileInput} type="file" multiple accept={ACCEPT} className="hidden" data-file-input onChange={(e) => { if (e.target.files?.length) takeFiles(e.target.files); e.target.value = "" }} />
      <ChatComposer className={className} testId={testId} drop={drag > 0} disabled={disabled} onFocusField={() => ta.current?.focus()}
        head={(queue || refCapsules || up.list.length > 0) ? <>{queue}{refCapsules}{up.list.length > 0 && <PendingList list={up.list} onRemove={(key) => { if (!inFlight.current) up.remove(key) }} />}</> : undefined}
        add={add} addLabel={tr("core:composer.add")} onAdd={onAdd} tools={left && <span className="contents max-sm:[&_[data-slot=tabs-list]]:h-7! max-sm:[&_[data-slot=tabs-trigger]]:px-2 max-sm:[&_[data-slot=tabs-trigger]]:type-footnote">{left}</span>}
        model={model} modelIcon={modelIcon}
        end={<>
          {/* once something is typed during a turn, the buttons themselves say what it can do */}
          {!(queues && has) && <span className={cn("mr-1 hidden items-center gap-1 whitespace-nowrap type-footnote text-tertiary opacity-0 transition-opacity duration-180 group-focus-within/composer:opacity-100", chat || queues ? "lg:inline-flex" : "xl:inline-flex")} aria-hidden data-composer-hint>{hint}</span>}
          {context && <RunContext value={context.value} title={context.title} />}
          <RunActions running={!!busy} has={has} canSend={canSend} sending={sending} stopping={stopping} steers={steers} onStop={onStop ? stop : undefined}
            onSend={() => void send()} onQueue={() => void send("queue")} onSteer={() => void send("steer")}
            labels={runLabels(tr, steers)} />
        </>}>
        <div ref={mirror} aria-hidden data-composer-marks className="ui-ccc__under [scrollbar-gutter:stable]">
          {marked.map(([t, k], n) => k ? <span key={n} data-mark={k} className={cn("rounded-md ring-2", MARK[k])}>{t}</span> : <Fragment key={n}>{t}</Fragment>)}{v.endsWith("\n") && "\u200b"}
        </div>
        <textarea ref={ta} autoFocus={autoFocus} disabled={disabled || sending} value={v} placeholder={drag > 0 ? tr("core:composer.dropFiles") : placeholder} rows={1}
          data-under aria-label={placeholder} aria-description={keysHelp} className="ui-ccc__message relative [scrollbar-gutter:stable]"
          onPaste={(e) => { if (e.clipboardData?.files?.length && takeFiles(e.clipboardData.files)) e.preventDefault() }}
          onChange={(e) => { if (chat && !v && e.target.value) cue("input"); else if (chat && v && !e.target.value && !isThinking()) cue("idle"); setV(e.target.value); track(e.target.value, e.target.selectionStart ?? e.target.value.length) }}
          onScroll={(e) => { if (mirror.current) mirror.current.scrollTop = e.currentTarget.scrollTop }}
          onKeyDown={(e) => {
            if (menu && opts.length) {
              if (e.key === "ArrowDown") { e.preventDefault(); setSel((x) => (Math.min(x, opts.length - 1) + 1) % opts.length); return }
              if (e.key === "ArrowUp") { e.preventDefault(); setSel((x) => (Math.min(x, opts.length - 1) - 1 + opts.length) % opts.length); return }
              if (e.key === "Enter" || e.key === "Tab") { e.preventDefault(); const picked = opts[activeSel] ?? opts[0]; if (picked) insert(picked); return }
              if (e.key === "Escape") { e.preventDefault(); setMenu(null); return }
            }
            const k = runKey(e)
            if (!k) return
            e.preventDefault()
            if (busy && !onStop) return
            void send(queues ? (k === "queue" || !steers ? "queue" : "steer") : undefined)
          }} />
      </ChatComposer>
    </div>
  )
}
