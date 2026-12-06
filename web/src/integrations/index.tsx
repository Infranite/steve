/* 连接 (connections): organized by capability domain (消息 IM, 日历, 文档与知识, 通讯录与组织架构, 邮件, 代码托管,
 * 任务/会议与审批) rather than vendor. Each account connection projects into the domains it actually serves and opens
 * the same single-connection detail page (#/integrations/connections/:id?focus=<domain>).
 * Routes: #/integrations, #/integrations/connections/:id, #/integrations/:provider. */
import { useMemo, useState, type ReactNode } from "react"
import {
  ArrowUpRightIcon,
  BotIcon,
  ChevronRightIcon,
  CpuIcon,
  PlugIcon,
  PlusIcon,
  SearchIcon,
  UserRoundIcon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Badge } from "@/components/affect/badge-clean"
import { go, Page, Group, Row, SectionLabel, Meta, Empty, Notice, Disclosure } from "@/ui"
import { cn } from "cn"
import { Trans } from "react-i18next"
import { ScopeHint, SettingsFrame } from "@/settings-shell"
import { SetSelect } from "@/settings-controls"
import { settingEditAccess, settingSpec } from "@/settings-access"
import { WORKSPACE_SETTING_DEFAULTS, WORKSPACE_SETTING_VALUES } from "@/gen/settings-schema"
import { isWorkspaceOwner, setSetting, st, useShellStore } from "@/store"
import { lang, t as tr, useT } from "@/i18n"
import { hubQueryKey, useHubQuery } from "@/data/use-hub-query"
import { qc } from "@/data/sync"
import { report } from "@/accounts/load"
import { ConnectDialog } from "@/accounts/dialogs"
import { pluginsApi, type PluginsView } from "@/api/plugins"
import { CompanionConfigDialog, PluginConnectDialog } from "@/plugins-dialogs"
import {
  connectionDetailHref,
  filterInstalledProviderPlugins,
  findPluginEntry,
  installedProviderPlugins,
  isSharedCompanionUnconfigured,
  pluginEntryKey,
  pluginsReferenceAnyConnection,
  providerPluginsForPlatform,
  resolvePluginText,
  summarizeCompanion,
  type PluginEntry,
} from "@/plugins-model"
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
  buildProviderIdentityLayout,
  connectionHrefWithBase,
  connectionSubline,
  filterAccountConnections,
  filterDomainSections,
  feishuQuietAccountInsertIndex,
  feishuQuietInsertIndex,
  providersMissingBot,
  shouldShowBrowseControls,
  type ConnectionScope,
  type DomainSection,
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
import { ProviderGlyph } from "@/integrations/provider-glyph"

export { ProviderGlyph }

const join = (xs: string[]) => xs.join(tr("integrations:list.sep"))

// Subscribe strictly to config-plane events so Connections overview does not refetch during
// background member sync, space metadata updates, messages, calendar/mail sync, or contact edits.
const INTEGRATIONS_EVENTS = ["connection", "account_config", "channel", "persona"] as const
const PLUGIN_EVENTS = ["connection"] as const
const PLUGINS_QUERY_KEY = ["integrations", "plugins"] as const

type LiftedDisconnect = { req: DisconnectRequest; afterDone?: () => void }
type PluginModal =
  | { kind: "connect"; storeId: string; pluginId: string }
  | { kind: "companion"; storeId: string; pluginId: string; thenConnect: boolean }

/** #/integrations, #/settings/myconn, #/settings/connections, plus connections/:id and :provider sub-routes. */
export function IntegrationsRoute({
  id,
  sub,
  scope = "all",
  baseHref = "#/integrations",
  embedded = false,
  title: titleProp,
  subtitle: subtitleProp,
  wsScope,
  paneId = "connections",
  repoExtra,
  footerSlot,
}: {
  id?: string
  sub?: string
  scope?: ConnectionScope
  baseHref?: string
  embedded?: boolean
  title?: string
  subtitle?: ReactNode
  wsScope?: string | null
  paneId?: string
  repoExtra?: ReactNode
  footerSlot?: ReactNode
}) {
  const t = useT()
  const pageTitle = titleProp ?? t("integrations:page.title")
  const isConnectionDetail = id === "connections" && Boolean(sub)
  const needsPlugins = !isConnectionDetail
  const L = useHubQuery(["integrations", "all"], () => integrationsApi.all(), { events: INTEGRATIONS_EVENTS, refetchOnVisible: true })
  const P = useHubQuery(PLUGINS_QUERY_KEY, () => pluginsApi.list(), {
    events: PLUGIN_EVENTS,
    enabled: needsPlugins,
    filter: () => installedProviderPlugins(qc.getQueryData<PluginsView>(hubQueryKey(PLUGINS_QUERY_KEY))).length > 0,
  })
  const [leave, setLeave] = useState<LiftedDisconnect | null>(null)
  const [pluginModal, setPluginModal] = useState<PluginModal | null>(null)
  const back: [string, string] | undefined = id ? [baseHref, pageTitle] : undefined
  const pluginsView = P.data ?? null
  const pluginOwner = Boolean(pluginsView?.owner)
  const modalEntry = pluginModal ? findPluginEntry(pluginsView, pluginModal.storeId, pluginModal.pluginId) : null
  const wrap = (children: ReactNode, titleOverride = pageTitle, wideOverride = true) =>
    embedded ? (
      <SettingsFrame title={titleOverride} sub={id ? undefined : subtitleProp} wsScope={id ? undefined : wsScope} back={back} wide={wideOverride} paneId={paneId}>
        {children}
      </SettingsFrame>
    ) : (
      <Page title={titleOverride} back={back} max={wideOverride ? 760 : 720}>
        {children}
      </Page>
    )

  const openPluginConnect = (entry: PluginEntry) =>
    setPluginModal({ kind: "connect", storeId: entry.store.id, pluginId: entry.plugin.id })
  const openPluginCompanion = (entry: PluginEntry, thenConnect = false) =>
    setPluginModal({ kind: "companion", storeId: entry.store.id, pluginId: entry.plugin.id, thenConnect })

  const disconnectModal = leave ? (
    <DisconnectDialog
      {...leave.req}
      onClose={() => setLeave(null)}
      onDone={() => {
        const after = leave.afterDone
        const leavingIds = new Set(leave.req.leaving.map((l) => l.id))
        const shouldReloadPlugins = needsPlugins && pluginsReferenceAnyConnection(pluginsView, leavingIds)
        setLeave(null)
        void (shouldReloadPlugins ? Promise.all([L.reload(), P.reload()]) : L.reload())
        after?.()
      }}
    />
  ) : null

  const pluginModalNode =
    pluginModal?.kind === "connect" && modalEntry ? (
      <PluginConnectDialog
        entry={modalEntry}
        owner={pluginOwner}
        onClose={() => setPluginModal(null)}
        onConfigureCompanion={() => openPluginCompanion(modalEntry, true)}
        onConnected={async (connectionId) => {
          setPluginModal(null)
          await Promise.all([L.reload(), P.reload()])
          go(embedded ? connectionHrefWithBase(baseHref, connectionId) : connectionDetailHref(connectionId))
        }}
      />
    ) : pluginModal?.kind === "companion" && modalEntry?.plugin.installed?.companion ? (
      <CompanionConfigDialog
        entry={modalEntry}
        onClose={() => setPluginModal(null)}
        onDone={async () => {
          const next: PluginModal | null = pluginModal.thenConnect
            ? { kind: "connect", storeId: modalEntry.store.id, pluginId: modalEntry.plugin.id }
            : null
          const [freshPlugins] = await Promise.all([
            pluginsApi.list().then(
              (v) => {
                P.set(v)
                return v
              },
              (e) => {
                report(e)
                return null
              },
            ),
            L.reload(),
          ])
          setPluginModal(freshPlugins ? next : null)
        }}
      />
    ) : null

  if (L.loading) {
    return (
      <>
        {wrap(<div className="flex justify-center py-16"><Spinner className="size-5 text-muted-foreground" /></div>)}
        {disconnectModal}
        {pluginModalNode}
      </>
    )
  }
  if (L.error || !L.data) {
    return (
      <>
        {wrap(<Empty title={L.error?.message ?? ""} />)}
        {disconnectModal}
        {pluginModalNode}
      </>
    )
  }
  if (!id) {
    return (
      <>
        <ConnectionsOverview
          x={L.data}
          plugins={pluginsView}
          scope={scope}
          baseHref={baseHref}
          embedded={embedded}
          title={pageTitle}
          sub={subtitleProp}
          wsScope={wsScope}
          paneId={paneId}
          repoExtra={repoExtra}
          footerSlot={footerSlot}
          onConnectPlugin={openPluginConnect}
          onConfigureCompanion={(e) => openPluginCompanion(e, true)}
        />
        {disconnectModal}
        {pluginModalNode}
      </>
    )
  }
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
          embedded={embedded}
          back={[baseHref, pageTitle]}
          paneId={paneId}
          onDisconnect={(req) => setLeave({ req, afterDone: () => go(baseHref) })}
        />
        {disconnectModal}
        {pluginModalNode}
      </>
    )
  }
  const rawProviderId = id.split("?")[0]
  let providerId = rawProviderId
  try {
    providerId = decodeURIComponent(rawProviderId)
  } catch {
    providerId = rawProviderId
  }
  const p = L.data.providers.find((x) => x.id === providerId)
  const platformPlugins = providerPluginsForPlatform(pluginsView, providerId)
  return (
    <>
      {p ? (
        <ProviderView
          key={p.id}
          p={p}
          x={L.data}
          plugins={platformPlugins}
          pluginOwner={pluginOwner}
          baseHref={baseHref}
          backLabel={pageTitle}
          embedded={embedded}
          paneId={paneId}
          onConnectPlugin={openPluginConnect}
          onConfigureCompanion={(e) => openPluginCompanion(e, true)}
          onDisconnect={(req) => setLeave({ req })}
        />
      ) : P.loading ? (
        wrap(<div className="flex justify-center py-16"><Spinner className="size-5 text-muted-foreground" /></div>, pageTitle, false)
      ) : platformPlugins.length > 0 ? (
        wrap(
          <div className="flex flex-col gap-6" data-provider-page={providerId}>
            <InstalledPluginsSection
              entries={platformPlugins}
              owner={pluginOwner}
              title={t("integrations:plugins.providerSection")}
              showManageLink
              dataAttr="provider"
              onConnect={openPluginConnect}
              onConfigureCompanion={(e) => openPluginCompanion(e, true)}
            />
          </div>,
          resolvePluginText(platformPlugins[0].plugin.platform_name, lang()) || providerId,
          false,
        )
      ) : P.error ? (
        wrap(<Empty title={P.error.message} />)
      ) : (
        wrap(<Empty title={t("integrations:page.notFound")} sub={t("integrations:page.notFoundSub")} />)
      )}
      {disconnectModal}
      {pluginModalNode}
    </>
  )
}

/* ═════════ overview (by capability domain / by account) ═════════ */

function ConnectionsOverview({
  x,
  plugins,
  scope,
  baseHref,
  embedded,
  title,
  sub,
  wsScope,
  paneId,
  repoExtra,
  footerSlot,
  onConnectPlugin,
  onConfigureCompanion,
}: {
  x: Integrations
  plugins: PluginsView | null
  scope: ConnectionScope
  baseHref: string
  embedded: boolean
  title: string
  sub?: ReactNode
  wsScope?: string | null
  paneId: string
  repoExtra?: ReactNode
  footerSlot?: ReactNode
  onConnectPlugin: (entry: PluginEntry) => void
  onConfigureCompanion: (entry: PluginEntry) => void
}) {
  const t = useT()
  const model = useMemo(() => buildConnectionsModel(x, scope), [x, scope])
  const installedProviders = useMemo(() => (scope === "mine" ? [] : installedProviderPlugins(plugins)), [plugins, scope])
  const detailHref = (cid: string, focus?: DomainId) =>
    baseHref === "#/integrations" ? connectionHref(cid, focus) : connectionHrefWithBase(baseHref, cid, focus)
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
  const visiblePlugins = useMemo(
    () =>
      domainFilter === "all"
        ? filterInstalledProviderPlugins(installedProviders, { query, onlyAttention, locale: lang() })
        : [],
    [installedProviders, domainFilter, query, onlyAttention],
  )

  const hasFilter = Boolean(query.trim() || domainFilter !== "all" || onlyAttention)
  const clearFilters = () => {
    setQuery("")
    setDomainFilter("all")
    setOnlyAttention(false)
  }

  const openConnect = (sec: DomainSection) => {
    if (sec.connectableProviders.length === 1) {
      go(`${baseHref}/${encodeURIComponent(sec.connectableProviders[0].id)}`)
      return
    }
    if (sec.connectableProviders.length > 1) setPicker(sec)
  }

  const subNode = sub ?? (model.all.length === 0 ? <span data-none-connected>{t("integrations:page.noneSub")}</span> : undefined)
  const toolbarNode = model.all.length > 0 ? (
    <SegmentedControl
      variant="tray"
      size="sm"
      value={view}
      onChange={(v) => setView(v as "domain" | "account")}
      aria-label={title}
      data={{ "data-connections-view-toggle": "" }}
      options={[
        { value: "domain", label: t("integrations:view.byDomain"), data: { "data-view-opt": "domain" } },
        { value: "account", label: t("integrations:view.byAccount"), data: { "data-view-opt": "account" } },
      ]}
    />
  ) : undefined
  const repoInActive = filteredDomains.active.some((s) => s.id === "repo")
  const imInActive = filteredDomains.active.some((s) => s.id === "im")

  const overviewBody = (
    <>
      {picker && <ConnectPickerDialog section={picker} baseHref={baseHref} onClose={() => setPicker(null)} />}

      <div className="flex flex-col gap-8" data-integrations data-connections-scope={scope} data-connections={model.all.length} data-connections-view={view}>
        {model.attention.length > 0 && (
          <Notice tone="attention" data-integrations-attention>
            <ul className="flex flex-col gap-1">
              {model.attention.map((r) => {
                const state = attentionText(r.attention, t)
                if (!state) return null
                return (
                  <li key={r.connection.id}>
                    <a
                      href={detailHref(r.connection.id)}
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
            {filteredDomains.active.map((sec) => {
              const missingBots = scope !== "mine" && !onlyAttention && !query.trim()
                ? providersMissingBot(sec.connectableProviders, sec.id)
                : []
              const showQuietRow = scope === "mine" && sec.id === "im" && !onlyAttention && !query.trim()
              const quietIdx = showQuietRow ? feishuQuietInsertIndex(sec.entries) : -1
              return (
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
                    {sec.entries.flatMap(({ resolved, linked, attention }, idx) => {
                      const c = resolved.connection
                      const name = c.name || c.handle
                      const row = (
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
                          sub={connectionSubline(resolved)}
                          onClick={() => go(detailHref(c.id, sec.id))}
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
                      return idx === quietIdx
                        ? [row, <FeishuPullQuietRow key="feishu-pull-quiet" indented />]
                        : [row]
                    })}
                    {showQuietRow && quietIdx < 0 && <FeishuPullQuietRow key="feishu-pull-quiet" />}
                    {missingBots.map((provider) => {
                      const href = `${baseHref}/${encodeURIComponent(provider.id)}`
                      return (
                        <Row
                          key={`add-bot-${provider.id}`}
                          controls
                          icon={<BotIcon className="size-4" aria-hidden />}
                          title={<span className="truncate font-medium">{t("integrations:view.addBotTitle", { provider: provider.name })}</span>}
                          sub={t("integrations:view.addBotSub")}
                          onClick={() => go(href)}
                          data-add-bot-provider={provider.id}
                        >
                          <Button
                            size="xs"
                            variant="outline"
                            onClick={(e) => {
                              e.stopPropagation()
                              go(href)
                            }}
                            data-add-bot-go={provider.id}
                          >
                            <PlusIcon className="size-3.5" aria-hidden />
                            {t("integrations:view.addBotAction")}
                          </Button>
                        </Row>
                      )
                    })}
                  </Group>
                  {sec.id === "repo" && repoExtra}
                </section>
              )
            })}
            {!repoInActive && !hasFilter && repoExtra}
            {scope === "mine" && !imInActive && !hasFilter && (
              <section data-domain-section="im" data-feishu-quiet-section>
                <div className="mb-1.5 flex items-center justify-between gap-2 px-1">
                  <SectionLabel className="mb-0">
                    <span className="inline-flex items-center gap-1.5">
                      <DomainGlyph domain="im" className="size-3.5" />
                      <span>{domainLabel("im")}</span>
                    </span>
                  </SectionLabel>
                </div>
                <Group>
                  <FeishuPullQuietRow />
                </Group>
              </section>
            )}

            {visiblePlugins.length > 0 && (
              <InstalledPluginsSection
                entries={visiblePlugins}
                owner={Boolean(plugins?.owner)}
                title={t("integrations:plugins.overviewSection")}
                showManageLink
                dataAttr="overview"
                onConnect={onConnectPlugin}
                onConfigureCompanion={onConfigureCompanion}
              />
            )}

            {filteredDomains.active.length === 0 && filteredDomains.unconnected.length === 0 && visiblePlugins.length === 0 && hasFilter && (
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
        ) : (() => {
          const showAccountQuietRow =
            scope === "mine" &&
            !onlyAttention &&
            !query.trim() &&
            (domainFilter === "all" || domainFilter === "im")
          const accountQuietIdx = showAccountQuietRow ? feishuQuietAccountInsertIndex(filteredAccounts) : -1
          return (
          <section data-account-list>
            {filteredAccounts.length > 0 ? (
              <Group>
                {filteredAccounts.flatMap((resolved, idx) => {
                  const c = resolved.connection
                  const name = c.name || c.handle
                  const linkedParts = (c.linked ?? [])
                    .filter((l) => l.count > 0)
                    .map((l) => formatLinkedCount(l, t))
                  const meta = [
                    connectionSubline(resolved),
                    resolved.domains.map((d) => domainLabel(d)).join(" · "),
                  ].filter(Boolean).join(" · ")
                  const row = (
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
                      onClick={() => go(detailHref(c.id))}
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
                  return idx === accountQuietIdx
                    ? [row, <FeishuPullQuietRow key="feishu-pull-quiet" indented />]
                    : [row]
                })}
                {showAccountQuietRow && accountQuietIdx < 0 && <FeishuPullQuietRow key="feishu-pull-quiet" />}
              </Group>
            ) : showAccountQuietRow ? (
              <Group data-feishu-quiet-section>
                <FeishuPullQuietRow />
              </Group>
            ) : visiblePlugins.length === 0 ? (
              <Empty
                title={t("integrations:view.noMatch")}
                action={hasFilter ? <Button size="sm" variant="outline" onClick={clearFilters}>{t("integrations:view.clearFilters")}</Button> : undefined}
              />
            ) : null}
            {visiblePlugins.length > 0 && (
              <div className={filteredAccounts.length > 0 ? "mt-6" : undefined}>
                <InstalledPluginsSection
                  entries={visiblePlugins}
                  owner={Boolean(plugins?.owner)}
                  title={t("integrations:plugins.overviewSection")}
                  showManageLink
                  dataAttr="overview"
                  onConnect={onConnectPlugin}
                  onConfigureCompanion={onConfigureCompanion}
                />
              </div>
            )}
          </section>
          )
        })()}
        {footerSlot}
      </div>
    </>
  )
  return embedded ? (
    <SettingsFrame title={title} sub={subNode} wsScope={wsScope} toolbar={toolbarNode} wide paneId={paneId}>
      {overviewBody}
    </SettingsFrame>
  ) : (
    <Page title={title} sub={subNode} toolbar={toolbarNode}>
      {overviewBody}
    </Page>
  )
}

function FeishuPullQuietRow({ indented = false }: { indented?: boolean }) {
  useShellStore()
  const t = useT()
  const access = settingEditAccess("quiet", { wsOwner: isWorkspaceOwner() })
  const quietSpec = settingSpec("quiet")
  const values = WORKSPACE_SETTING_VALUES.quiet as readonly string[]
  const raw = st.settings?.quiet
  const quietVal = raw && values.includes(raw) ? raw : WORKSPACE_SETTING_DEFAULTS.quiet
  const opts: [string, string][] = WORKSPACE_SETTING_VALUES.quiet.map((v) => [
    v,
    v === quietSpec.offValue ? t("manage:connections.pullQuietOff") : v,
  ])
  return (
    <Row
      className={cn("max-sm:flex-col max-sm:items-stretch max-sm:gap-2", indented && "pl-9.5!")}
      title={t("manage:connections.pullQuietTitle")}
      sub={
        <span className="flex flex-col gap-1">
          <span>
            <Trans
              t={t}
              i18nKey="manage:connections.pullQuietSub"
              components={{ a: <a href="#/settings/notify" className="steve-link" /> }}
            />
          </span>
          <ScopeHint
            kind={access.editable ? "ws" : "owner"}
            data-pull-quiet-owner-only={!access.editable ? "" : undefined}
          >
            {t(access.editable ? "manage:connections.pullQuietScope" : "manage:connections.pullQuietScopeOwnerOnly")}
          </ScopeHint>
        </span>
      }
      data-row="pull-quiet"
    >
      <SetSelect
        testId="settings-feishu-quiet"
        label={t("manage:connections.pullQuietTitle")}
        value={quietVal}
        disabled={!access.editable}
        title={!access.editable ? t("manage:settings.scopeWsOwnerOnly") : undefined}
        options={opts}
        onChange={(v) => { if (access.editable) setSetting({ quiet: v }) }}
      />
    </Row>
  )
}

function ConnectPickerDialog({ section, baseHref = "#/integrations", onClose }: { section: DomainSection; baseHref?: string; onClose: () => void }) {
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
                onClick={() => { onClose(); go(`${baseHref}/${encodeURIComponent(p.id)}`) }}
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

function InstalledPluginsSection({
  entries,
  owner,
  title,
  showManageLink,
  embedded = false,
  dataAttr,
  onConnect,
  onConfigureCompanion,
}: {
  entries: PluginEntry[]
  owner: boolean
  title?: string
  showManageLink?: boolean
  embedded?: boolean
  dataAttr: "overview" | "provider"
  onConnect: (entry: PluginEntry) => void
  onConfigureCompanion: (entry: PluginEntry) => void
}) {
  const t = useT()
  if (!entries.length) return null
  const sectionAttr = dataAttr === "overview" ? { "data-integrations-plugins": "" } : { "data-provider-plugins": "" }
  return (
    <section {...sectionAttr}>
      {!embedded && (
        <div className="mb-1.5 flex items-center justify-between gap-2 px-1">
          <SectionLabel className="mb-0">
            <span className="inline-flex items-center gap-1.5">
              <PlugIcon className="size-3.5" aria-hidden />
              <span>{title}</span>
              <span className="tabular-nums text-tertiary">{entries.length}</span>
            </span>
          </SectionLabel>
          {showManageLink && (
            <Button
              size="xs"
              variant="ghost"
              className="text-muted-foreground hover:text-foreground"
              onClick={() => go("#/settings/plugins")}
              data-integrations-manage-plugins
            >
              {t("integrations:plugins.managePlugins")}
              <ArrowUpRightIcon className="size-3.5" aria-hidden />
            </Button>
          )}
        </div>
      )}
      <Group>
        {entries.map((entry) => {
          const { store, plugin } = entry
          const inst = plugin.installed
          const name = resolvePluginText(plugin.name, lang()) || plugin.id
          const summary = resolvePluginText(plugin.summary, lang())
          const platformLabel =
            dataAttr === "overview"
              ? resolvePluginText(plugin.platform_name, lang()) || plugin.platform || ""
              : ""
          const comp = summarizeCompanion(plugin)
          const needsCompanion = isSharedCompanionUnconfigured(plugin)
          const subParts = [
            platformLabel,
            summary,
            needsCompanion && !owner
              ? t("integrations:plugins.companionNeededOtherHint")
              : !needsCompanion && plugin.connections.length > 0
                ? t("integrations:page.connectedN", { count: plugin.connections.length })
                : "",
          ].filter(Boolean)
          return (
            <Row
              key={pluginEntryKey(store.id, plugin.id)}
              controls
              icon={<ProviderGlyph id={plugin.platform ?? plugin.id} />}
              title={
                <span className="inline-flex min-w-0 flex-wrap items-center gap-1.5">
                  <span className="truncate font-medium">{name}</span>
                  {inst && <span className="font-mono type-footnote text-tertiary">v{inst.version}</span>}
                  {needsCompanion && (
                    <Badge tone="warning" dot data-plugin-needs-companion={plugin.id}>
                      {t("integrations:plugins.companionNeededBadge")}
                    </Badge>
                  )}
                  {!needsCompanion && comp?.needsAttention && (
                    <Badge
                      tone={comp.state === "stopped" ? "danger" : "warning"}
                      dot
                      data-plugin-companion-attention={plugin.id}
                    >
                      {t(`pages:plugins.stateShort.${comp.state === "waiting" ? "waiting" : "stopped"}`)}
                    </Badge>
                  )}
                </span>
              }
              sub={subParts.join(" · ")}
              data-integrations-plugin={plugin.id}
              data-integrations-plugin-store={store.id}
            >
              <div className="flex flex-wrap items-center justify-end gap-1.5">
                {needsCompanion && owner ? (
                  <Button
                    size="xs"
                    variant="default"
                    onClick={(ev) => {
                      ev.stopPropagation()
                      onConfigureCompanion(entry)
                    }}
                    data-integrations-plugin-companion={plugin.id}
                  >
                    <CpuIcon className="size-3.5" aria-hidden />
                    {t("pages:plugins.enableCompanion")}
                  </Button>
                ) : (
                  <Button
                    size="xs"
                    variant="outline"
                    onClick={(ev) => {
                      ev.stopPropagation()
                      onConnect(entry)
                    }}
                    data-integrations-plugin-connect={plugin.id}
                  >
                    <PlusIcon className="size-3.5" />
                    {t("integrations:view.add")}
                  </Button>
                )}
              </div>
            </Row>
          )
        })}
      </Group>
    </section>
  )
}

/* ═════════ provider setup & management page (#/integrations/:provider) ═════════ */
function ProviderView({
  p,
  x,
  plugins,
  pluginOwner,
  baseHref = "#/integrations",
  backLabel,
  embedded = false,
  paneId = "connections",
  onConnectPlugin,
  onConfigureCompanion,
  onDisconnect,
}: {
  p: IProvider
  x: Integrations
  plugins: PluginEntry[]
  pluginOwner: boolean
  baseHref?: string
  backLabel?: string
  embedded?: boolean
  paneId?: string
  onConnectPlugin: (entry: PluginEntry) => void
  onConfigureCompanion: (entry: PluginEntry) => void
  onDisconnect: (req: DisconnectRequest) => void
}) {
  const t = useT()
  const [dlg, setDlg] = useState<IAdapter | null>(null)
  const insts = installationsOf(x, p.id)
  const C = useHubQuery(
    ["integrations", "channels", p.id, p.connections.length],
    () => (p.connections.some((c) => c.capabilities.some((a) => a.area === "channel" && a.state !== "planned")) ? channelsApi.accounts() : Promise.resolve([])),
    { events: ["connection", "channel", "persona"], refetchOnVisible: true },
  )
  const chans = C.data ?? null
  const botIds = botAdapterIds(p.adapters)
  const selfIds = p.adapters.filter((a) => a.identity === "self").map((a) => a.id)
  const bots = p.connections.filter((c) => botIds.includes(c.adapter)).map((c) => {
    const raw = c.detail && "domain" in c.detail ? c.detail.domain : undefined
    const domain: "feishu" | "lark" | undefined = raw === "lark" ? "lark" : raw === "feishu" ? "feishu" : undefined
    return { id: c.id, name: c.name || c.handle, domain }
  })
  const layout = buildProviderIdentityLayout(p, insts, plugins, (entry) => entry.plugin.identities)
  const guide = p.id === "feishu"
    ? <FeishuGuide adapters={p.adapters} bots={bots} selfDone={p.connections.some((c) => selfIds.includes(c.adapter))} callbackUrls={x.callback_urls} bare={layout.split || insts.length > 0} />
    : <WaysIn p={p} onConnect={setDlg} bare={layout.split || insts.length > 0} />
  const back: [string, string] = [baseHref, backLabel ?? t("integrations:page.title")]
  const subNode = insts.length > 0 ? (
    <Meta>
      <span>{t(p.id === "feishu" ? "integrations:page.connectedApps" : "integrations:page.connectedN", { count: insts.length })}</span>
    </Meta>
  ) : undefined
  const body = (
    <>
      {dlg && <ConnectDialog adapter={asAdapter(dlg, p.id)} onClose={() => setDlg(null)} done={() => go(`${baseHref}/${encodeURIComponent(p.id)}`)} />}
      <div className="flex flex-col gap-8" data-provider-page={p.id}>
        {C.error && <p role="alert" className="type-callout text-destructive">{C.error.message}</p>}
        {layout.split ? (
          <>
            <section
              className="flex flex-col gap-4"
              data-provider-section="bot"
              data-bot-expanded={layout.expandBuiltInBotGuide ? "true" : "false"}
            >
              <SectionLabel className="mb-0">
                <span className="inline-flex items-center gap-1.5">
                  <BotIcon className="size-3.5" aria-hidden />
                  <span>{t("integrations:page.botSection", { provider: p.name })}</span>
                </span>
              </SectionLabel>
              {layout.botInstallations.length > 0 && (
                <div className="flex flex-col gap-6">
                  {layout.botInstallations.map((i) => <InstallationCard key={i.id} inst={i} p={p} chans={chans} onDisconnect={onDisconnect} />)}
                </div>
              )}
              {layout.botPlugins.length > 0 && (
                <InstalledPluginsSection
                  entries={layout.botPlugins}
                  owner={pluginOwner}
                  embedded
                  dataAttr="provider"
                  onConnect={onConnectPlugin}
                  onConfigureCompanion={onConfigureCompanion}
                />
              )}
              {layout.expandBuiltInBotGuide ? guide : (
                <Disclosure label={t("integrations:page.addAnotherBot")} data-add-another>
                  <div className="pt-3">{guide}</div>
                </Disclosure>
              )}
            </section>
            <section className="flex flex-col gap-4" data-provider-section="self">
              <div className="flex items-center justify-between gap-2 px-1">
                <SectionLabel className="mb-0">
                  <span className="inline-flex items-center gap-1.5">
                    <UserRoundIcon className="size-3.5" aria-hidden />
                    <span>{t(layout.selfPlugins.length > 0 ? "integrations:page.selfPluginSection" : "integrations:page.selfSection")}</span>
                  </span>
                </SectionLabel>
                {layout.selfPlugins.length > 0 && (
                  <Button
                    size="xs"
                    variant="ghost"
                    className="text-muted-foreground hover:text-foreground"
                    onClick={() => go("#/settings/plugins")}
                    data-integrations-manage-plugins
                  >
                    {t("integrations:plugins.managePlugins")}
                    <ArrowUpRightIcon className="size-3.5" aria-hidden />
                  </Button>
                )}
              </div>
              {layout.selfInstallations.length > 0 && (
                <div className="flex flex-col gap-6">
                  {layout.selfInstallations.map((i) => <InstallationCard key={i.id} inst={i} p={p} chans={chans} onDisconnect={onDisconnect} />)}
                </div>
              )}
              {layout.selfPlugins.length > 0 && (
                <InstalledPluginsSection
                  entries={layout.selfPlugins}
                  owner={pluginOwner}
                  embedded
                  dataAttr="provider"
                  onConnect={onConnectPlugin}
                  onConfigureCompanion={onConfigureCompanion}
                />
              )}
            </section>
            <Leftovers p={p} />
            {!insts.length && <WhatItDoes p={p} />}
          </>
        ) : (
          <>
            {insts.length > 0 && (
              <section>
                <SectionLabel>{t("integrations:page.connectedSection", { n: insts.length })}</SectionLabel>
                <div className="flex flex-col gap-6">
                  {insts.map((i) => <InstallationCard key={i.id} inst={i} p={p} chans={chans} onDisconnect={onDisconnect} />)}
                </div>
              </section>
            )}
            <Leftovers p={p} />
            {plugins.length > 0 && (
              <InstalledPluginsSection
                entries={plugins}
                owner={pluginOwner}
                title={t("integrations:plugins.providerSection")}
                showManageLink
                dataAttr="provider"
                onConnect={onConnectPlugin}
                onConfigureCompanion={onConfigureCompanion}
              />
            )}
            {insts.length ? (
              <Disclosure label={t(p.id === "feishu" ? "integrations:page.addAnotherApp" : "integrations:page.addAnother")} data-add-another>
                <div className="pt-3">{guide}</div>
              </Disclosure>
            ) : guide}
            {!insts.length && <WhatItDoes p={p} />}
          </>
        )}
      </div>
    </>
  )
  return embedded ? (
    <SettingsFrame title={p.name} back={back} sub={subNode} paneId={paneId}>{body}</SettingsFrame>
  ) : (
    <Page title={p.name} back={back} max={720} sub={subNode}>{body}</Page>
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
  const L = useHubQuery(["integrations", "leftovers"], () => cleanupApi.leftovers(), { events: ["connection", "space_cleanup"] })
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
