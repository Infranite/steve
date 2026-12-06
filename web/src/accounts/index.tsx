/* 账号 (accounts-vault.md §8, prototype people.tsx AccountsView / AccountDetail): your and your company's accounts, grouped
 * by system; connections to Steve with their health, capabilities, re-authorization, pause and disconnect. */
import { useEffect, useMemo, useRef, useState } from "react"
import { PlugIcon, CloudIcon, CodeIcon, CalendarIcon, CreditCardIcon, GitPullRequestIcon, LockIcon, MailIcon, MessageSquareIcon, PhoneIcon, PlusIcon, RefreshCwIcon, KeyRoundIcon, WebhookIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Spinner } from "@/components/ui/spinner"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog"
import { go, Page, Row, Meta, Empty, StatusDot, Panel, Section, Note, Blank, Notice, Pill, Tile, Chevron, Loading as Spin } from "@/ui"
import { SettingsFrame } from "@/settings-shell"
import { ActorAvatar } from "@/components/actor-avatar"
import { partyActor, resolveActor, type Actor } from "@/actor"
import { Select } from "@/view-shared"
import { st, tm, toast } from "@/store"
import { accountsApi, capLabel, kindLabel, KIND_LABEL, CONN_STATUS, connStatusOf, type RAccount, type RAdapter, type RConnection, type RMatchRule, type RUsage } from "@/api/accounts"
import { useBusy, report } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { NewAccountDialog, ConnectDialog, CredentialDialog } from "@/accounts/dialogs"
import { NewVaultDialog } from "@/vault/new-item"
import { MailSettingsSections, useMailSettings } from "@/mail/settings"; import { MAIL_ADAPTERS } from "@/api/mail"
import { IntegrationRow, IntegrationSection, IntegrationSettings } from "@/components/affect/integration-settings-clean"
import { hasExternalWritePolicy, ServiceWritePolicy } from "@/accounts/write-policy"
import { useT } from "@/i18n"
import { num } from "@/i18n/format"
import { accountRowDisplay, matchesRawHandle } from "@/people/identities"
import { UpstreamPreDisconnectSection } from "@/integrations/disconnect"
import { summarizeDisconnectToast } from "@/integrations/disconnect-upstream"
import { toggleSingleCap } from "@/integrations/connections-model"

const SYS_I: Record<string, any> = { comm: MailIcon, code: CodeIcon, cloud: CloudIcon, finance: CreditCardIcon, calendar: CalendarIcon }
const iconOf = (a: { system: { id: string; kind: string } }) => a.system.id === "phone" ? PhoneIcon : /feishu|slack/.test(a.system.id) ? MessageSquareIcon : SYS_I[a.system.kind] ?? KeyRoundIcon
const Loading = ({ title, back, embedded }: { title: string; back?: [string, string]; embedded?: boolean }) =>
  embedded ? <SettingsFrame title={title} back={back} wide paneId="connections"><Spin /></SettingsFrame> : <Page title={title} back={back}><Spin /></Page>
const Failed = ({ title, err, back, embedded }: { title: string; err: string; back?: [string, string]; embedded?: boolean }) =>
  embedded ? <SettingsFrame title={title} back={back} wide paneId="connections"><Empty title={err} /></SettingsFrame> : <Page title={title} back={back}><Empty title={err} /></Page>

const ACCOUNTS_PREVIEW_LIMIT = 5

function accountPartyActor(p: { id: string; name: string; type: string; isMe: boolean }): Actor {
  if (p.isMe) {
    return resolveActor("me", { me: st.me, members: st.members, bots: st.bots, fallbackName: p.name })
  }
  const resolved = resolveActor(p.id, { me: st.me, members: st.members, bots: st.bots, fallbackName: p.name })
  if (resolved.kind !== "system") return resolved
  const type = p.type === "org" || p.type === "team" ? p.type : "contact"
  return partyActor({ id: p.id, name: p.name, type, isMe: false })
}

/** Accounts overview + recognition rules embedded at the bottom of 设置 · 工作空间 · 连接与账号 (settings-conn-1512-full.png). */
export function AccountsSummarySection() {
  const t = useT()
  const L = useHubQuery(["accounts", "list"], async () => {
    const [mine, company, rules, systems] = await Promise.all([
      accountsApi.accounts({ scope: "mine" }),
      accountsApi.accounts({ scope: "company" }),
      accountsApi.rules(),
      accountsApi.systems(),
    ])
    const adapters = await accountsApi.adapters().catch(() => [] as RAdapter[])
    return { mine, company, rules, systems, adapters }
  }, { events: ["account_config", "connection"], refetchOnVisible: true })
  const [dlg, setDlg] = useState<{ k: "new" } | { k: "connect"; a: RAdapter } | null>(null)
  if (L.loading && !L.data) return null
  if (L.error || !L.data || !Array.isArray(L.data.mine) || !Array.isArray(L.data.company)) {
    return (
      <div className="flex items-center justify-between gap-2 rounded-lg border border-border/60 px-3 py-2 type-footnote text-muted-foreground" role="status" data-accounts-embed-error>
        <span>{L.error?.message || t("manage:connections.embedLoadFailed")}</span>
        <Button size="xs" variant="ghost" onClick={() => void L.reload()}>{t("common:action.retry")}</Button>
      </div>
    )
  }
  const { mine, company, rules, systems, adapters } = L.data
  const seen = new Set<string>()
  const combined: RAccount[] = []
  for (const a of [...mine, ...company]) {
    if (seen.has(a.id)) continue
    seen.add(a.id)
    combined.push(a)
  }
  const byParty = new Map<string, { id: string; name: string; type: string; isMe: boolean; accounts: RAccount[] }>()
  for (const a of combined) {
    const entry = byParty.get(a.party.id) ?? { id: a.party.id, name: a.party.name, type: a.party.type, isMe: a.party.is_me, accounts: [] }
    entry.accounts.push(a)
    byParty.set(a.party.id, entry)
  }
  const peopleRows = [...byParty.values()].sort((a, b) => Number(b.isMe) - Number(a.isMe))
  const plainCount = combined.filter((a) => !a.connection).length
  const offer = adapters.filter((a) => a.auth === "oauth" || a.auth === "credential")
  return (
    <div className="flex flex-col gap-8" data-accounts-embed>
      {dlg?.k === "new" && <NewAccountDialog systems={systems} onClose={() => setDlg(null)} onDone={(id) => { setDlg(null); go("#/settings/connections/accounts/" + id) }} />}
      {dlg?.k === "connect" && <ConnectDialog adapter={dlg.a} onClose={() => setDlg(null)} />}
      <Section
        label={t("manage:connections.accountsSection", { n: num(combined.length) })}
        note={t("manage:connections.accountsNote")}
        right={
          <DropdownMenu>
            <DropdownMenuTrigger render={<Button size="xs" variant="ghost" className="text-muted-foreground hover:text-foreground" data-add-account-menu />}><PlusIcon className="size-3.5" />{t("accounts:page.addAccount")}</DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="min-w-56">
              {offer.map((a) => <DropdownMenuItem key={a.id} onClick={() => setDlg({ k: "connect", a })} data-add-adapter={a.id}>{a.name}</DropdownMenuItem>)}
              {offer.length > 0 && <DropdownMenuSeparator />}
              <DropdownMenuItem onClick={() => setDlg({ k: "new" })} data-add-plain>{t("accounts:page.addPlain")}</DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        }
      >
        {peopleRows.length > 0 ? (
          <Panel>
            {peopleRows.slice(0, ACCOUNTS_PREVIEW_LIMIT).map((p) => {
              const items = p.accounts.map((a) => {
                const { title } = accountRowDisplay(a, p.name)
                return `${a.system.name} ${title || a.handle}`
              })
              return (
                <Row
                  key={p.id}
                  icon={<ActorAvatar actor={accountPartyActor(p)} size={32} tooltip={false} />}
                  title={
                    <span className="inline-flex items-center gap-1.5">
                      <span>{p.name}</span>
                      {p.isMe && <span className="type-footnote text-muted-foreground">{t("manage:connections.youTag")}</span>}
                    </span>
                  }
                  sub={<Meta inline>{items.slice(0, 4).map((x, idx) => <span key={idx}>{x}</span>)}</Meta>}
                  onClick={() => go(p.accounts.length === 1 ? `#/settings/connections/accounts/${p.accounts[0].id}` : "#/settings/connections/accounts")}
                  data-accounts-person={p.id}
                >
                  <Chevron />
                </Row>
              )
            })}
            <Row
              title={
                <span className="text-muted-foreground">
                  {plainCount > 0
                    ? t("manage:connections.allAccountsWithPlain", { n: num(combined.length), plain: num(plainCount) })
                    : t("manage:connections.allAccounts", { n: num(combined.length) })}
                </span>
              }
              onClick={() => go("#/settings/connections/accounts")}
              data-accounts-view-all
            >
              <Chevron />
            </Row>
          </Panel>
        ) : (
          <Blank>{t("accounts:page.allEmpty")}</Blank>
        )}
      </Section>
      {Array.isArray(rules) && <MatchRules rules={rules} onChange={L.reload} />}
    </div>
  )
}

export function AcctRow({ a, showOwner }: { a: RAccount; showOwner?: boolean }) {
  const t = useT()
  const c = a.connection
  const { title, subtitleHandle } = accountRowDisplay(a, a.party.name)
  const titleText = title || a.system.name
  const rawHandles = [a.handle, ...(a.handles ?? []).map((h) => h.handle)]
  const ownerName = showOwner && !a.party.is_me
    ? (matchesRawHandle(a.party.name, rawHandles) ? t("api:person.unknown") : a.party.name)
    : null
  return (
    <Row icon={<Tile I={iconOf(a)} />} onClick={() => go("#/settings/connections/accounts/" + a.id)} data-acct-row={a.id}
      title={<span className="inline-flex flex-wrap items-center gap-1.5">{titleText}<span className="type-footnote text-muted-foreground">{a.system.name} · {kindLabel(a.kind)}</span>{!a.verified && <Pill tone="attention">{t("accounts:row.unverified")}</Pill>}</span>}
      sub={<Meta inline>{subtitleHandle && <span className="font-mono">{subtitleHandle}</span>}{ownerName && <span>{ownerName}</span>}
        {c ? <span>{c.caps.length ? t("accounts:row.connectedCaps", { caps: c.caps.map(capLabel).join(t("accounts:listSep")) }) : t("accounts:row.connected")}</span> : <span>{t("accounts:row.source", { source: a.source_label || a.source })}</span>}
        {a.vault_items.length > 0 && <span className="inline-flex items-center gap-1"><LockIcon className="size-3" aria-hidden />{t("accounts:row.vaultItems", { count: a.vault_items.length })}</span>}</Meta>}>
      {c && c.status !== "ok" && <span className="inline-flex items-center gap-1.5 type-footnote text-muted-foreground"><StatusDot s={CONN_STATUS[c.status]?.[1]} />{CONN_STATUS[c.status]?.[0]}</span>}
      <Chevron /></Row>
  )
}
/** rows grouped by system: one hairline group per system, its name above when there is more than one */
function BySystem({ xs, empty, showOwner }: { xs: RAccount[]; empty: string; showOwner?: boolean }) {
  const groups = useMemo(() => { const m = new Map<string, RAccount[]>(); for (const a of [...xs].sort((x, y) => x.system.name.localeCompare(y.system.name))) m.set(a.system.name, [...(m.get(a.system.name) ?? []), a]); return [...m] }, [xs])
  if (!xs.length) return <Blank>{empty}</Blank>
  if (groups.length === 1) return <Panel>{xs.map((a) => <AcctRow key={a.id} a={a} showOwner={showOwner} />)}</Panel>
  return <div className="flex flex-col gap-3">{groups.map(([n, g]) => <div key={n} data-system-group={n}><div className="mb-1.5 px-1 type-footnote text-muted-foreground">{n}</div><Panel>{g.map((a) => <AcctRow key={a.id} a={a} showOwner={showOwner} />)}</Panel></div>)}</div>
}

/** `#/accounts`, `#/accounts/:id`, `#/accounts/:id/reauth` (and redirected `#/settings/connections/accounts*`); `?error=…` is the OAuth callback's failure */
export function AccountsRoute({ route, id, sub, embedded = false }: { route: string; id?: string; sub?: string; embedded?: boolean }) {
  useEffect(() => {
    const m = /\?(.*)$/.exec(location.hash); if (!m || !route.includes("?")) return
    const err = new URLSearchParams(m[1]).get("error"); if (err) toast(err)
    const base = location.hash.split("?")[0] || (embedded ? "#/settings/connections/accounts" : "#/accounts")
    history.replaceState(null, "", location.pathname + location.search + base)
    window.dispatchEvent(new HashChangeEvent("hashchange"))
  }, [route, embedded])
  /* `/reauth` (from the 待我决定 card) is consumed once: the page is re-entered without it, then the connection starts it */
  useEffect(() => {
    if (!id || sub !== "reauth") return
    reauthFor = id
    const base = location.hash.split("?")[0].replace(/\/reauth$/, "") || ((embedded ? "#/settings/connections/accounts/" : "#/accounts/") + id)
    history.replaceState(null, "", location.pathname + location.search + base)
    window.dispatchEvent(new HashChangeEvent("hashchange"))
  }, [id, sub, embedded])
  if (id && sub === "reauth") return null
  return id ? <AccountDetail key={id} id={id} embedded={embedded} /> : <AccountsView embedded={embedded} />
}
let reauthFor: string | null = null

function AccountsView({ embedded = false }: { embedded?: boolean }) {
  const t = useT()
  const back: [string, string] | undefined = embedded ? ["#/settings/connections", t("manage:settings.catConnections")] : undefined
  const L = useHubQuery(["accounts", "list"], async () => {
    const [mine, company, rules, systems] = await Promise.all([accountsApi.accounts({ scope: "mine" }), accountsApi.accounts({ scope: "company" }), accountsApi.rules(), accountsApi.systems()])
    const adapters = await accountsApi.adapters().catch(() => [] as RAdapter[]) // no adapters: only "record an account"
    return { mine, company, rules, systems, adapters }
  }, { events: ["account_config", "connection"], refetchOnVisible: true })
  const [dlg, setDlg] = useState<{ k: "new" } | { k: "connect"; a: RAdapter } | null>(null)
  if (L.loading) return <Loading title={t("accounts:page.title")} back={back} embedded={embedded} />
  if (L.error || !L.data) return <Failed title={t("accounts:page.title")} err={L.error?.message ?? ""} back={back} embedded={embedded} />
  const { mine, company, rules, systems, adapters } = L.data
  const conn = mine.filter((a) => a.connection), rest = mine.filter((a) => !a.connection)
  const offer = adapters.filter((a) => a.auth === "oauth" || a.auth === "credential")
  const actionsNode = <><Button size="sm" variant="outline" onClick={() => go("#/settings/vault")} data-open-vault><LockIcon />{t("accounts:page.vault")}</Button>
    <DropdownMenu><DropdownMenuTrigger render={<Button size="sm" data-add-account-menu />}><PlusIcon />{t("accounts:page.addAccount")}</DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-56">
        {offer.map((a) => <DropdownMenuItem key={a.id} onClick={() => setDlg({ k: "connect", a })} data-add-adapter={a.id}>{a.name}</DropdownMenuItem>)}
        {offer.length > 0 && <DropdownMenuSeparator />}
        <DropdownMenuItem onClick={() => setDlg({ k: "new" })} data-add-plain>{t("accounts:page.addPlain")}</DropdownMenuItem>
      </DropdownMenuContent></DropdownMenu></>
  const content = (
    <>
      {dlg?.k === "new" && <NewAccountDialog systems={systems} onClose={() => setDlg(null)} onDone={(id) => { setDlg(null); go((embedded ? "#/settings/connections/accounts/" : "#/accounts/") + id) }} />}
      {dlg?.k === "connect" && <ConnectDialog adapter={dlg.a} onClose={() => setDlg(null)} />}
      <div className="flex flex-col gap-8">
        {/* no accounts at all: one line on where they come from, not three empty boxes with a note each */}
        {!mine.length && !company.length ? <div className="flex flex-col gap-3" data-accounts-empty>
          <Blank>{t("accounts:page.allEmpty")}</Blank>
          <Panel><Row icon={<Tile I={PlugIcon} />} title={t("accounts:page.integrations")} sub={t("accounts:page.integrationsSub")} onClick={() => go("#/settings/connections")} data-goto-integrations><Chevron /></Row></Panel>
        </div> : <>
          <Section label={t("accounts:page.connectedSection", { n: num(conn.length) })}><BySystem xs={conn} empty={t("accounts:page.connectedEmpty")} /></Section>
          <Panel><Row icon={<Tile I={PlugIcon} />} title={t("accounts:page.integrations")} sub={t("accounts:page.integrationsSub")} onClick={() => go("#/settings/connections")} data-goto-integrations><Chevron /></Row></Panel>
          {company.length > 0 && <Section label={t("accounts:page.companySection", { n: num(company.length) })}><BySystem xs={company} empty={t("accounts:page.companyEmpty")} />
            <Note>{t("accounts:page.companyNote")}</Note></Section>}
          {rest.length > 0 && <Section label={t("accounts:page.otherSection", { n: num(rest.length) })}><BySystem xs={rest} empty={t("accounts:page.otherEmpty")} />
            <Note>{t("accounts:page.otherNote")}</Note></Section>}
        </>}
        <MatchRules rules={rules} onChange={L.reload} />
      </div>
    </>
  )
  return embedded
    ? <SettingsFrame title={t("accounts:page.title")} sub={t("accounts:page.sub")} back={back} actions={actionsNode} wide paneId="connections">{content}</SettingsFrame>
    : <Page title={t("accounts:page.title")} sub={t("accounts:page.sub")} max={760} actions={actionsNode}>{content}</Page>
}

function MatchRules({ rules, onChange }: { rules: RMatchRule[]; onChange: () => void }) {
  const t = useT()
  const r = rules.find((x) => x.kind === "email_prefix")
  const [busy, act] = useBusy(), [edit, setEdit] = useState<string | null>(null)
  if (!r) return null
  const save = async (b: Parameters<typeof accountsApi.patchRule>[1]) => { if (await act(() => accountsApi.patchRule(r.id, b))) onChange() }
  return (
    <Section label={t("accounts:rules.title")}>
      <Panel>
        <Row title={t("accounts:rules.prefix")} sub={t("accounts:rules.prefixSub")}><Switch aria-label={t("accounts:rules.prefix")} checked={r.enabled} disabled={busy} onCheckedChange={(v) => void save({ enabled: v })} data-prefix-rule /></Row>
        <Row title={t("accounts:rules.sameOrg")} sub={t("accounts:rules.sameOrgSub")}><Switch aria-label={t("accounts:rules.sameOrg")} checked={r.config.same_org_only} disabled={!r.enabled || busy} onCheckedChange={(v) => void save({ config: { same_org_only: v } })} /></Row>
        {edit === null
          ? <Row title={t("accounts:rules.exclude")} sub={r.config.exclude.join(t("accounts:listSep")) || t("accounts:rules.excludeNone")}><Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => setEdit(r.config.exclude.join(", "))} data-edit-exclude>{t("common:action.edit")}</Button></Row>
          : <form className="flex items-center gap-2 px-3 py-2 anim-in" onSubmit={(e) => { e.preventDefault(); const xs = edit.split(/[,，、\s]+/).map((x) => x.trim()).filter(Boolean).slice(0, 50); void save({ config: { exclude: xs } }).then(() => setEdit(null)) }}>
            <Input aria-label={t("accounts:rules.excludeInput")} autoFocus className="h-8 flex-1" value={edit} onChange={(e) => setEdit(e.target.value)} data-exclude-input />
            <Button size="sm" variant="ghost" type="button" onClick={() => setEdit(null)}>{t("common:action.cancel")}</Button><Button size="sm" type="submit" disabled={busy}>{t("common:action.save")}</Button></form>}
        <Row title={t("accounts:rules.minLen")} sub={t("accounts:rules.minLenSub")}><Select align="end" testId="min-len" value={String(r.config.min_len)} onChange={(v) => void save({ config: { min_len: +v } })} options={Array.from({ length: 10 }, (_, n) => ({ v: String(n + 1), l: t("accounts:rules.chars", { count: n + 1 }) }))} /></Row>
      </Panel>
      <Note>{t("accounts:rules.note")}</Note>
    </Section>
  )
}

/* ═════════ 账号详情 ═════════ */
function AccountDetail({ id, embedded = false }: { id: string; embedded?: boolean }) {
  const t = useT()
  const accountsListHref = embedded ? "#/settings/connections/accounts" : "#/accounts"
  const connIdRef = useRef<string | null | undefined>(undefined)
  const L = useHubQuery(["accounts", "detail", id], async () => {
    const a = await accountsApi.account(id)
    const [c, adapters] = await Promise.all([a.connection ? accountsApi.connection(a.connection.id) : Promise.resolve(null), a.connection ? accountsApi.adapters().catch(() => [] as RAdapter[]) : Promise.resolve([] as RAdapter[])])
    return { a, c, adapter: c ? adapters.find((x) => x.id === c.adapter) ?? null : null }
  }, {
    events: ["account_config", "connection", "vault_config"],
    filter: (e) =>
      (e.type === "account_config" && e.id === id) ||
      (e.type === "connection" && (connIdRef.current === undefined || e.id === connIdRef.current)) ||
      e.type === "vault_config",
    refetchOnVisible: true,
  })
  connIdRef.current = L.data ? (L.data.a.connection?.id ?? null) : undefined
  const [rm, setRm] = useState(false), [edit, setEdit] = useState(false), [newItem, setNewItem] = useState(false), [busy, act] = useBusy()
  const [disconnectReq, setDisconnectReq] = useState<{ connectionId: string; label: string; usage: RUsage } | null>(null)
  const disconnectModal = disconnectReq ? (
    <AccountDisconnectDialog
      connectionId={disconnectReq.connectionId}
      label={disconnectReq.label}
      usage={disconnectReq.usage}
      onClose={() => setDisconnectReq(null)}
      onDone={() => { setDisconnectReq(null); void L.reload() }}
    />
  ) : null
  if (L.loading) return <><Loading title={t("accounts:page.title")} back={[accountsListHref, t("accounts:page.title")]} embedded={embedded} />{disconnectModal}</>
  if (L.error || !L.data) return <><Failed title={t("accounts:page.title")} err={L.status === 404 ? t("accounts:detail.notFound") : (L.error?.message ?? "")} back={[accountsListHref, t("accounts:page.title")]} embedded={embedded} />{disconnectModal}</>
  const { a, c, adapter } = L.data
  const mine = a.party.is_me || a.party.type === "org" || a.party.type === "team"
  const back: [string, string] = mine ? [accountsListHref, t("accounts:page.title")] : ["#/contacts/" + a.party.id, a.party.name]
  const canonicalConnHref = c
    ? (a.party.is_me && a.kind !== "service"
      ? `#/settings/myconn/connections/${encodeURIComponent(c.id)}`
      : `#/settings/connections/connections/${encodeURIComponent(c.id)}`)
    : null
  const subNode = <Meta><span>{a.system.name}</span><span>{kindLabel(a.kind)}</span><span className="font-mono">{a.handle}</span></Meta>
  const actionsNode = <><Button size="sm" variant="ghost" onClick={() => setEdit(true)} data-edit-account>{t("common:action.edit")}</Button><Button size="sm" variant="ghost" className="text-destructive" onClick={() => setRm(true)} data-rm-plain>{t("common:action.remove")}</Button></>
  const content = (
    <>
      <AlertDialog open={rm} onOpenChange={setRm}><AlertDialogContent>
        <AlertDialogHeader><AlertDialogTitle>{t("accounts:detail.rmTitle")}</AlertDialogTitle><AlertDialogDescription>{c ? t("accounts:detail.rmConnected") : a.vault_items.length ? t("accounts:detail.rmRecordVault", { count: a.vault_items.length }) : t("accounts:detail.rmRecord")}</AlertDialogDescription></AlertDialogHeader>
        <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel>{!c && <AlertDialogAction variant="destructive" onClick={async () => { if (await act(() => accountsApi.deleteAccount(a.id), t("accounts:detail.removed"))) go(back[0]) }} data-rm-confirm>{t("common:action.remove")}</AlertDialogAction>}</AlertDialogFooter>
      </AlertDialogContent></AlertDialog>
      {edit && <EditAccount a={a} onClose={() => setEdit(false)} onDone={L.reload} />}
      {newItem && <NewVaultDialog account={{ id: a.id, display_name: a.display_name || a.handle }} onClose={() => setNewItem(false)} />}
      <div className="flex flex-col gap-8">
        <Section label={t("accounts:detail.owner")}><Panel><Row title={a.party.name} sub={t(a.verified ? "accounts:detail.verifiedSource" : "accounts:detail.unverifiedSource", { source: a.source_label || a.source })} onClick={() => go("#/contacts/" + a.party.id)} controls={!a.verified}>
          {!a.verified && <Button size="xs" variant="outline" disabled={busy} onClick={(e) => { e.stopPropagation(); void act(() => accountsApi.patchAccount(a.id, { verified: true }), t("accounts:detail.verified")).then((r) => r && L.reload()) }} data-verify-account>{t("common:action.confirm")}</Button>}
          <Chevron /></Row></Panel></Section>
        {mine && (
          <Section
            label={t("accounts:detail.connection")}
            right={canonicalConnHref ? (
              <a href={canonicalConnHref} className="inline-flex items-center gap-0.5 type-footnote steve-link" data-account-conn-link>
                {t("manage:settings.goSettings")}
                <Chevron />
              </a>
            ) : undefined}
          >
            {c ? <Connection c={c} adapter={adapter} mine={mine} onChange={L.reload} onDisconnect={(usage) => setDisconnectReq({ connectionId: c.id, label: a.display_name || a.handle, usage })} />
              : <Blank>{a.system.kind === "finance" ? t("accounts:detail.notConnectedFinance") : t("accounts:detail.notConnected")}</Blank>}
          </Section>
        )}
        {mine && <Section label={t("accounts:detail.vaultSection", { n: num(a.vault_items.length) })} right={<Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => setNewItem(true)} data-new-vault-for-account><PlusIcon />{t("accounts:detail.newVaultItem")}</Button>}>
          {a.vault_items.length ? <Panel>{a.vault_items.map((v) => <Row key={v.id} icon={<Tile I={KeyRoundIcon} />} title={v.title} onClick={() => go("#/settings/vault/" + v.id)} data-vault-row={v.title}><Chevron /></Row>)}</Panel>
            : <Empty title={t("accounts:detail.vaultEmpty")} sub={t("accounts:detail.vaultEmptySub")} />}</Section>}
      </div>
    </>
  )
  return (
    <>
      {embedded
        ? <SettingsFrame title={a.display_name || a.handle} back={back} sub={subNode} actions={actionsNode} paneId="connections">{content}</SettingsFrame>
        : <Page title={a.display_name || a.handle} back={back} max={680} sub={subNode} actions={actionsNode}>{content}</Page>}
      {disconnectModal}
    </>
  )
}

function AccountDisconnectDialog({
  connectionId,
  label,
  usage,
  onClose,
  onDone,
}: {
  connectionId: string
  label: string
  usage: RUsage
  onClose: () => void
  onDone: () => void
}) {
  const t = useT()
  const [busy, setBusy] = useState(false)
  const [revokeUpstream, setRevokeUpstream] = useState(true)
  const used = [
    ...usage.flows.map((f) => t("accounts:conn.usedFlow", { name: f.name })),
    ...usage.sources.map((x) => t("accounts:conn.usedSource", { name: x.name })),
    ...(usage.spaces ? [t("accounts:conn.usedSpaces", { count: usage.spaces })] : []),
  ]
  const confirm = async () => {
    setBusy(true)
    try {
      const res = await accountsApi.disconnect(connectionId, { revokeUpstream })
      toast(summarizeDisconnectToast(
        [{ id: connectionId, label, upstreamRevoke: res?.upstream_revoke }],
        false,
      ))
      onDone()
    } catch (e) {
      report(e)
    } finally {
      setBusy(false)
    }
  }
  return (
    <AlertDialog open onOpenChange={(o) => { if (!o && !busy) onClose() }}>
      <AlertDialogContent data-disconnect-dialog>
        <AlertDialogHeader>
          <AlertDialogTitle>{t("accounts:conn.disconnectTitle", { label })}</AlertDialogTitle>
          <AlertDialogDescription>{used.length ? t("accounts:conn.disconnectDesc") : t("accounts:conn.disconnectDescUnused")}</AlertDialogDescription>
        </AlertDialogHeader>
        {used.length > 0 && (
          <div className="type-callout" data-usage>
            <div className="mb-1.5 text-muted-foreground">{t("accounts:conn.willStop")}</div>
            <ul className="list-disc pl-5">{used.map((u) => <li key={u}>{u}</li>)}</ul>
          </div>
        )}
        <UpstreamPreDisconnectSection
          revokeUpstream={revokeUpstream}
          onRevokeChange={setRevokeUpstream}
          disabled={busy}
        />
        <AlertDialogFooter>
          <AlertDialogCancel disabled={busy}>{t("common:action.cancel")}</AlertDialogCancel>
          <AlertDialogAction
            variant="destructive"
            disabled={busy}
            onClick={(e) => { e.preventDefault(); void confirm() }}
            data-disconnect-confirm
          >
            {busy && <Spinner />}
            {t("accounts:conn.disconnect")}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}

function EditAccount({ a, onClose, onDone }: { a: RAccount; onClose: () => void; onDone: () => void }) {
  const t = useT()
  const [n, setN] = useState(a.display_name), [k, setK] = useState(a.kind), [busy, act] = useBusy()
  const save = async () => { if (await act(() => accountsApi.patchAccount(a.id, { display_name: n.trim(), kind: k }), t("common:state.saved"))) { onDone(); onClose() } }
  return (
    <AlertDialog open onOpenChange={(o) => !o && onClose()}><AlertDialogContent>
      <AlertDialogHeader><AlertDialogTitle>{t("accounts:edit.title")}</AlertDialogTitle><AlertDialogDescription>{a.system.name} · <span className="font-mono">{a.handle}</span></AlertDialogDescription></AlertDialogHeader>
      <form className="flex flex-col gap-3" onSubmit={(e) => { e.preventDefault(); void save() }}>
        <label className="flex flex-col gap-1.5 type-callout">{t("accounts:edit.displayName")}<Input value={n} maxLength={80} onChange={(e) => setN(e.target.value)} data-edit-name /></label>
        <div className="flex items-center justify-between type-callout">{t("accounts:edit.kind")}<Select align="end" value={k} onChange={setK} options={Object.entries(KIND_LABEL).map(([v, l]) => ({ v, l }))} /></div>
      </form>
      <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel><AlertDialogAction disabled={busy} onClick={(e) => { e.preventDefault(); void save() }} data-edit-save>{t("common:action.save")}</AlertDialogAction></AlertDialogFooter>
    </AlertDialogContent></AlertDialog>
  )
}

/** the provider mark of an adapter: its connection card's logo */
const ADAPTER_I: [RegExp, any][] = [[/^imap|mail/, MailIcon], [/^github/, GitPullRequestIcon], [/^feishu|^slack/, MessageSquareIcon], [/^ext_/, WebhookIcon]]
const adapterIcon = (id: string) => { const I = ADAPTER_I.find(([r]) => r.test(id))?.[1] ?? PlugIcon; return <I className="size-5 text-muted-foreground" strokeWidth={1.5} aria-hidden /> }

/** one connection as an affectUI settings card: the switch is whether it receives; a mailbox's settings and the
 * capabilities it may use are its sections. Everything saves at once except a mailbox's two texts, which have their own
 * save bar; pausing waits until those are saved or discarded, so folding the card never hides an unsaved edit */
function Connection({ c, adapter, mine, onChange, onDisconnect }: { c: RConnection; adapter: RAdapter | null; mine: boolean; onChange: () => void; onDisconnect: (usage: RUsage) => void }) {
  const t = useT()
  const [busy, act] = useBusy(), [cred, setCred] = useState<string[] | null>(null), [asking, setAsking] = useState(false)
  const m = useMailSettings(mine && MAIL_ADAPTERS.includes(c.adapter) ? c.id : null)
  const [s, dot] = connStatusOf(c)
  const personalWrites = hasExternalWritePolicy(c.detail) && c.available_caps.includes("msg.send_as_user")
  const reauth = async () => {
    const r = await act(() => accountsApi.reauth(c.id))
    if (!r) return
    if ("url" in r) location.href = r.url
    else setCred(r.fields)
  }
  /* from the 待处理 card: “重新授权” lands here with /reauth and goes on directly */
  useEffect(() => { if (reauthFor === c.account_id) { reauthFor = null; void reauth() } }, [])
  const askDisconnect = async () => { setAsking(true); try { onDisconnect(await accountsApi.usage(c.id)) } catch (e) { report(e) } finally { setAsking(false) } }
  const toggleCap = (cap: string, on: boolean) => {
    if (!c.available_caps.includes(cap)) return
    const next = toggleSingleCap(c.caps, c.available_caps, cap, on)
    void act(() => accountsApi.patchConnection(c.id, { caps: next })).then((r) => r && onChange())
  }
  const pause = (on: boolean) => void act(() => accountsApi.patchConnection(c.id, { paused: !on }), on ? t("accounts:conn.resumed") : t("accounts:conn.paused")).then((r) => r && onChange())
  const meta = <Meta inline><span className="inline-flex items-center gap-1" data-conn-state><StatusDot s={dot} />{s}</span>{c.last_sync ? <span>{t("accounts:conn.lastSync", { time: tm(c.last_sync) })}</span> : null}{c.health.last_ok ? <span>{t("accounts:conn.lastOk", { time: tm(c.health.last_ok) })}</span> : null}</Meta>
  return (
    <div className="flex flex-col gap-4">
      {cred && adapter && <CredentialDialog adapter={adapter} connection={c.id} only={cred} onClose={() => setCred(null)} onDone={onChange} />}
      {!c.installed && <Notice data-conn-not-installed>{t("api:notInstalledNote")}</Notice>}
      <IntegrationSettings name={adapter?.name ?? c.adapter} logo={adapterIcon(c.adapter)} meta={meta}
        pausedMeta={<span className="inline-flex items-center gap-1"><StatusDot s="pause" />{t("accounts:conn.pausedSub")}</span>}
        enabled={c.status !== "paused"} switchLabel={t("accounts:conn.receiving")} switchDisabled={busy || c.status === "revoked" || m.dirty} onToggle={pause}
        data-connection={c.id} data-connection-status={c.status}
        footer={<>
          <Button size="sm" variant="ghost" className="text-muted-foreground" disabled={busy || !c.installed} onClick={() => void act(() => accountsApi.test(c.id)).then((r) => { if (r) { toast(r.status === "ok" ? t("accounts:conn.testOk") : t("accounts:conn.testFailed")); onChange() } })} data-conn-test><RefreshCwIcon />{t("accounts:conn.test")}</Button>
          {c.auth === "credential" && c.status === "ok" && adapter?.fields?.some((f) => f.secret) && <Button size="sm" variant="ghost" className="text-muted-foreground" disabled={busy} onClick={() => setCred(adapter.fields!.filter((f) => f.secret).map((f) => f.key))} data-replace-cred>{t("accounts:conn.replaceCred")}</Button>}
          <Button size="sm" variant="ghost" className="ml-auto text-destructive" disabled={asking || busy} onClick={() => void askDisconnect()} data-disconnect>{asking && <Spinner />}{t("accounts:conn.disconnectAction")}</Button>
        </>}>
        {((c.health.last_error && c.status !== "ok") || (c.installed && (c.status === "reauth" || c.status === "error"))) && <IntegrationSection data-conn-problem>
          {c.health.last_error && <IntegrationRow title={t("accounts:conn.lastError")} hint={<span className="type-code break-words">{c.health.last_error}</span>}>{c.health.error_at ? <span className="type-footnote text-muted-foreground">{tm(c.health.error_at)}</span> : null}</IntegrationRow>}
          {c.installed && (c.status === "reauth" || c.status === "error") && <IntegrationRow title={t("accounts:conn.reauth")} hint={c.auth === "oauth" ? t("accounts:conn.reauthOAuth") : t("accounts:conn.reauthCred")}><Button size="sm" disabled={busy} onClick={() => void reauth()} data-reauth>{t("accounts:conn.reauth")}</Button></IntegrationRow>}
        </IntegrationSection>}
        <MailSettingsSections m={m} connection={c.id} />
        {c.available_caps.length > 0 && <IntegrationSection label={t("accounts:conn.allow")}>{c.available_caps.map((cap) => (
          <IntegrationRow key={cap} title={personalWrites && cap === "msg.send_as_user" ? t("accounts:writePolicy.hub") : capLabel(cap)}
            hint={personalWrites && cap === "msg.send_as_user" ? t(c.caps.includes(cap) ? "accounts:writePolicy.hubOnNote" : "accounts:writePolicy.hubOffNote") : undefined}>
            <Switch aria-label={personalWrites && cap === "msg.send_as_user" ? t("accounts:writePolicy.hub") : capLabel(cap)} checked={c.caps.includes(cap)} disabled={busy} onCheckedChange={(v) => toggleCap(cap, v)} data-cap-toggle={cap} /></IntegrationRow>))}
          <ServiceWritePolicy detail={c.detail} /></IntegrationSection>}
        {c.caps.includes("msg.receive") && <IntegrationSection><IntegrationRow title={t("accounts:conn.identity")} hint={t("accounts:conn.identitySub")}>
          <Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => go("#/channels/acc/" + c.account_id)} data-conn-identity>{t("accounts:conn.open")}<Chevron /></Button></IntegrationRow></IntegrationSection>}
      </IntegrationSettings>
    </div>
  )
}
