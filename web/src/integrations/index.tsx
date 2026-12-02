/* 连接 (connections): organized by capability domain (消息 IM, 日历, 文档与知识, 通讯录与组织架构, 邮件, 代码托管,
 * 任务/会议与审批) rather than vendor. Each account connection projects into the domains it actually serves and opens
 * the same single-connection detail page (#/integrations/connections/:id?focus=<domain>).
 * Routes: #/integrations, #/integrations/connections/:id, #/integrations/:provider. */
import { useMemo, useState } from "react"
import {
  ArrowUpRightIcon,
  CalendarIcon,
  ChevronRightIcon,
  GitPullRequestIcon,
  HashIcon,
  MailIcon,
  MessagesSquareIcon,
  PlugIcon,
  PlusIcon,
  SearchIcon,
  WebhookIcon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Badge } from "@/components/affect/badge-clean"
import { go, Page, Group, Row, SectionLabel, Meta, Empty, Notice, Disclosure } from "@/ui"
import { t as tr, useT } from "@/i18n"
import { useHubQuery } from "@/data/use-hub-query"
import { ConnectDialog } from "@/accounts/dialogs"
import { botAdapterIds } from "@/integrations/sides"
import {
  integrationsApi,
  areaLabel,
  asAdapter,
  connectionHref,
  domainLabel,
  installationsOf,
  type DomainId,
  type IAdapter,
  type IProvider,
  type Integrations,
} from "@/api/integrations"
import {
  buildConnectionsModel,
  filterAccountConnections,
  filterDomainSections,
  shouldShowBrowseControls,
  type DomainSection,
  type ResolvedConnection,
} from "@/integrations/connections-model"
import {
  AttentionBadge,
  attentionText,
  ConnectionDetailView,
  DomainGlyph,
  formatLinkedCount,
} from "@/integrations/detail"
import { channelsApi } from "@/api/channels"
import { cleanupApi, type Leftover } from "@/api/cleanup"
import { FeishuGuide } from "@/integrations/feishu"
import { InstallationCard } from "@/integrations/installation"
import { CleanupDialog, DisconnectDialog, type DisconnectRequest } from "@/integrations/disconnect"

const ICON: Record<string, typeof PlugIcon> = {
  ext_ws: WebhookIcon,
  feishu: MessagesSquareIcon,
  github: GitPullRequestIcon,
  mail: MailIcon,
  slack: HashIcon,
  gcal: CalendarIcon,
  ics: CalendarIcon,
  cal_demo: CalendarIcon,
}

/** Provider mark used on provider setup pages and installation cards. */
export const ProviderGlyph = ({ id }: { id: string }) => {
  const I = ICON[id] ?? PlugIcon
  return <I className="size-4 text-muted-foreground" strokeWidth={1.5} aria-hidden />
}

const join = (xs: string[]) => xs.join(tr("integrations:list.sep"))

const INTEGRATIONS_EVENTS = ["connection", "account", "calendar", "channel", "space", "gh", "mail", "party"] as const

type LiftedDisconnect = { req: DisconnectRequest; afterDone?: () => void }

/** #/integrations, #/integrations/connections/:id(?focus=...), and #/integrations/:provider */
export function IntegrationsRoute({ id, sub }: { id?: string; sub?: string }) {
  const t = useT()
  const L = useHubQuery(["integrations", "all"], () => integrationsApi.all(), { events: INTEGRATIONS_EVENTS })
  const [leave, setLeave] = useState<LiftedDisconnect | null>(null)
  const back: [string, string] | undefined = id ? ["#/integrations", t("integrations:page.title")] : undefined
  const disconnectModal = leave ? (
    <DisconnectDialog
      {...leave.req}
      onClose={() => setLeave(null)}
      onDone={() => {
        const after = leave.afterDone
        setLeave(null)
        void L.reload()
        after?.()
      }}
    />
  ) : null
  if (L.loading) {
    return (
      <>
        <Page title={t("integrations:page.title")} back={back}>
          <div className="flex justify-center py-16"><Spinner className="size-5 text-muted-foreground" /></div>
        </Page>
        {disconnectModal}
      </>
    )
  }
  if (L.error || !L.data) {
    return (
      <>
        <Page title={t("integrations:page.title")} back={back}><Empty title={L.error?.message ?? ""} /></Page>
        {disconnectModal}
      </>
    )
  }
  if (!id) return <><ConnectionsOverview x={L.data} />{disconnectModal}</>
  if (id === "connections" && sub) {
    const [rawId, query = ""] = sub.split("?")
    const connId = decodeURIComponent(rawId)
    const focus = new URLSearchParams(query).get("focus") ?? undefined
    return (
      <>
        <ConnectionDetailView
          key={connId}
          connId={connId}
          focus={focus}
          x={L.data}
          reload={() => void L.reload()}
          onDisconnect={(req) => setLeave({ req, afterDone: () => go("#/integrations") })}
        />
        {disconnectModal}
      </>
    )
  }
  const providerId = id.split("?")[0]
  const p = L.data.providers.find((x) => x.id === providerId)
  return (
    <>
      {p
        ? <ProviderView key={p.id} p={p} x={L.data} onDisconnect={(req) => setLeave({ req })} />
        : <Page title={t("integrations:page.title")} back={back}><Empty title={t("integrations:page.notFound")} sub={t("integrations:page.notFoundSub")} /></Page>}
      {disconnectModal}
    </>
  )
}

/* ═════════ overview (by capability domain / by account) ═════════ */

function rowSubline(r: ResolvedConnection): string {
  const c = r.connection
  const parts: string[] = [r.providerName]
  if (c.plugin_id && c.plugin_id !== r.providerId) parts.push(c.plugin_id)
  if (c.owner && !c.owner.is_me && c.owner.name && c.owner.name !== c.name) parts.push(c.owner.name)
  return parts.join(" · ")
}

function ConnectionsOverview({ x }: { x: Integrations }) {
  const t = useT()
  const model = useMemo(() => buildConnectionsModel(x), [x])
  const [view, setView] = useState<"domain" | "account">("domain")
  const [query, setQuery] = useState("")
  const [domainFilter, setDomainFilter] = useState<DomainId | "all">("all")
  const [onlyAttention, setOnlyAttention] = useState(false)
  const [picker, setPicker] = useState<DomainSection | null>(null)

  const domainLabels = useMemo<Partial<Record<DomainId, string>>>(() => {
    const out: Partial<Record<DomainId, string>> = {}
    for (const s of [...model.active, ...model.unconnected]) out[s.id] = domainLabel(s.id)
    return out
  }, [model])

  const showBrowse = shouldShowBrowseControls(model)
  const filteredDomains = useMemo(
    () => filterDomainSections(model, { query, domain: domainFilter, onlyAttention, domainLabels }),
    [model, query, domainFilter, onlyAttention, domainLabels],
  )
  const filteredAccounts = useMemo(
    () => filterAccountConnections(model, { query, domain: domainFilter, onlyAttention, domainLabels }),
    [model, query, domainFilter, onlyAttention, domainLabels],
  )

  const hasFilter = Boolean(query.trim() || domainFilter !== "all" || onlyAttention)
  const clearFilters = () => {
    setQuery("")
    setDomainFilter("all")
    setOnlyAttention(false)
  }

  const openConnect = (sec: DomainSection) => {
    if (sec.connectableProviders.length === 1) {
      go("#/integrations/" + sec.connectableProviders[0].id)
      return
    }
    if (sec.connectableProviders.length > 1) setPicker(sec)
  }

  return (
    <Page
      title={t("integrations:page.title")}
      sub={model.all.length === 0 ? <span data-none-connected>{t("integrations:page.noneSub")}</span> : undefined}
      toolbar={
        model.all.length > 0 ? (
          <SegmentedControl
            variant="tray"
            size="sm"
            value={view}
            onChange={(v) => setView(v as "domain" | "account")}
            aria-label={t("integrations:page.title")}
            data={{ "data-connections-view-toggle": "" }}
            options={[
              { value: "domain", label: t("integrations:view.byDomain"), data: { "data-view-opt": "domain" } },
              { value: "account", label: t("integrations:view.byAccount"), data: { "data-view-opt": "account" } },
            ]}
          />
        ) : undefined
      }
    >
      {picker && <ConnectPickerDialog section={picker} onClose={() => setPicker(null)} />}

      <div className="flex flex-col gap-6" data-integrations data-connections={model.all.length} data-connections-view={view}>
        {model.attention.length > 0 && (
          <Notice tone="attention" data-integrations-attention>
            <ul className="flex flex-col gap-1">
              {model.attention.map((r) => {
                const state = attentionText(r.attention, t)
                if (!state) return null
                return (
                  <li key={r.connection.id}>
                    <a
                      href={connectionHref(r.connection.id)}
                      className="hover:underline"
                      data-attention-connection={r.connection.id}
                    >
                      {t("integrations:page.attnLine", { provider: r.providerName, name: r.connection.name || r.connection.handle, state })}
                    </a>
                  </li>
                )
              })}
            </ul>
          </Notice>
        )}

        {showBrowse && (
          <div className="flex flex-col gap-2.5" data-connections-browse>
            <div className="flex flex-wrap items-center gap-2">
              <div className="relative min-w-[200px] flex-1">
                <SearchIcon className="pointer-events-none absolute top-1/2 left-3 size-3.5 -translate-y-1/2 text-tertiary" aria-hidden />
                <Input
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder={t("integrations:view.search")}
                  className="h-9 rounded-lg pl-8 type-callout"
                  data-connections-search
                />
              </div>
              {model.attention.length > 0 && (
                <Button
                  size="sm"
                  variant={onlyAttention ? "default" : "outline"}
                  onClick={() => setOnlyAttention((v) => !v)}
                  data-filter-attention
                >
                  {t("integrations:view.attentionOnly")}
                  <span className="ml-1 tabular-nums opacity-80">{model.attention.length}</span>
                </Button>
              )}
            </div>

            <div className="flex flex-wrap items-center gap-1.5" data-domain-chips>
              <button
                type="button"
                onClick={() => setDomainFilter("all")}
                className={
                  "inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 type-footnote transition-colors " +
                  (domainFilter === "all"
                    ? "bg-foreground text-background font-medium"
                    : "bg-card text-muted-foreground shadow-[var(--lift)] hover:text-foreground")
                }
                data-domain-chip="all"
              >
                {t("integrations:view.all")}
              </button>
              {model.active.map((sec) => (
                <button
                  key={sec.id}
                  type="button"
                  onClick={() => setDomainFilter(sec.id)}
                  className={
                    "inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 type-footnote transition-colors " +
                    (domainFilter === sec.id
                      ? "bg-foreground text-background font-medium"
                      : "bg-card text-muted-foreground shadow-[var(--lift)] hover:text-foreground")
                  }
                  data-domain-chip={sec.id}
                >
                  <DomainGlyph domain={sec.id} className="size-3.5" />
                  <span>{domainLabel(sec.id)}</span>
                  <span className="tabular-nums opacity-70">{sec.entries.length}</span>
                </button>
              ))}
            </div>
          </div>
        )}

        {view === "domain" ? (
          <>
            {filteredDomains.active.map((sec) => (
              <section key={sec.id} data-domain-section={sec.id}>
                <div className="mb-1.5 flex items-center justify-between gap-2 px-1">
                  <SectionLabel className="mb-0">
                    <span className="inline-flex items-center gap-1.5">
                      <DomainGlyph domain={sec.id} className="size-3.5" />
                      <span>{domainLabel(sec.id)}</span>
                      <span className="tabular-nums text-tertiary">{sec.entries.length}</span>
                    </span>
                  </SectionLabel>
                  {sec.connectableProviders.length > 0 && (
                    <Button size="xs" variant="ghost" className="text-muted-foreground hover:text-foreground" onClick={() => openConnect(sec)} data-domain-add={sec.id}>
                      <PlusIcon className="size-3.5" />
                      {t("integrations:view.add")}
                    </Button>
                  )}
                </div>
                <Group>
                  {sec.entries.map(({ resolved, linked, attention }) => {
                    const c = resolved.connection
                    const name = c.name || c.handle
                    return (
                      <Row
                        key={c.id}
                        controls
                        icon={<DomainGlyph domain={sec.id} />}
                        title={
                          <span className="inline-flex min-w-0 flex-wrap items-center gap-1.5">
                            <span className="truncate font-medium">{name}</span>
                            {c.identity === "bot" && <Badge tone="neutral">{t("integrations:view.botTag")}</Badge>}
                            <AttentionBadge attention={attention} />
                          </span>
                        }
                        sub={rowSubline(resolved)}
                        onClick={() => go(connectionHref(c.id, sec.id))}
                        data-connection-row={c.id}
                        data-connection-domain={sec.id}
                      >
                        <div className="flex items-center gap-2">
                          {linked && linked.count > 0 && (
                            <a
                              href={linked.href}
                              onClick={(e) => e.stopPropagation()}
                              className="inline-flex items-center gap-0.5 rounded-md px-1.5 py-0.5 type-footnote text-blue hover:bg-accent"
                              data-row-linked={sec.id}
                            >
                              <span>{formatLinkedCount(linked, t)}</span>
                              <ArrowUpRightIcon className="size-3" aria-hidden />
                            </a>
                          )}
                          <ChevronRightIcon className="size-4 text-tertiary" aria-hidden />
                        </div>
                      </Row>
                    )
                  })}
                </Group>
              </section>
            ))}

            {filteredDomains.active.length === 0 && filteredDomains.unconnected.length === 0 && hasFilter && (
              <Empty
                title={t("integrations:view.noMatch")}
                action={<Button size="sm" variant="outline" onClick={clearFilters}>{t("integrations:view.clearFilters")}</Button>}
              />
            )}

            {filteredDomains.unconnected.length > 0 && (
              <section data-unconnected-domains>
                <SectionLabel>{t("integrations:view.unconnected")}</SectionLabel>
                <Group>
                  {filteredDomains.unconnected.map((sec) => (
                    <Row
                      key={sec.id}
                      controls
                      icon={<DomainGlyph domain={sec.id} />}
                      title={domainLabel(sec.id)}
                      sub={join(sec.connectableProviders.map((p) => p.name))}
                      onClick={() => openConnect(sec)}
                      data-unconnected-domain={sec.id}
                    >
                      <Button
                        size="xs"
                        variant="outline"
                        onClick={(e) => { e.stopPropagation(); openConnect(sec) }}
                        data-domain-add={sec.id}
                      >
                        <PlusIcon className="size-3.5" />
                        {t("integrations:view.add")}
                      </Button>
                    </Row>
                  ))}
                </Group>
              </section>
            )}
          </>
        ) : (
          <section data-account-list>
            {filteredAccounts.length > 0 ? (
              <Group>
                {filteredAccounts.map((resolved) => {
                  const c = resolved.connection
                  const name = c.name || c.handle
                  const linkedParts = (c.linked ?? [])
                    .filter((l) => l.count > 0)
                    .map((l) => formatLinkedCount(l, t))
                  const meta = [
                    rowSubline(resolved),
                    resolved.domains.map((d) => domainLabel(d)).join(" · "),
                  ].filter(Boolean).join(" · ")
                  return (
                    <Row
                      key={c.id}
                      icon={<DomainGlyph domain={resolved.domains[0] ?? "im"} />}
                      title={
                        <span className="inline-flex min-w-0 flex-wrap items-center gap-1.5">
                          <span className="truncate font-medium">{name}</span>
                          {c.identity === "bot" && <Badge tone="neutral">{t("integrations:view.botTag")}</Badge>}
                          <AttentionBadge attention={resolved.attention} />
                        </span>
                      }
                      sub={meta}
                      onClick={() => go(connectionHref(c.id))}
                      data-account-row={c.id}
                    >
                      <div className="flex items-center gap-2">
                        {linkedParts.length > 0 && (
                          <span className="hidden type-footnote text-muted-foreground sm:inline">{linkedParts.join(" · ")}</span>
                        )}
                        <ChevronRightIcon className="size-4 text-tertiary" aria-hidden />
                      </div>
                    </Row>
                  )
                })}
              </Group>
            ) : (
              <Empty
                title={t("integrations:view.noMatch")}
                action={hasFilter ? <Button size="sm" variant="outline" onClick={clearFilters}>{t("integrations:view.clearFilters")}</Button> : undefined}
              />
            )}
          </section>
        )}
      </div>
    </Page>
  )
}

function ConnectPickerDialog({ section, onClose }: { section: DomainSection; onClose: () => void }) {
  const t = useT()
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-w-md rounded-2xl">
        <DialogHeader>
          <DialogTitle className="type-headline">{t("integrations:view.connectTitle", { domain: domainLabel(section.id) })}</DialogTitle>
        </DialogHeader>
        <div data-connect-picker={section.id}>
          <Group>
            {section.connectableProviders.map((p) => (
              <Row
                key={p.id}
                icon={<ProviderGlyph id={p.id} />}
                title={p.name}
                onClick={() => { onClose(); go("#/integrations/" + p.id) }}
                data-pick-provider={p.id}
              >
                <ChevronRightIcon className="size-4 text-tertiary" aria-hidden />
              </Row>
            ))}
          </Group>
        </div>
      </DialogContent>
    </Dialog>
  )
}

/* ═════════ provider setup & management page (#/integrations/:provider) ═════════ */
function ProviderView({ p, x, onDisconnect }: { p: IProvider; x: Integrations; onDisconnect: (req: DisconnectRequest) => void }) {
  const t = useT()
  const [dlg, setDlg] = useState<IAdapter | null>(null)
  const insts = installationsOf(x, p.id)
  const C = useHubQuery(
    ["integrations", "channels", p.id, p.connections.length],
    () => (p.connections.some((c) => c.capabilities.some((a) => a.area === "channel" && a.state !== "planned")) ? channelsApi.accounts() : Promise.resolve([])),
    { events: ["connection", "space", "channel"] },
  )
  const chans = C.data ?? null
  const botIds = botAdapterIds(p.adapters)
  const selfIds = p.adapters.filter((a) => a.identity === "self").map((a) => a.id)
  const bots = p.connections.filter((c) => botIds.includes(c.adapter)).map((c) => {
    const raw = c.detail && "domain" in c.detail ? c.detail.domain : undefined
    const domain: "feishu" | "lark" | undefined = raw === "lark" ? "lark" : raw === "feishu" ? "feishu" : undefined
    return { id: c.id, name: c.name || c.handle, domain }
  })
  const guide = p.id === "feishu"
    ? <FeishuGuide adapters={p.adapters} bots={bots} selfDone={p.connections.some((c) => selfIds.includes(c.adapter))} callbackUrls={x.callback_urls} bare={insts.length > 0} />
    : <WaysIn p={p} onConnect={setDlg} bare={insts.length > 0} />
  return (
    <Page
      title={p.name}
      back={["#/integrations", t("integrations:page.title")]}
      max={720}
      sub={
        insts.length > 0 ? (
          <Meta>
            <span>{t(p.id === "feishu" ? "integrations:page.connectedApps" : "integrations:page.connectedN", { count: insts.length })}</span>
          </Meta>
        ) : undefined
      }
    >
      {dlg && <ConnectDialog adapter={asAdapter(dlg, p.id)} onClose={() => setDlg(null)} done={() => go("#/integrations/" + p.id)} />}
      <div className="flex flex-col gap-8" data-provider-page={p.id}>
        {C.error && <p role="alert" className="type-callout text-destructive">{C.error.message}</p>}
        {insts.length > 0 && (
          <section>
            <SectionLabel>{t("integrations:page.connectedSection", { n: insts.length })}</SectionLabel>
            <div className="flex flex-col gap-6">
              {insts.map((i) => <InstallationCard key={i.id} inst={i} p={p} chans={chans} onDisconnect={onDisconnect} />)}
            </div>
          </section>
        )}
        <Leftovers p={p} />
        {insts.length ? (
          <Disclosure label={t(p.id === "feishu" ? "integrations:page.addAnotherApp" : "integrations:page.addAnother")} data-add-another>
            <div className="pt-3">{guide}</div>
          </Disclosure>
        ) : guide}
        {!insts.length && <WhatItDoes p={p} />}
      </div>
    </Page>
  )
}

function WhatItDoes({ p }: { p: IProvider }) {
  const t = useT()
  const sup = p.areas.filter((a) => a.state === "supported")
  const plan = p.areas.filter((a) => a.state === "planned")
  if (sup.length === 0 && plan.length === 0) return null
  return (
    <section>
      <SectionLabel>{t("integrations:page.whatItDoes")}</SectionLabel>
      <Group>
        {sup.map((a) => {
          const note = areaNote(p, a.area)
          return <Row key={a.area} title={areaLabel(a.area)} sub={note && <span className="line-clamp-2" title={note}>{note}</span>} data-area={a.area} data-area-state={a.state} />
        })}
      </Group>
      {plan.length > 0 && <div className="mt-2 px-1 type-footnote text-muted-foreground" data-planned-areas>{t("integrations:page.plannedList", { list: join(plan.map((a) => areaLabel(a.area))) })}</div>}
    </section>
  )
}

function areaNote(p: IProvider, area: string) {
  for (const a of p.adapters) {
    const c = a.capabilities.find((x) => x.area === area)
    if (c?.note && c.note !== areaLabel(area)) return c.note
  }
  return undefined
}

const WAY_HINT: Record<string, "githubApp" | "githubPat" | "imap"> = { github_app: "githubApp", github_pat: "githubPat", imap: "imap" }
function WaysIn({ p, onConnect, bare }: { p: IProvider; onConnect: (a: IAdapter) => void; bare?: boolean }) {
  const t = useT()
  return (
    <section>
      {!bare && <SectionLabel>{t("integrations:page.waysIn")}</SectionLabel>}
      <Group>
        {p.adapters.map((a) => (
          <Row
            key={a.id}
            title={a.name}
            sub={WAY_HINT[a.id] ? t(`integrations:way.${WAY_HINT[a.id]}`) : a.auth === "oauth" ? t("integrations:page.wayOAuth") : t("integrations:page.wayCredential")}
            data-way={a.id}
          >
            {a.auth === "managed" ? (
              <Button size="sm" variant="outline" onClick={() => go("#/github")} data-way-go={a.id}>{t("integrations:page.goCreate")}</Button>
            ) : (
              <Button size="sm" variant="outline" onClick={() => onConnect(a)} data-way-go={a.id}><PlusIcon />{t("integrations:page.connect")}</Button>
            )}
          </Row>
        ))}
      </Group>
    </section>
  )
}

function Leftovers({ p }: { p: IProvider }) {
  const t = useT()
  const L = useHubQuery(["integrations", "leftovers"], () => cleanupApi.leftovers(), { events: ["connection", "space"] })
  const [pick, setPick] = useState<Leftover | null>(null)
  if (L.error) {
    return (
      <section data-leftovers>
        <SectionLabel>{t("integrations:page.leftovers")}</SectionLabel>
        <p role="alert" className="type-callout text-destructive">{L.error.message}</p>
        <Button size="sm" variant="outline" onClick={() => void L.reload()}>{t("common:action.retry")}</Button>
      </section>
    )
  }
  if (L.loading || !L.data) return null
  const systems = new Set([p.id, ...p.adapters.map((a) => a.id), p.id + "_app"])
  const xs = L.data.filter((l) => systems.has(l.system_id))
  if (!xs.length) return null
  return (
    <section data-leftovers>
      <SectionLabel>{t("integrations:page.leftovers")}</SectionLabel>
      {pick && <CleanupDialog target={{ account_id: pick.account_id }} name={pick.name} onClose={() => setPick(null)} onDone={() => { setPick(null); void L.reload() }} />}
      <Group>
        {xs.map((l) => (
          <Row
            key={l.account_id}
            title={l.name}
            sub={t("integrations:page.leftoverSub", { chats: t("integrations:page.leftoverChats", { count: l.spaces }), messages: t("integrations:page.leftoverMessages", { count: l.messages }) })}
            data-leftover={l.account_id}
          >
            <Button size="sm" variant="outline" onClick={() => setPick(l)} data-leftover-clean>{t("integrations:page.cleanup")}</Button>
          </Row>
        ))}
      </Group>
    </section>
  )
}
