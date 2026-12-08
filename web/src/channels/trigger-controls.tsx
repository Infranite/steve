/* Shared personal-trigger controls reused by Channel Account (#/channels/acc/:id) and Connection Detail
 * (#/settings/connections/connections/:id). Preserves unsaved input when a save fails and keeps validation unified. */
import { useState } from "react"
import { BanIcon, XIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { cn } from "cn"
import { useT } from "@/i18n"
import { toast } from "@/store"
import { Row, Segmented } from "@/ui"
import { SpaceAvatar, kindLine } from "@/channels/space-bits"
import {
  attentionOf,
  isDm,
  spaceTitle,
  TRIGGER_ALL_DMS,
  TRIGGER_EVERYWHERE,
  type Space,
  type Trigger,
} from "@/api/channels"
import {
  MAX_IGNORE_PREFIX_LEN,
  MAX_IGNORE_PREFIXES,
  MAX_TRIGGER_WORDS,
  prepareTriggerWordAdd,
  TRIGGER_SCOPE_PREVIEW_MAX,
  triggerScopeKind,
  triggerWhoKind,
} from "@/channels/trigger-model"

export type TriggerScope = "all" | "dms" | "some"

/** Chips + input for editing personal command trigger prefixes (`/bot`, `/ai`, ...).
 * Awaits `onSave` and clears the input only when persistence succeeds. */
export function TriggerWordsEditor({
  words,
  busy,
  onSave,
  showAddButton = false,
}: {
  words: string[]
  busy: boolean
  onSave: (patch: Partial<Trigger>) => Promise<boolean>
  showAddButton?: boolean
}) {
  const t = useT()
  const [word, setWord] = useState("")

  const add = async () => {
    const res = prepareTriggerWordAdd(word, words)
    if (!res.ok) {
      if (res.reason === "invalid") toast(t("channels:trigger.invalid"))
      if (res.reason !== "invalid") setWord("")
      return
    }
    const ok = await onSave({ words: [...words, res.word] })
    if (ok) setWord("")
  }

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5 sm:justify-end">
      {words.map((w) => (
        <span
          key={w}
          className="inline-flex h-7 items-center gap-1 rounded-full bg-muted pl-2.5 pr-1 type-footnote font-mono"
          data-trigger-word-chip={w}
        >
          <span>{w}</span>
          <button
            type="button"
            aria-label={t("channels:trigger.removeWord", { word: w })}
            disabled={busy}
            onClick={() => void onSave({ words: words.filter((x) => x !== w) })}
            className="flex size-4 items-center justify-center rounded-full hover:bg-background"
            data-trigger-word-remove={w}
          >
            <XIcon className="size-3" />
          </button>
        </span>
      ))}
      <form
        className="inline-flex items-center gap-1"
        onSubmit={(e) => {
          e.preventDefault()
          void add()
        }}
      >
        <Input
          aria-label={t("channels:trigger.addAria")}
          className="h-7 w-24 rounded-full font-mono md:type-footnote"
          placeholder={t("channels:trigger.addPlaceholder")}
          value={word}
          disabled={busy || words.length >= MAX_TRIGGER_WORDS}
          onChange={(e) => setWord(e.target.value)}
          data-trigger-word=""
          data-trigger-word-input=""
        />
        {showAddButton && (
          <Button
            type="submit"
            size="xs"
            variant="outline"
            disabled={busy || !word.trim() || words.length >= MAX_TRIGGER_WORDS}
            data-trigger-word-add
          >
            {t("channels:trigger.addPrefix")}
          </Button>
        )}
      </form>
    </div>
  )
}

/** Advanced trigger controls: scope (all / DMs / specific chats), who can trigger, reply mode,
 * ignore prefixes, and `[AI]` mark. Set `verbose` for the full explanatory copy on Channel Account. */
export function TriggerAdvancedControls({
  trigger,
  spaces,
  busy,
  onSave,
  verbose = false,
}: {
  trigger: Trigger
  spaces: Space[]
  busy: boolean
  onSave: (patch: Partial<Trigger>) => Promise<boolean>
  verbose?: boolean
}) {
  const t = useT()
  const [prefix, setPrefix] = useState("")
  const [picking, setPicking] = useState(false)
  const [some, setSome] = useState(false)

  const scope: TriggerScope = some ? "some" : triggerScopeKind(trigger.where, TRIGGER_EVERYWHERE, TRIGGER_ALL_DMS)
  const chosen = trigger.where.filter((x) => x !== TRIGGER_ALL_DMS && x !== TRIGGER_EVERYWHERE)
  const byId = new Map(spaces.map((x) => [x.id, x]))
  const blocked = spaces.filter((x) => attentionOf(x) === "blocked")
  const blockedHere = scope === "all" ? blocked : scope === "dms" ? blocked.filter(isDm) : blocked.filter((x) => chosen.includes(x.id))
  const word0 = trigger.words[0] ?? "/bot"
  const whoKind = triggerWhoKind(trigger.who)
  const ignorePrefixes = trigger.ignore_prefixes ?? []

  const setScope = (next: TriggerScope) => {
    if (next === "some") {
      setSome(true)
      if (!chosen.length) setPicking(true)
      return
    }
    setSome(false)
    void onSave({ where: [next === "all" ? TRIGGER_EVERYWHERE : TRIGGER_ALL_DMS] })
  }

  return (
    <>
      <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5" data-trigger-scope={scope}>
        <div className="type-body">{t("channels:trigger.where")}</div>
        <Segmented
          full
          className="w-full"
          size="sm"
          value={scope}
          onChange={setScope}
          options={[
            ["all", t("channels:trigger.scopeAll")],
            ["dms", t("channels:trigger.scopeDms")],
            ["some", t("channels:trigger.scopeSome")],
          ] as const}
        />
        {scope === "some" && (
          <div className="flex min-w-0 flex-wrap items-center gap-1" data-trigger-chosen>
            {chosen.slice(0, TRIGGER_SCOPE_PREVIEW_MAX).map((id) => {
              const sp = byId.get(id)
              const label = sp ? spaceTitle(sp) : t("channels:trigger.goneSpace")
              return (
                <span
                  key={id}
                  className="inline-flex h-6 min-w-0 max-w-[12rem] items-center gap-1 rounded-full bg-primary/10 pl-2.5 pr-1 type-footnote font-medium text-primary"
                  title={label}
                  data-trigger-where={label}
                >
                  <span className="truncate">{label}</span>
                  <button
                    type="button"
                    aria-label={t("channels:trigger.removeWhere", { name: label })}
                    disabled={busy}
                    onClick={() => {
                      const rest = chosen.filter((y) => y !== id)
                      void onSave({ where: rest.length ? rest : [TRIGGER_EVERYWHERE] })
                      if (!rest.length) setSome(false)
                    }}
                    className="flex size-4 shrink-0 items-center justify-center rounded-full hover:bg-primary/15"
                  >
                    <XIcon className="size-3" />
                  </button>
                </span>
              )
            })}
            {chosen.length > TRIGGER_SCOPE_PREVIEW_MAX && (
              <button
                type="button"
                onClick={() => setPicking(true)}
                className="h-6 rounded-full bg-muted px-2.5 type-footnote tabular-nums text-muted-foreground hover:text-foreground"
                data-trigger-more
              >
                +{chosen.length - TRIGGER_SCOPE_PREVIEW_MAX}
              </button>
            )}
            <button
              type="button"
              onClick={() => setPicking(true)}
              className="h-6 rounded-full border border-dashed px-2.5 type-footnote text-muted-foreground hover:border-solid hover:text-foreground"
              data-trigger-pick
            >
              {t(chosen.length ? "channels:trigger.change" : "channels:trigger.pick")}
            </button>
            {verbose && !chosen.length && (
              <span className="type-footnote text-muted-foreground">{t("channels:trigger.notPicked")}</span>
            )}
          </div>
        )}
        {verbose && (
          <div className="type-footnote text-muted-foreground">
            {scope === "all" ? t("channels:trigger.hintAll", { word: word0 }) : t(scope === "dms" ? "channels:trigger.hintDms" : "channels:trigger.hintSome")}
          </div>
        )}
        {blockedHere.length > 0 && (
          <div className="flex items-start gap-1.5 rounded-lg bg-attention/10 px-3 py-2 type-footnote" data-trigger-blocked>
            <BanIcon className="mt-px size-3.5 shrink-0 text-attention" aria-hidden />
            <span className="min-w-0">
              {blockedHere.length === 1
                ? t("channels:trigger.blockedOne", { n: 1, name: spaceTitle(blockedHere[0]), word: word0 })
                : t("channels:trigger.blockedMany", { count: blockedHere.length, word: word0 })}
            </span>
          </div>
        )}
      </div>

      <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5" data-trigger-who={whoKind}>
        <div className="type-body">{t("channels:trigger.who")}</div>
        <Segmented
          full
          className="w-full"
          size="sm"
          value={whoKind}
          onChange={(next) => {
            if (next !== "some") {
              void onSave({ who: [next === "anyone" ? "*" : "me"] })
            }
          }}
          options={[
            ["me", t("channels:trigger.whoMe")],
            ["anyone", t("channels:trigger.whoAnyone")],
            ...(whoKind === "some" ? [["some", t("channels:trigger.whoSome", { count: trigger.who.filter((x) => x !== "me").length })] as const] : []),
          ] as any}
        />
        {verbose && (
          <div className="type-footnote text-muted-foreground">
            {t(whoKind === "me" ? "channels:trigger.whoHintMe" : "channels:trigger.whoHintOthers")}
          </div>
        )}
      </div>

      <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5" data-trigger-reply={trigger.reply ?? "thread"}>
        <div className="type-body">{t("channels:trigger.reply")}</div>
        <Segmented
          full
          className="w-full"
          size="sm"
          value={trigger.reply ?? "thread"}
          onChange={(next) => void onSave({ reply: next })}
          options={[
            ["thread", t("channels:trigger.replyThread")],
            ["quote", t("channels:trigger.replyQuote")],
            ["message", t("channels:trigger.replyMessage")],
          ] as const}
        />
        {verbose && (
          <div className="type-footnote text-muted-foreground">{t("channels:trigger.replyHint")}</div>
        )}
      </div>

      <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5" data-trigger-ignore>
        <div className="type-body">{t("channels:trigger.ignorePrefixes")}</div>
        {verbose && (
          <div className="type-footnote text-muted-foreground">{t("channels:trigger.ignoreHint")}</div>
        )}
        {ignorePrefixes.length > 0 && (
          <div className="flex flex-wrap gap-1">
            {ignorePrefixes.map((p) => (
              <span key={p} className="inline-flex min-w-0 max-w-full items-center gap-1 rounded-full bg-muted px-2 py-1 type-footnote">
                <span className="break-all font-mono">{p}</span>
                <button
                  type="button"
                  aria-label={t("channels:trigger.removePrefix", { prefix: p })}
                  disabled={busy}
                  onClick={() => void onSave({ ignore_prefixes: ignorePrefixes.filter((x) => x !== p) })}
                >
                  <XIcon className="size-3" />
                </button>
              </span>
            ))}
          </div>
        )}
        <form
          className="flex min-w-0 gap-2"
          onSubmit={(e) => {
            e.preventDefault()
            const trimmed = prefix.trim()
            if (!trimmed || ignorePrefixes.includes(trimmed) || ignorePrefixes.length >= MAX_IGNORE_PREFIXES) return
            void onSave({ ignore_prefixes: [...ignorePrefixes, trimmed] }).then((ok) => {
              if (ok) setPrefix("")
            })
          }}
        >
          <Input
            className="min-w-0 flex-1"
            aria-label={t("channels:trigger.ignorePrefixes")}
            value={prefix}
            maxLength={MAX_IGNORE_PREFIX_LEN}
            disabled={busy}
            onChange={(e) => setPrefix(e.target.value)}
            data-trigger-prefix
          />
          <Button
            type="submit"
            size="sm"
            variant="outline"
            disabled={busy || !prefix.trim() || ignorePrefixes.length >= MAX_IGNORE_PREFIXES || ignorePrefixes.includes(prefix.trim())}
            data-trigger-prefix-add
          >
            {t("channels:trigger.addPrefix")}
          </Button>
        </form>
      </div>

      <Row title={t("channels:trigger.mark")} sub={verbose ? t("channels:trigger.markSub") : undefined}>
        <Switch
          aria-label={t("channels:trigger.markAria")}
          checked={trigger.mark}
          disabled={busy}
          onCheckedChange={(on) => void onSave({ mark: on })}
          data-trigger-mark
        />
      </Row>

      {picking && (
        <ScopePicker
          spaces={spaces}
          chosen={chosen}
          onClose={() => setPicking(false)}
          onSave={async (ids) => {
            const ok = await onSave({ where: ids.length ? ids : [TRIGGER_EVERYWHERE] })
            if (ok) {
              setPicking(false)
              setSome(ids.length > 0)
            }
          }}
          busy={busy}
        />
      )}
    </>
  )
}

/** The full list of spaces for choosing specific chats; blocked ones cannot be chosen (屏蔽 wins over trigger words). */
export function ScopePicker({
  spaces,
  chosen,
  onClose,
  onSave,
  busy,
}: {
  spaces: Space[]
  chosen: string[]
  onClose: () => void
  onSave: (ids: string[]) => void
  busy: boolean
}) {
  const t = useT()
  const [q, setQ] = useState("")
  const [sel, setSel] = useState<string[]>(chosen)
  const groups = spaces.filter((x) => !isDm(x) && x.status === "active")
  const shown = groups.filter((x) => !q.trim() || spaceTitle(x).toLowerCase().includes(q.trim().toLowerCase()))
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="flex max-h-[80vh] flex-col gap-3 rounded-2xl sm:max-w-[460px]" data-scope-picker>
        <DialogHeader>
          <DialogTitle>{t("channels:scope.title")}</DialogTitle>
          <DialogDescription>{t("channels:scope.desc")}</DialogDescription>
        </DialogHeader>
        <Input autoFocus placeholder={t("channels:scope.search")} value={q} onChange={(e) => setQ(e.target.value)} aria-label={t("channels:scope.search")} data-scope-search />
        <div className="-mx-2 min-h-0 flex-1 overflow-y-auto" role="list">
          {shown.length ? shown.map((x) => {
            const off = attentionOf(x) === "blocked", on = sel.includes(x.id), name = spaceTitle(x)
            return (
              <label key={x.id} className={cn("flex min-w-0 cursor-pointer items-center gap-2.5 rounded-lg px-2 py-2 hover:bg-accent", off && "cursor-not-allowed opacity-50")} role="listitem" title={name} data-scope-option={name}>
                <Checkbox checked={on} disabled={off} onCheckedChange={(v) => setSel(v ? [...sel, x.id] : sel.filter((y) => y !== x.id))} aria-label={name} />
                <SpaceAvatar s={x} size={24} />
                <span className="min-w-0 flex-1">
                  <span className="block truncate type-body">{name}</span>
                  <span className="block truncate type-footnote text-muted-foreground">{off ? t("channels:scope.blocked") : kindLine(x)}</span>
                </span>
              </label>
            )
          }) : <div className="px-2 py-6 text-center type-callout text-muted-foreground">{t("channels:scope.noMatch")}</div>}
        </div>
        <DialogFooter>
          <Button variant="ghost" onClick={onClose}>{t("common:action.cancel")}</Button>
          <Button disabled={busy} onClick={() => onSave(sel)} data-scope-save>
            {sel.length ? t("channels:scope.choose", { count: sel.length }) : t("channels:scope.reset")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
