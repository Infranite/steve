/* 名下 on a person's page (ownership.md §4): their own accounts by provider, and what they are the 负责人 of —
 * bots, mailboxes, devices, connections, personas — with add / remove; plus 没有负责人 for the contacts
 * overview. Hidden on a Hub without these routes. */
import { useState } from "react"
import { cn } from "cn"
import { AtSignIcon, BotIcon, ChevronRightIcon, PlugIcon, PlusIcon, ServerIcon, UsersIcon, VenetianMaskIcon, XIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { CommandMenu } from "@/components/affect/command-menu-clean"
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover"
import { api } from "@/api"
import { go, Group, Panel, Row, SectionLabel, Meta } from "@/ui"
import { ownership, objectHref, type Holding, type ObjectInfo, type ObjectType } from "@/api/ownership"
import { useHubQuery } from "@/data/use-hub-query"
import { Loading, Section, act, joinList, label } from "@/people/common"
import { useT } from "@/i18n"
import { OwnerChip, changedToast } from "@/people/owner-chip"
import { looksLikeOpaqueHandle, matchesRawHandle } from "@/people/identities"

const ICON: Record<ObjectType, typeof BotIcon> = { bot: BotIcon, party: BotIcon, device: ServerIcon, persona: VenetianMaskIcon, connection: PlugIcon, account: AtSignIcon, space: UsersIcon }
const clip = (s: string, n = 24) => (s.length > n ? s.slice(0, n) + "…" : s)
export const ObjIcon = ({ t }: { t: ObjectType }) => { const I = ICON[t] ?? BotIcon; return <span className="flex size-8 shrink-0 items-center justify-center rounded-lg bg-muted text-muted-foreground"><I className="size-4" strokeWidth={1.5} aria-hidden /></span> }

export function HoldingsSection({ person, name, isMe, isBot }: { person: string; name: string; isMe: boolean; isBot: boolean }) {
  const L = useHubQuery(["ownership", "holdings", person], () => ownership.holdings(person), {
    events: ["steward", "account_config", "party"],
    filter: (e) => e.type === "steward" || e.type === "account_config" || (e.type === "party" && e.id === person),
  })
  if (L.error) return null
  const t = useT()
  const h = L.data
  const nAcc = h?.accounts.reduce((n, g) => n + g.accounts.length, 0) ?? 0
  return (
    <Section label={t("people:holdings.title")} right={!isBot ? <AddHolding person={person} name={name} isMe={isMe} /> : undefined}>
      {!h ? <Loading /> : <div className="flex flex-col gap-4" data-holdings>
        {isBot && <Group><Row title={t("people:shared.owner")} sub={t("people:holdings.botOwnerSub")}><OwnerChip objectType="party" objectId={person} bare /></Row></Group>}
        <div>
          <SectionLabel>{t("people:holdings.accounts", { n: nAcc })}</SectionLabel>
          {nAcc ? <Group>{h.accounts.flatMap((g) => g.accounts.map((a) => {
            const opaque = a.opaque ?? looksLikeOpaqueHandle(a.handle)
            const candidate = typeof a.label === "string" ? a.label : a.name
            const primary = opaque
              ? (candidate && !matchesRawHandle(candidate, [a.handle])
                  ? candidate
                  : t("people:identity.unnamed", { system: g.system }))
              : a.handle
            return (
              <Row key={a.id} title={<span className={opaque ? "truncate type-callout" : "font-mono type-callout"}>{primary}</span>}
                sub={<Meta inline><span>{g.system}</span><span>{a.kind_label}</span>{!opaque && a.name && a.name !== a.handle && <span>{a.name}</span>}</Meta>}
                onClick={() => go("#/settings/connections/accounts/" + a.id)} data-holding-acct={a.id}><ChevronRightIcon className="size-4 text-tertiary" /></Row>
            )
          }))}</Group>
            : <div className="py-1 type-callout text-muted-foreground">{t("people:holdings.noAccounts")}</div>}
        </div>
        {!isBot && <div>
          <SectionLabel>{t("people:holdings.responsible", { n: h.responsible.length })}</SectionLabel>
          {h.responsible.length ? <Group>{h.responsible.map((x) => <HoldingRow key={x.object.object_type + x.object.object_id + x.role} x={x} person={person} />)}</Group>
            : <div className="py-1 type-callout text-muted-foreground">{t("people:holdings.noResponsible")}</div>}
        </div>}
        <div className="type-footnote text-muted-foreground">{isBot ? t("people:holdings.botNote") : isMe ? t("people:holdings.noteMe") : t("people:holdings.noteOther", { name })}</div>
      </div>}
    </Section>
  )
}

/** 负责的 on a person's page: the bots, devices, connections and identities they answer for, as one plain list;
 *  nothing at all, and the section is not there (their accounts are the page's 关联账号) */
export function ResponsibleSection({ person, name, isMe }: { person: string; name: string; isMe: boolean }) {
  const t = useT()
  const L = useHubQuery(["ownership", "holdings", person], () => ownership.holdings(person), {
    events: ["steward", "account_config", "party"],
    filter: (e) => e.type === "steward" || e.type === "account_config" || (e.type === "party" && e.id === person),
  })
  const xs = L.data?.responsible ?? []
  if (L.error || !xs.length) return null
  return (
    <Section label={t("people:holdings.responsible", { n: xs.length })} right={<AddHolding person={person} name={name} isMe={isMe} />} data-holdings>
      <Panel>{xs.map((x) => <HoldingRow key={x.object.object_type + x.object.object_id + x.role} x={x} person={person} plain />)}</Panel>
    </Section>
  )
}

/** `plain` (负责的 on a person's page): one line under the name – the kind and what it is – and the role and how it was
 *  learned only when they say something (not the usual 负责人 / 默认); removing it shows on hover */
function HoldingRow({ x, person, plain }: { x: Holding; person: string; plain?: boolean }) {
  const t = useT()
  const href = objectHref(x.object), o = x.object
  const remove = async () => changedToast(await act(ownership.remove(o.object_type, o.object_id, { person_id: person, role: x.role })), t("people:holdings.released", { name: o.name }))
  const others = x.others.filter((s) => s.role === "owner" && s.status === "confirmed").map((s) => s.person_name)
  const sub = plain
    ? <span className="block truncate">{[o.type_label, x.role !== "owner" && x.role_label, x.source !== "seed" && x.source !== "manual" && label("source", x.source), others.length > 0 && t("people:holdings.alsoOwners", { names: joinList(others) }), o.detail].filter(Boolean).join(" · ")}</span>
    : <><Meta inline><span>{o.type_label}</span><span>{x.role_label}</span><span>{label("source", x.source)}</span>{others.length > 0 && <span>{t("people:holdings.alsoOwners", { names: joinList(others) })}</span>}</Meta>{o.detail && <span className="block truncate">{clip(o.detail)}</span>}</>
  return (
    <Row icon={<ObjIcon t={o.object_type} />} onClick={href ? () => go(href) : undefined} controls data-holding={o.name} className={plain ? "group/hold" : undefined}
      title={<span className="inline-flex items-center gap-1.5">{o.name}{x.status !== "confirmed" && <Badge variant="secondary" className="bg-attention/12 text-attention">{t("people:shared.pending")}</Badge>}</span>}
      sub={sub}>
      {x.status !== "confirmed" && x.decision_id && <span className="flex gap-1" onClick={(e) => e.stopPropagation()}>
        <Button size="xs" variant="outline" onClick={() => void act(api.decide(x.decision_id!, "yes"), t("people:holdings.confirmed"))} data-holding-yes>{t("common:action.confirm")}</Button>
        <Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => void act(api.decide(x.decision_id!, "no"), t("people:holdings.ignored"))}>{t("people:shared.wrong")}</Button></span>}
      {x.status === "confirmed" && <Button variant="ghost" size="icon-xs" aria-label={t("people:holdings.releaseAria", { name: o.name })} className={cn("text-muted-foreground", plain && "transition-opacity duration-120 [@media(hover:hover)]:opacity-0 [@media(hover:hover)]:group-hover/hold:opacity-100 [@media(hover:hover)]:group-focus-within/hold:opacity-100")} onClick={(e) => { e.stopPropagation(); void remove() }} data-holding-remove={o.name}><XIcon /></Button>}
    </Row>
  )
}

/** 添加: pick one of the objects nobody is responsible for */
function AddHolding({ person, name, isMe }: { person: string; name: string; isMe: boolean }) {
  const t = useT()
  const [open, setOpen] = useState(false), [xs, setXs] = useState<ObjectInfo[] | null>(null)
  const load = () => { setXs(null); ownership.unowned().then(setXs, () => setXs([])) }
  const pick = async (o: ObjectInfo) => { setOpen(false); changedToast(await act(ownership.set(o.object_type, o.object_id, person)), isMe ? t("people:holdings.takenMe", { name: o.name }) : t("people:holdings.takenOther", { who: name, name: o.name })) }
  return (
    <Popover open={open} onOpenChange={(v) => { setOpen(v); if (v) load() }}>
      <PopoverTrigger render={<Button size="xs" variant="ghost" className="text-muted-foreground" data-add-holding />}><PlusIcon />{t("common:action.add")}</PopoverTrigger>
      <PopoverContent align="end" className="w-[min(320px,calc(100vw-24px))] gap-0 rounded-2xl p-0" data-add-holding-menu>
        <div className="border-b px-3 py-2 type-footnote text-muted-foreground">{t("people:holdings.unownedHead")}</div>
        <CommandMenu
          bare
          showSearch={false}
          showFooter={false}
          shouldFilter={false}
          onClose={() => setOpen(false)}
          labels={{ empty: xs ? t("people:holdings.allOwned") : t("people:shared.loading") }}
          groups={xs && xs.length > 0 ? [{
            id: "unowned",
            label: "",
            commands: xs.map((o) => ({
              id: `${o.object_type}:${o.object_id}`,
              label: o.name,
              trailing: <span className="type-footnote text-muted-foreground">{o.type_label}</span>,
              data: { "data-add-holding-opt": o.name },
            })),
          }] : []}
          onRun={(id) => {
            const o = xs?.find((x) => `${x.object_type}:${x.object_id}` === id)
            if (o) void pick(o)
          }}
        />
      </PopoverContent>
    </Popover>
  )
}

/** 没有负责人 (the contacts overview): what nobody is responsible for yet, each with its chip */
export function UnownedSection() {
  const t = useT()
  const L = useHubQuery(["ownership", "unowned"], () => ownership.unowned(), {
    events: ["steward", "account_config", "bot", "persona", "connection"],
  })
  if (L.error || !L.data || !L.data.length) return null
  return (
    <section className="mt-8" data-unowned><Section label={t("people:holdings.unowned", { n: L.data.length })}>
      <Group>{L.data.map((o) => { const href = objectHref(o); return (
        <Row key={o.object_type + o.object_id} icon={<ObjIcon t={o.object_type} />} className="[&>[data-slot=item-actions]]:self-start"
          title={<span className="inline-flex flex-wrap items-baseline gap-x-1.5">{o.name}<span className="type-footnote text-muted-foreground">{o.type_label}</span></span>} sub={o.detail ? clip(o.detail) : undefined} onClick={href ? () => go(href) : undefined} controls data-unowned-row={o.name}>
          <OwnerChip objectType={o.object_type} objectId={o.object_id} bare /></Row>) })}</Group>
      <div className="mt-3 type-footnote text-muted-foreground">{t("people:holdings.unownedNote")}</div>
    </Section></section>
  )
}
