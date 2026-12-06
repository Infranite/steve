/* 邮件 (email.md §11): `#/mail`. Chips for 全部 / each mailbox, the five views (需要处理 · 收件箱 · 等对方 · 已发送 · 草稿)
 * and a search box over `GET /mail/threads`. The onboarding card handles an installation with no mailbox. */
import { useEffect, useMemo, useState } from "react"
import { MailIcon, PaperclipIcon, PlusIcon } from "lucide-react"
import { cn } from "cn"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { Page, Group, Segmented, Empty, ItemNo, StatusDot, go, replaceRoute, SearchField, ConnectPrompt } from "@/ui"
import { Select } from "@/view-shared"
import { tm } from "@/store"
import { partyActor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"
import { useHubQuery } from "@/data/use-hub-query"
import { mailApi, VIEWS, DRAFT_STATUS, type MailView, type ThreadBrief, type MailAccount } from "@/api/mail"
import { useT } from "@/i18n"

const query = () => new URLSearchParams(/\?(.*)$/.exec(location.hash)?.[1] ?? "")
const isView = (v: string | null): v is MailView => !!v && VIEWS.some(([x]) => x === v)
/** keep the view, mailbox and search in the address, so back from a thread lands on the same list */
const remember = (p: { view: MailView; account: string; q: string }) => {
  const s = new URLSearchParams(); if (p.view !== "needs_reply") s.set("view", p.view); if (p.account) s.set("account", p.account); if (p.q) s.set("q", p.q)
  const h = "#/mail" + (s.toString() ? "?" + s : ""); if (location.hash !== h) replaceRoute(h, { notify: false })
}

export function MailView() {
  const t = useT()
  const A = useHubQuery(["mail", "accounts"], () => mailApi.accounts(), { events: ["mail", "connection"] })
  if (A.loading) return <Page title={t("mail:shared.title")}><div className="flex justify-center py-16"><Spinner className="size-5 text-muted-foreground" /></div></Page>
  if (A.error || !A.data) return <Page title={t("mail:shared.title")}><Empty title={A.error?.message ?? ""} /></Page>
  if (!A.data.length) return <Onboarding />
  return <Threads accounts={A.data} />
}

/** no mailbox yet: the prototype's first-run card */
function Onboarding() {
  const t = useT()
  return (
    <Page title={t("mail:shared.title")} sub={t("mail:list.onboardingSub")} max={640}>
      <ConnectPrompt icon={<MailIcon />} title={t("mail:list.onboardingTitle")} sub={t("mail:list.onboardingBody")} data-mail-onboarding
        action={<Button onClick={() => go("#/settings/connections/mail")} data-mail-connect><PlusIcon />{t("mail:list.connect")}</Button>} />
    </Page>
  )
}

function Threads({ accounts }: { accounts: MailAccount[] }) {
  const tr = useT(), ALL = tr("mail:list.all")
  const q0 = query()
  const [view, setView] = useState<MailView>(isView(q0.get("view")) ? (q0.get("view") as MailView) : "needs_reply")
  const [account, setAccount] = useState(accounts.some((a) => a.connection_id === q0.get("account")) ? q0.get("account")! : "")
  const [q, setQ] = useState(q0.get("q") ?? ""), [qq, setQq] = useState(q)
  useEffect(() => { const h = setTimeout(() => setQq(q.trim()), 250); return () => clearTimeout(h) }, [q])
  useEffect(() => remember({ view, account, q: qq }), [view, account, qq])
  const T = useHubQuery(["mail", "threads", view, account, qq], () => mailApi.threads({ view, account: account || undefined, q: qq || undefined, limit: 100 }), { events: ["mail"] })
  const labels = useMemo(() => accounts.map((a) => a.address || a.connection_id), [accounts])
  const unread = accounts.reduce((n, a) => n + a.unread, 0)
  return (
    <Page title={tr("mail:shared.title")} sub={unread ? tr("mail:shared.unread", { count: unread }) : undefined} max={820}
      toolbar={<div className="flex w-full min-w-0 items-center gap-2 sm:w-auto sm:justify-end">
        {accounts.length > 1 && <Select testId="mail-account" value={account || "__all"} onChange={(v) => setAccount(v === "__all" ? "" : v)} options={[{ v: "__all", l: ALL }, ...accounts.map((a, n) => ({ v: a.connection_id, l: a.unread ? tr("mail:list.accountUnread", { name: labels[n], count: a.unread }) : labels[n] }))]} />}
        <SearchField size="sm" type="search" className="min-w-0 flex-1 sm:w-56 sm:flex-none" aria-label={tr("mail:list.searchAria")} placeholder={tr("mail:list.searchPlaceholder")} value={q} onChange={(e) => setQ(e.target.value)} data-mail-search /></div>}>
      <div className="-mx-1 mb-4 overflow-x-auto px-1"><Segmented value={view} onChange={setView} options={VIEWS} /></div>
      {T.loading ? <div className="flex justify-center py-16"><Spinner className="size-5 text-muted-foreground" /></div>
        : T.error || !T.data ? <Empty title={T.error?.message ?? ""} />
        : !T.data.length ? <Empty title={qq ? tr("mail:list.noMatch") : tr(`mail:list.empty.${view}`)} />
        : <div data-mail-list={view}><Group>{T.data.map((t) => <ThreadRow key={t.id} t={t} showAccount={accounts.length > 1 && !account} />)}</Group></div>}
    </Page>
  )
}

function ThreadRow({ t, showAccount }: { t: ThreadBrief; showAccount: boolean }) {
  const tr = useT()
  const name = t.from?.name || t.from?.addr || tr("mail:list.noSender")
  return (
    <button type="button" onClick={() => go("#/mail/t/" + t.id)} role="listitem" className="flex w-full items-start gap-3 rounded-lg px-2 py-3 text-left transition-colors hover:bg-accent" data-thread-row={t.id} data-unread={t.unread > 0 || undefined}>
      <ActorAvatar actor={partyActor({ id: t.from?.party_id ?? t.from?.addr, name, subtitle: t.from?.org ?? t.from?.addr })} size={32} className="mt-0.5" tooltip={false} />
      <span className="min-w-0 flex-1">
        <span className="flex min-w-0 items-baseline gap-1.5">
          <span className={cn("min-w-0 truncate type-body", t.unread > 0 && "font-semibold")}>{name}</span>
          {t.from?.org && <span className="shrink-0 truncate type-footnote text-muted-foreground">{t.from.org}</span>}
          {t.count > 1 && <span className="shrink-0 type-footnote tabular-nums text-muted-foreground">{t.count}</span>}
          <span className="flex-1" />
          {t.has_attachments && <PaperclipIcon className="size-3.5 shrink-0 text-muted-foreground" aria-label={tr("mail:shared.hasAttachments")} />}
          <span className="shrink-0 type-footnote tabular-nums text-muted-foreground">{tm(t.last_at)}</span>
        </span>
        <span className={cn("mt-0.5 block truncate type-callout", t.unread > 0 ? "font-medium text-foreground" : "text-foreground/85")}>{t.unread > 0 && <span className="mr-1.5 inline-block size-2 rounded-full bg-blue align-middle" aria-label={tr("mail:list.unread")} />}{t.subject || tr("mail:shared.noSubject")}</span>
        <span className="block truncate type-callout text-muted-foreground">{t.snippet}</span>
        {(t.signal || t.item_id || t.draft || showAccount) && <span className="mt-1.5 flex flex-wrap items-center gap-x-2 gap-y-1 type-footnote text-muted-foreground">
          {/* a draft waiting for you is the next step, so it comes first; the signal says why the mail is here */}
          {t.draft && <span className={cn("inline-flex items-center gap-1.5", t.draft.status === "pending" && "font-medium text-foreground")} data-thread-draft-status={t.draft.status}><StatusDot s={DRAFT_STATUS[t.draft.status]?.[1] ?? "idle"} />{tr("mail:list.draftStatus", { status: DRAFT_STATUS[t.draft.status]?.[0] ?? t.draft.status })}</span>}
          {t.signal && <span className="inline-flex items-center gap-1.5" data-thread-signal>{!t.draft && <StatusDot s={/等你|需要/.test(t.signal.outcome_label) ? "wait" : "idle"} />}{t.signal.outcome_label}</span>}
          {t.item_id && <ItemNo id={t.item_id} />}
          {showAccount && <span className="truncate">{t.connection.address}</span>}
        </span>}
      </span>
    </button>
  )
}
