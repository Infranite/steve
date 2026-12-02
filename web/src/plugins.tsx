/* 设置 · 插件 (#/settings/plugins): calm 3-tab Hub plugin management — 已安装 (Installed),
 * 商店 (Store), 来源 (Sources).
 *
 * Plugins are Hub-scoped software (providers, storage/infra drivers, themes) managed by the
 * instance owner: installing, upgrading, rolling back, configuring shared bundled companion
 * daemons, and managing public/private plugin libraries. Connecting accounts and toggling
 * capabilities belong strictly to 接入 (#/integrations) and 账号 (#/accounts), never here.
 *
 * Data: GET /plugins & /plugins/themes (hub-rs steve-hub plugins/api.rs); accountsApi.accounts
 * only resolves names and links for the caller's existing connections. */
import { useEffect, useMemo, useState } from "react"
import {
  ArrowUpRightIcon,
  CalendarIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CircleAlertIcon,
  ContactRoundIcon,
  CpuIcon,
  DownloadIcon,
  ExternalLinkIcon,
  FileTextIcon,
  GitPullRequestIcon,
  HardDriveIcon,
  HistoryIcon,
  ListChecksIcon,
  LockIcon,
  MailIcon,
  MessagesSquareIcon,
  MoreHorizontalIcon,
  PaletteIcon,
  PlugIcon,
  RefreshCwIcon,
  RotateCcwIcon,
  SearchIcon,
  SlidersHorizontalIcon,
  TrashIcon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Badge } from "@/components/ui/badge"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet"
import { Card, CardContent, CardFooter, CardHeader } from "@/components/affect/card-clean"
import { Checkbox as AffectCheckbox } from "@/components/affect/checkbox-clean"
import { EmptyState } from "@/components/affect/empty-state-clean"
import { IntegrationRow, IntegrationSection, IntegrationSettings } from "@/components/affect/integration-settings-clean"
import { SegmentedControl, type SegmentOption } from "@/components/affect/segmented-control-clean"
import { go, Section, Panel, Row, Empty, Notice, Meta, StatusDot, Loading, Chevron } from "@/ui"
import { Unauthenticated } from "@/api"
import { accountsApi, type RAccount } from "@/api/accounts"
import {
  pluginsApi,
  type Plugin,
  type PluginConfigField,
  type PluginDomainId,
  type PluginLinkedSummary,
  type PluginState,
  type PluginStore,
  type PluginText,
  type PluginsView,
} from "@/api/plugins"
import { vaultApi } from "@/api/vault"
import { useBusy, report } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { toast } from "@/store"
import { t as tr, useT, lang } from "@/i18n"
import { ago, date } from "@/i18n/format"
import { syncPluginThemes, usePluginTheme } from "@/plugin-themes"
import {
  INSTALLED_BROWSE_THRESHOLD,
  INSTALLED_CARD_CAPABILITY_LIMIT,
  PLUGIN_UNSETTLED_POLL_MS,
  STORE_CARD_CAPABILITY_LIMIT,
  THEME_REFUSED_ERROR_LIMIT,
  availableFilterFacets,
  availableStoreDomains,
  canInstallPlugin,
  canSwitchVersion,
  canUpgradePlugin,
  capabilityRiskTone,
  collectAttentionItems,
  connectionDetailHref,
  countTabIndicators,
  domainsOfPlugin,
  filterInstalledEntries,
  filterStoreEntries,
  flattenStorePlugins,
  formatBytesCompact,
  groupInstalledByDomain,
  groupInstalledByKind,
  hasUnsettledRuntime,
  isAbnormalHealth,
  isAbnormalProcessState,
  latestChangelog,
  orderedStores,
  pluginDestination,
  pluginEntryKey,
  pluginHealth,
  pluginLinkedTotals,
  resolvePluginText,
  storeInstalledCount,
  summarizeCompanion,
  summarizeUninstallImpact,
  versionHistory,
  type CompanionSummary,
  type PluginCapabilityFacet,
  type PluginDomainGroupKey,
  type PluginEntry,
  type PluginHealthKind,
  type PluginInstalledGroupBy,
  type PluginKindFilter,
  type PluginKindGroupKey,
  type PluginTab,
} from "@/plugins-model"

/* the label and description are read when the settings list renders, so they follow the UI language */
export const PLUGINS_CAT = Object.defineProperties(["plugins", "", PlugIcon, ""], {
  1: { get: () => tr("manage:settings.catPlugins"), enumerable: true },
  3: { get: () => tr("manage:settings.catPluginsSub"), enumerable: true },
}) as [string, string, any, string]

const DOT: Record<PluginState, string> = { starting: "run", running: "done", waiting: "wait", stopped: "idle" }
const say = (x: PluginText | null | undefined) => resolvePluginText(x, lang())
const isTheme = (p: Plugin) => p.kind === "theme"
const kindIcon = (p: Plugin) => (isTheme(p) ? PaletteIcon : p.kind === "driver" ? HardDriveIcon : PlugIcon)
const kindKey = (p: Plugin) =>
  isTheme(p)
    ? "pages:plugins.kindTheme"
    : p.kind === "provider"
      ? "pages:plugins.kindProvider"
      : p.kind === "driver"
        ? "pages:plugins.kindDriver"
        : "pages:plugins.kindOther"
const groupLabelKey = (kind: PluginKindGroupKey) =>
  kind === "provider"
    ? "pages:plugins.groupProvider"
    : kind === "driver"
      ? "pages:plugins.groupDriver"
      : kind === "theme"
        ? "pages:plugins.groupTheme"
        : "pages:plugins.groupOther"
const nameOf = (p: Plugin) => say(p.name) || p.id
const storeName = (s: PluginStore) => say(s.name) || (s.official ? tr("pages:plugins.officialName") : s.id)
const accountOf = (mine: RAccount[], connection: string | null) =>
  connection ? mine.find((a) => a.connection?.id === connection) : undefined

const DOMAIN_ICONS: Record<PluginDomainId, typeof PlugIcon> = {
  im: MessagesSquareIcon,
  calendar: CalendarIcon,
  docs: FileTextIcon,
  directory: ContactRoundIcon,
  mail: MailIcon,
  repo: GitPullRequestIcon,
  tasks: ListChecksIcon,
}

function DomainGlyph({ domain, className = "size-3.5" }: { domain: PluginDomainId; className?: string }) {
  const Icon = DOMAIN_ICONS[domain] ?? PlugIcon
  return <Icon className={className} strokeWidth={1.6} aria-hidden />
}

function FacetGlyph({ facet, className = "size-3.5" }: { facet: Exclude<PluginCapabilityFacet, "all">; className?: string }) {
  if (facet === "driver") return <HardDriveIcon className={className} strokeWidth={1.6} aria-hidden />
  if (facet === "theme") return <PaletteIcon className={className} strokeWidth={1.6} aria-hidden />
  return <DomainGlyph domain={facet} className={className} />
}

function domainGroupLabel(key: PluginDomainGroupKey, t: ReturnType<typeof useT>): string {
  if (key === "driver") return t("pages:plugins.groupDriver")
  if (key === "theme") return t("pages:plugins.groupTheme")
  if (key === "other") return t("pages:plugins.groupOther")
  return t(`pages:plugins.domain.${key}`)
}

function formatLinked(link: PluginLinkedSummary, t: ReturnType<typeof useT>): string {
  let base: string
  switch (link.domain) {
    case "im":
      base = t("pages:plugins.linked.im", { count: link.count })
      break
    case "calendar":
      base = link.active !== undefined && link.active !== link.count
        ? t("pages:plugins.linked.calendarActive", { active: link.active, count: link.count })
        : t("pages:plugins.linked.calendar", { count: link.count })
      break
    case "repo":
      base = t("pages:plugins.linked.repo", { count: link.count })
      break
    case "mail":
      base = link.active && link.active > 0
        ? `${t("pages:plugins.linked.mail", { count: link.count })} · ${t("pages:plugins.linked.mailUnread", { count: link.active })}`
        : t("pages:plugins.linked.mail", { count: link.count })
      break
    case "directory":
      base = t("pages:plugins.linked.directory", { count: link.count })
      break
    default:
      base = String(link.count)
  }
  return link.errors && link.errors > 0
    ? `${base} · ${t("pages:plugins.linked.syncErrors", { count: link.errors })}`
    : base
}

type AbnormalHealthKey =
  | "pages:plugins.health.starting"
  | "pages:plugins.health.waiting"
  | "pages:plugins.health.stopped"
  | "pages:plugins.health.needsConfig"
  | "pages:plugins.health.refused"

function abnormalHealthBadgeSpec(health: PluginHealthKind, themeRefused: boolean): {
  tone: "info" | "warning" | "danger"
  live?: boolean
  key: AbnormalHealthKey
  code: string
} | null {
  if (!isAbnormalHealth(health, themeRefused)) return null
  if (themeRefused) return { tone: "warning", key: "pages:plugins.health.refused", code: "refused" }
  switch (health) {
    case "starting":
      return { tone: "info", live: true, key: "pages:plugins.health.starting", code: "starting" }
    case "waiting":
      return { tone: "warning", key: "pages:plugins.health.waiting", code: "waiting" }
    case "stopped":
      return { tone: "danger", key: "pages:plugins.health.stopped", code: "stopped" }
    case "needs_config":
      return { tone: "warning", key: "pages:plugins.health.needsConfig", code: "needs_config" }
    default:
      return null
  }
}

type ModalState =
  | { kind: "uninstall"; storeId: string; pluginId: string }
  | { kind: "companion"; storeId: string; pluginId: string }

export function PluginsSettingsPane() {
  const t = useT()
  const L = useHubQuery(
    ["plugins", "list"],
    async () => {
      const [v, mine] = await Promise.all([
        pluginsApi.list(),
        accountsApi.accounts({ scope: "mine" }).catch(() => [] as RAccount[]),
      ])
      return { v, mine }
    },
    { events: ["connection"] },
  )

  const [tab, setTab] = useState<PluginTab>("installed")
  const [detailRef, setDetailRef] = useState<{ storeId: string; pluginId: string } | null>(null)
  const [modal, setModal] = useState<ModalState | null>(null)
  const [refreshingAll, setRefreshingAll] = useState(false)

  /* Poll while any plugin process or bundled companion daemon is starting or backing off */
  const unsettled = !!L.data && hasUnsettledRuntime(L.data.v)
  const { reload } = L
  useEffect(() => {
    if (!unsettled) return
    const h = setInterval(() => void reload(), PLUGIN_UNSETTLED_POLL_MS)
    return () => clearInterval(h)
  }, [unsettled, reload])

  /* Re-sync client theme registry on open and after install/upgrade/rollback/uninstall */
  const changed = async () => {
    await reload()
    await syncPluginThemes().catch(report)
  }
  useEffect(() => {
    void syncPluginThemes().catch(report)
  }, [])

  if (L.loading) return <Loading />
  if (L.error || !L.data) {
    return (
      <div data-plugins-error>
        <Empty
          compact
          className="bg-muted/50"
          icon={<PlugIcon />}
          title={t("pages:plugins.loadFailed")}
          sub={L.error?.message ?? ""}
          action={
            <Button size="sm" variant="outline" onClick={() => void L.reload()} data-plugins-retry>
              {t("common:action.retry")}
            </Button>
          }
        />
      </div>
    )
  }

  const { v, mine } = L.data
  const all = flattenStorePlugins(v)
  const installed = all.filter((e) => Boolean(e.plugin.installed))
  const attention = collectAttentionItems(v)
  const counts = countTabIndicators(v)
  const hasAttention =
    attention.downConnections.length > 0 || attention.downCompanions.length > 0 || attention.failedStores.length > 0

  const findEntry = (ref: { storeId: string; pluginId: string } | null): PluginEntry | null =>
    ref ? all.find((e) => e.store.id === ref.storeId && e.plugin.id === ref.pluginId) ?? null : null
  const detailEntry = findEntry(detailRef)
  const modalEntry = modal ? findEntry({ storeId: modal.storeId, pluginId: modal.pluginId }) : null

  const refreshAllStores = async () => {
    if (refreshingAll) return
    setRefreshingAll(true)
    try {
      let failed = 0
      for (const s of v.stores) {
        const res = await pluginsApi.refresh(s.id).catch(() => null)
        if (!res || res.error) failed += 1
      }
      await reload()
      toast(
        failed === 0
          ? t("pages:plugins.refreshAllDone")
          : t("pages:plugins.refreshAllPartial", { count: failed }),
      )
    } catch (err) {
      report(err)
    } finally {
      setRefreshingAll(false)
    }
  }

  const tabOptions: SegmentOption<PluginTab>[] = [
    {
      value: "installed",
      label: t("pages:plugins.tabInstalled"),
      count: counts.installedCount,
      badge:
        counts.installedTroubles > 0 ? (
          <Badge tone="warning" size="sm" dot>
            {counts.installedTroubles}
          </Badge>
        ) : counts.updateCount > 0 ? (
          <Badge tone="info" size="sm">
            {t("pages:plugins.updatesBadge", { count: counts.updateCount })}
          </Badge>
        ) : undefined,
      data: { "data-plugins-tab": "installed" },
    },
    {
      value: "store",
      label: t("pages:plugins.tabStore"),
      count: counts.storeCount,
      data: { "data-plugins-tab": "store" },
    },
    {
      value: "sources",
      label: t("pages:plugins.tabSources"),
      count: counts.sourcesCount,
      badge:
        counts.sourcesTroubles > 0 ? (
          <Badge tone="warning" size="sm" dot>
            {counts.sourcesTroubles}
          </Badge>
        ) : undefined,
      data: { "data-plugins-tab": "sources" },
    },
  ]

  return (
    <div className="flex flex-col gap-6" data-plugins data-plugins-owner={v.owner} data-plugins-active-tab={tab}>
      {hasAttention && (
        <div className="flex flex-col gap-2" data-plugins-attention>
          {attention.downConnections.map(({ plugin, connection }) => {
            const acct = accountOf(mine, connection.connection)
            return (
              <Notice
                key={connection.instance}
                tone="attention"
                data-plugin-down={connection.instance}
                action={
                  <Button size="xs" variant="ghost" onClick={() => go(connectionDetailHref(connection.connection, acct?.id))}>
                    {t(connection.connection || acct ? "pages:plugins.toAccount" : "pages:plugins.toIntegrations")}
                  </Button>
                }
              >
                <span className="font-medium">
                  {connection.account_name || (acct ? acct.display_name || acct.handle : "")
                    ? `${nameOf(plugin)} · ${connection.account_name || acct?.display_name || acct?.handle}`
                    : nameOf(plugin)}
                </span>
                {t("pages:plugins.colon")}
                {t(`pages:plugins.state.${connection.status.state}`)}
              </Notice>
            )
          })}
          {attention.downCompanions.map(({ store, plugin, companion }) => (
            <Notice
              key={`comp-${store.id}-${plugin.id}-${companion.id}`}
              tone="attention"
              data-plugin-companion-down={`${plugin.id}:${companion.id}`}
              action={
                <Button
                  size="xs"
                  variant="ghost"
                  onClick={() => {
                    setTab("installed")
                    setDetailRef({ storeId: store.id, pluginId: plugin.id })
                  }}
                >
                  {t("pages:plugins.viewDetail")}
                </Button>
              }
            >
              <span className="font-medium">
                {nameOf(plugin)} · {t("pages:plugins.companionLabel")}
              </span>
              {t("pages:plugins.colon")}
              {t(`pages:plugins.state.${companion.state === "waiting" ? "waiting" : "stopped"}`)}
            </Notice>
          ))}
          {attention.failedStores.map((s) => (
            <Notice
              key={s.id}
              tone="attention"
              data-plugin-store-failed={s.id}
              action={
                tab !== "sources" ? (
                  <Button size="xs" variant="ghost" onClick={() => setTab("sources")}>
                    {t("pages:plugins.viewSources")}
                  </Button>
                ) : undefined
              }
            >
              {t("pages:plugins.storeFailed", { name: storeName(s) })}
            </Notice>
          ))}
        </div>
      )}

      <div className="flex flex-wrap items-center justify-between gap-2" data-plugins-nav>
        <SegmentedControl
          kind="tabs"
          variant="tray"
          size="md"
          value={tab}
          onChange={setTab}
          options={tabOptions}
          aria-label={t("pages:plugins.tabsAria")}
          data={{ "data-plugins-tabs": "" }}
        />
        {tab === "store" && v.owner && v.stores.length > 0 && (
          <Button
            size="sm"
            variant="ghost"
            className="text-muted-foreground"
            disabled={refreshingAll}
            onClick={() => void refreshAllStores()}
            data-store-refresh-all
          >
            {refreshingAll ? <Spinner className="size-3.5" /> : <RefreshCwIcon className="size-3.5" />}
            {t("pages:plugins.refreshStore")}
          </Button>
        )}
      </div>

      {tab === "installed" && (
        <InstalledTab
          v={v}
          installed={installed}
          mine={mine}
          changed={changed}
          onBrowseStore={() => setTab("store")}
          onOpenDetail={(e) => setDetailRef({ storeId: e.store.id, pluginId: e.plugin.id })}
          onRequestUninstall={(e) => setModal({ kind: "uninstall", storeId: e.store.id, pluginId: e.plugin.id })}
          onRequestCompanion={(e) => setModal({ kind: "companion", storeId: e.store.id, pluginId: e.plugin.id })}
        />
      )}

      {tab === "store" && (
        <StoreTab
          v={v}
          all={all}
          reload={reload}
          changed={changed}
          onOpenDetail={(e) => setDetailRef({ storeId: e.store.id, pluginId: e.plugin.id })}
          onOpenSources={() => setTab("sources")}
        />
      )}

      {tab === "sources" && <SourcesTab v={v} reload={reload} />}

      <PluginDetailSheet
        entry={detailEntry}
        v={v}
        mine={mine}
        onClose={() => setDetailRef(null)}
        changed={changed}
        onRequestUninstall={(e) => setModal({ kind: "uninstall", storeId: e.store.id, pluginId: e.plugin.id })}
        onRequestCompanion={(e) => setModal({ kind: "companion", storeId: e.store.id, pluginId: e.plugin.id })}
      />

      {modal?.kind === "uninstall" && modalEntry?.plugin.installed && (
        <UninstallDialog
          entry={modalEntry}
          mine={mine}
          onClose={() => setModal(null)}
          onDone={async () => {
            setModal(null)
            if (detailRef?.storeId === modalEntry.store.id && detailRef?.pluginId === modalEntry.plugin.id && !modalEntry.plugin.listed) {
              setDetailRef(null)
            }
            await changed()
          }}
        />
      )}

      {modal?.kind === "companion" && modalEntry?.plugin.installed?.companion && (
        <CompanionConfigDialog
          entry={modalEntry}
          onClose={() => setModal(null)}
          onDone={async () => {
            setModal(null)
            await reload()
          }}
        />
      )}
    </div>
  )
}

/* ═════════ Tab 1: Installed ═════════ */

function InstalledTab({
  v,
  installed,
  mine,
  changed,
  onBrowseStore,
  onOpenDetail,
  onRequestUninstall,
  onRequestCompanion,
}: {
  v: PluginsView
  installed: PluginEntry[]
  mine: RAccount[]
  changed: () => Promise<void>
  onBrowseStore: () => void
  onOpenDetail: (e: PluginEntry) => void
  onRequestUninstall: (e: PluginEntry) => void
  onRequestCompanion: (e: PluginEntry) => void
}) {
  const t = useT()
  const [query, setQuery] = useState("")
  const [facet, setFacet] = useState<PluginCapabilityFacet>("all")
  const [groupBy, setGroupBy] = useState<PluginInstalledGroupBy>("kind")

  const facets = useMemo(() => availableFilterFacets(installed), [installed])
  const facetLabels = useMemo<Partial<Record<Exclude<PluginCapabilityFacet, "all">, string>>>(() => {
    const out: Partial<Record<Exclude<PluginCapabilityFacet, "all">, string>> = {}
    for (const f of facets) out[f.id] = domainGroupLabel(f.id, t)
    return out
  }, [facets, t])

  const filtered = useMemo(
    () =>
      filterInstalledEntries(installed, {
        query,
        facet,
        locale: lang(),
        facetLabels,
      }),
    [installed, query, facet, facetLabels],
  )
  const kindGroups = useMemo(() => groupInstalledByKind(filtered), [filtered])
  const domainGroups = useMemo(() => groupInstalledByDomain(filtered), [filtered])

  const hasFilter = query.trim().length > 0 || facet !== "all"
  const showBrowse = installed.length >= INSTALLED_BROWSE_THRESHOLD

  const groupByOptions: SegmentOption<PluginInstalledGroupBy>[] = [
    { value: "kind", label: t("pages:plugins.groupByKind"), data: { "data-groupby-opt": "kind" } },
    { value: "domain", label: t("pages:plugins.groupByDomain"), data: { "data-groupby-opt": "domain" } },
  ]

  if (!installed.length) {
    return (
      <div data-plugins-installed>
        <EmptyState
          icon={<PlugIcon />}
          title={t("pages:plugins.emptyInstalledTitle")}
          text={t(v.owner ? "pages:plugins.noneOwner" : "pages:plugins.noneOther")}
          action={
            <Button size="sm" variant="outline" onClick={onBrowseStore} data-plugins-browse-store>
              {t("pages:plugins.browseStore")}
            </Button>
          }
          data-plugins-none
        />
      </div>
    )
  }

  return (
    <div className="flex flex-col gap-6" data-plugins-installed data-installed-groupby={groupBy}>
      {showBrowse && (
        <div className="flex flex-col gap-2.5" data-installed-browse>
          <div className="flex flex-wrap items-center gap-2">
            <Input
              className="min-w-[180px] flex-1"
              value={query}
              onChange={(ev) => setQuery(ev.target.value)}
              onClear={() => setQuery("")}
              clearable
              prefix={<SearchIcon className="size-3.5" />}
              placeholder={t("pages:plugins.searchPlaceholder")}
              aria-label={t("pages:plugins.searchPlaceholder")}
              data-installed-search
            />
            <SegmentedControl
              variant="tray"
              size="sm"
              value={groupBy}
              onChange={setGroupBy}
              options={groupByOptions}
              aria-label={t("pages:plugins.groupByAria")}
              data={{ "data-installed-groupby-toggle": "" }}
            />
          </div>

          {facets.length > 1 && (
            <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label={t("pages:plugins.filterDomainAria")} data-installed-domain-chips>
              <button
                type="button"
                onClick={() => setFacet("all")}
                className={
                  "inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 type-footnote transition-colors " +
                  (facet === "all"
                    ? "bg-foreground text-background font-medium"
                    : "bg-card text-muted-foreground shadow-[var(--lift)] hover:text-foreground")
                }
                data-installed-facet="all"
              >
                {t("pages:plugins.filterAll")}
              </button>
              {facets.map((f) => (
                <button
                  key={f.id}
                  type="button"
                  onClick={() => setFacet(f.id)}
                  className={
                    "inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 type-footnote transition-colors " +
                    (facet === f.id
                      ? "bg-foreground text-background font-medium"
                      : "bg-card text-muted-foreground shadow-[var(--lift)] hover:text-foreground")
                  }
                  data-installed-facet={f.id}
                >
                  <FacetGlyph facet={f.id} className="size-3.5" />
                  <span>{domainGroupLabel(f.id, t)}</span>
                  <span className="tabular-nums opacity-70">{f.count}</span>
                </button>
              ))}
            </div>
          )}
        </div>
      )}

      {filtered.length === 0 && hasFilter ? (
        <EmptyState
          icon={<SearchIcon />}
          title={t("pages:plugins.noMatchesTitle")}
          text={t("pages:plugins.noMatchesSub")}
          action={
            <Button
              size="sm"
              variant="outline"
              onClick={() => {
                setQuery("")
                setFacet("all")
              }}
              data-installed-reset-filters
            >
              {t("pages:plugins.resetFilters")}
            </Button>
          }
          data-installed-no-matches
        />
      ) : groupBy === "kind" ? (
        kindGroups.map((group) => (
          <Section
            key={group.kind}
            label={`${t(groupLabelKey(group.kind))} · ${group.entries.length}`}
            data-plugins-group={group.kind}
          >
            <div className="flex flex-col gap-3">
              {group.entries.map((entry) => (
                <InstalledCard
                  key={pluginEntryKey(entry.store.id, entry.plugin.id)}
                  entry={entry}
                  v={v}
                  mine={mine}
                  changed={changed}
                  onOpenDetail={() => onOpenDetail(entry)}
                  onRequestUninstall={() => onRequestUninstall(entry)}
                  onRequestCompanion={() => onRequestCompanion(entry)}
                />
              ))}
            </div>
          </Section>
        ))
      ) : (
        domainGroups.map((group) => (
          <Section
            key={group.key}
            label={`${domainGroupLabel(group.key, t)} · ${group.entries.length}`}
            data-plugins-domain-group={group.key}
          >
            <div className="flex flex-col gap-3">
              {group.entries.map((entry) => (
                <InstalledCard
                  key={`${group.key}:${pluginEntryKey(entry.store.id, entry.plugin.id)}`}
                  entry={entry}
                  v={v}
                  mine={mine}
                  changed={changed}
                  onOpenDetail={() => onOpenDetail(entry)}
                  onRequestUninstall={() => onRequestUninstall(entry)}
                  onRequestCompanion={() => onRequestCompanion(entry)}
                />
              ))}
            </div>
          </Section>
        ))
      )}
    </div>
  )
}

function InstalledCard({
  entry,
  v,
  mine,
  changed,
  onOpenDetail,
  onRequestUninstall,
  onRequestCompanion,
}: {
  entry: PluginEntry
  v: PluginsView
  mine: RAccount[]
  changed: () => Promise<void>
  onOpenDetail: () => void
  onRequestUninstall: () => void
  onRequestCompanion: () => void
}) {
  const t = useT()
  const { store: s, plugin: p } = entry
  const inst = p.installed!
  const [busy, setBusy] = useState(false)
  const [actionErr, setActionErr] = useState("")
  const name = nameOf(p)
  const I = kindIcon(p)
  const canUpdate = canUpgradePlugin(p, v.owner)
  const themeState = usePluginTheme(s.id, p.id)
  const themeRefused = isTheme(p) && Boolean(themeState?.errors)
  const rawHealth = pluginHealth(p)
  const abnormalBadge = abnormalHealthBadgeSpec(rawHealth, themeRefused)
  const companion = summarizeCompanion(p)
  const changelog = latestChangelog(p, lang())
  const caps = p.capabilities ?? []
  const domains = domainsOfPlugin(p)
  const linkedTotals = pluginLinkedTotals(p)
  const privateBytes = inst.private_data_bytes ?? 0

  const runUpgrade = async () => {
    setBusy(true)
    setActionErr("")
    try {
      await pluginsApi.install(s.id, p.id)
      toast(t("pages:plugins.updated", { name }))
      await changed()
    } catch (err) {
      if (err instanceof Unauthenticated) report(err)
      else setActionErr((err as Error).message)
    } finally {
      setBusy(false)
    }
  }

  const runQuickRollback = async () => {
    if (!inst.previous_version) return
    setBusy(true)
    setActionErr("")
    try {
      await pluginsApi.rollback(s.id, p.id)
      toast(t("pages:plugins.rolledBack", { name, version: inst.previous_version }))
      await changed()
    } catch (err) {
      if (err instanceof Unauthenticated) report(err)
      else setActionErr((err as Error).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <IntegrationSettings
      name={name}
      logo={<I className="size-5" />}
      data-plugin={p.id}
      data-plugin-installed={inst.version}
      data-plugin-update={p.update}
      data-plugin-kind={p.kind}
      badge={
        abnormalBadge ? (
          <Badge
            tone={abnormalBadge.tone}
            size="sm"
            dot
            live={abnormalBadge.live}
            data-plugin-health={abnormalBadge.code}
          >
            {t(abnormalBadge.key)}
          </Badge>
        ) : undefined
      }
      meta={
        <Meta one>
          <span className="font-mono" data-plugin-version>
            v{inst.version}
          </span>
          <span className="truncate">{t("pages:plugins.from", { name: storeName(s) })}</span>
          {p.homepage && /^https?:\/\//.test(p.homepage) && (
            <a
              href={p.homepage}
              target="_blank"
              rel="noreferrer"
              className="inline-flex items-center gap-0.5 hover:text-foreground hover:underline"
              data-plugin-homepage
            >
              {t("pages:plugins.homepage")}
              <ExternalLinkIcon className="size-3" aria-hidden />
            </a>
          )}
        </Meta>
      }
      aside={
        <span className="flex shrink-0 items-center gap-1">
          <Button size="sm" variant="ghost" className="text-muted-foreground" onClick={onOpenDetail} data-plugin-detail>
            {t("pages:plugins.viewDetail")}
          </Button>
          {v.owner && (
            <DropdownMenu>
              <DropdownMenuTrigger
                render={
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    className="text-muted-foreground"
                    aria-label={t("pages:plugins.more", { name })}
                    data-plugin-more
                  />
                }
              >
                <MoreHorizontalIcon />
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="min-w-44">
                <DropdownMenuItem onClick={onOpenDetail} data-plugin-menu-detail>
                  <HistoryIcon />
                  {t("pages:plugins.detailsAndVersions")}
                </DropdownMenuItem>
                {inst.companion?.scope === "shared" && (
                  <DropdownMenuItem onClick={onRequestCompanion} data-plugin-companion-config>
                    <SlidersHorizontalIcon />
                    {t(inst.companion.configured ? "pages:plugins.reconfigureCompanion" : "pages:plugins.configureCompanion")}
                  </DropdownMenuItem>
                )}
                {inst.previous_version && (
                  <DropdownMenuItem disabled={busy} onClick={() => void runQuickRollback()} data-plugin-rollback-quick>
                    <RotateCcwIcon />
                    {t("pages:plugins.rollbackTo", { version: inst.previous_version })}
                  </DropdownMenuItem>
                )}
                <DropdownMenuSeparator />
                <DropdownMenuItem variant="destructive" onClick={onRequestUninstall} data-plugin-uninstall>
                  <TrashIcon />
                  {t("pages:plugins.uninstall")}
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          )}
        </span>
      }
    >
      <IntegrationSection>
        <p className="type-callout text-muted-foreground" data-plugin-summary>
          {say(p.summary)}
        </p>

        {(caps.length > 0 || domains.length > 0) && (
          <div className="flex flex-wrap items-center gap-1.5" data-plugin-card-capabilities>
            {caps.length > 0 ? (
              <>
                {caps.slice(0, INSTALLED_CARD_CAPABILITY_LIMIT).map((cap) => (
                  <Badge key={cap.id} tone={capabilityRiskTone(cap.risk)} size="sm" data-plugin-cap={cap.id}>
                    {say(cap.label) || cap.id}
                  </Badge>
                ))}
                {caps.length > INSTALLED_CARD_CAPABILITY_LIMIT && (
                  <span className="type-footnote text-muted-foreground">
                    +{caps.length - INSTALLED_CARD_CAPABILITY_LIMIT}
                  </span>
                )}
              </>
            ) : (
              domains.map((d) => (
                <Badge key={d} variant="secondary" size="sm" data-plugin-domain-tag={d}>
                  {t(`pages:plugins.domain.${d}`)}
                </Badge>
              ))
            )}
          </div>
        )}

        {!p.listed && (
          <p className="type-footnote text-attention" data-plugin-why="unlisted">
            {t("pages:plugins.unlisted")}
          </p>
        )}

        {canUpdate && (
          <IntegrationRow
            title={t("pages:plugins.updateTo", { version: p.version })}
            hint={changelog || t("pages:plugins.updateFrom", { version: inst.version })}
            data-plugin-update-row
          >
            <Button size="sm" variant="outline" disabled={busy} onClick={() => void runUpgrade()} data-plugin-install>
              {busy ? <Spinner className="size-3.5" /> : <DownloadIcon />}
              {t("pages:plugins.update")}
            </Button>
          </IntegrationRow>
        )}

        {actionErr && (
          <pre
            className="max-h-40 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-mono type-footnote text-destructive"
            role="alert"
            data-plugin-action-error
          >
            {actionErr}
          </pre>
        )}

        {companion && (
          <CompanionRow
            companion={companion}
            owner={v.owner}
            onConfigure={companion.scope === "shared" ? onRequestCompanion : undefined}
          />
        )}

        {isTheme(p) ? (
          <ThemeState s={s} p={p} />
        ) : p.kind === "driver" ? (
          <DriverState p={p} privateBytes={privateBytes} />
        ) : (
          <ProviderConnections p={p} mine={mine} linkedTotals={linkedTotals} privateBytes={privateBytes} />
        )}
      </IntegrationSection>
    </IntegrationSettings>
  )
}

function CompanionRow({
  companion,
  owner,
  onConfigure,
}: {
  companion: CompanionSummary
  owner: boolean
  onConfigure?: () => void
}) {
  const t = useT()
  const scopeLabel = t(
    companion.scope === "shared" ? "pages:plugins.companionScopeShared" : "pages:plugins.companionScopePerInstance",
  )
  const hint =
    companion.state === "unconfigured" ? (
      <span className="inline-flex items-center gap-1.5 text-attention">
        <StatusDot s="wait" />
        {t(owner ? "pages:plugins.companionUnconfiguredOwner" : "pages:plugins.companionUnconfiguredOther")}
      </span>
    ) : companion.state === "per_instance" || companion.state === "running" ? undefined : (
      <span className="inline-flex flex-wrap items-center gap-1.5">
        <StatusDot s={DOT[companion.state] ?? "idle"} />
        <span>{t(`pages:plugins.state.${companion.state}`)}</span>
        {companion.pid != null && <span className="font-mono text-tertiary">PID {companion.pid}</span>}
      </span>
    )

  return (
    <div className="flex flex-col gap-1" data-plugin-companion={companion.id} data-companion-state={companion.state}>
      <IntegrationRow
        title={
          <span className="inline-flex flex-wrap items-center gap-1.5">
            <CpuIcon className="size-3.5 text-muted-foreground" aria-hidden />
            <span>{t("pages:plugins.companionLabel")}</span>
            <span className="font-mono type-footnote text-muted-foreground">{companion.id}</span>
            <span className="type-footnote text-tertiary">· {scopeLabel}</span>
          </span>
        }
        hint={hint}
      >
        {owner && onConfigure && (
          <Button size="xs" variant="outline" onClick={onConfigure} data-plugin-companion-configure>
            {t(companion.configured ? "pages:plugins.reconfigure" : "pages:plugins.configure")}
          </Button>
        )}
      </IntegrationRow>
      {companion.error && (
        <pre
          className="max-h-36 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-attention/10 px-3 py-2 font-mono type-footnote text-foreground/85"
          data-companion-error
        >
          {companion.error}
        </pre>
      )}
    </div>
  )
}

function ProviderConnections({
  p,
  mine,
  linkedTotals,
  privateBytes,
}: {
  p: Plugin
  mine: RAccount[]
  linkedTotals: PluginLinkedSummary[]
  privateBytes: number
}) {
  const t = useT()
  return (
    <div className="flex flex-col gap-1" data-plugin-connections={p.connections.length}>
      <div
        className="flex flex-wrap items-center justify-between gap-2 rounded-lg bg-muted/40 px-3 py-2"
        data-plugin-card-linked
      >
        <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 type-footnote">
          <span className="font-medium text-foreground" data-plugin-conn-count>
            {p.connections.length > 0
              ? t("pages:plugins.connectionsCount", { count: p.connections.length })
              : t("pages:plugins.noActiveConnections")}
          </span>
          {linkedTotals.map((link) => (
            <a
              key={link.domain}
              href={link.href}
              className={
                "inline-flex items-center gap-0.5 hover:underline " +
                (link.errors ? "text-attention" : "text-blue")
              }
              data-plugin-linked-item={link.domain}
            >
              <span>{formatLinked(link, t)}</span>
              <ArrowUpRightIcon className="size-3" aria-hidden />
            </a>
          ))}
          {privateBytes > 0 && (
            <span className="text-muted-foreground tabular-nums" data-plugin-private-data>
              {t("pages:plugins.privateData", { size: formatBytesCompact(privateBytes) })}
            </span>
          )}
        </div>
        <Button
          size="xs"
          variant={p.connections.length === 0 ? "outline" : "ghost"}
          className={p.connections.length > 0 ? "text-muted-foreground" : undefined}
          onClick={() => go("#/integrations")}
          data-plugin-destination="integrations"
        >
          {t("pages:plugins.toIntegrations")}
          <ArrowUpRightIcon className="size-3.5" aria-hidden />
        </Button>
      </div>

      {p.connections.map((c) => {
        const acct = accountOf(mine, c.connection)
        const err = c.status.error || c.companion_status?.error
        const connLabel = c.account_name || (acct ? acct.display_name || acct.handle : "") || t("pages:plugins.myConnection")
        /* Only repeat per-connection linked counts when a plugin carries multiple connections;
         * for a single connection the summary bar directly above already displays its linked items. */
        const connLinked =
          p.connections.length > 1
            ? (c.linked ?? []).filter((l) => l.count > 0 || (l.errors ?? 0) > 0)
            : []
        const connAbnormal = isAbnormalProcessState(c.status.state)
        const compAbnormal = Boolean(c.companion_status && isAbnormalProcessState(c.companion_status.state))
        const hasHint = connLinked.length > 0 || connAbnormal || compAbnormal
        return (
          <div
            key={c.instance}
            className="flex flex-col gap-1"
            data-plugin-connection={c.instance}
            data-connection-state={c.status.state}
          >
            <IntegrationRow
              title={connLabel}
              hint={
                hasHint ? (
                  <span className="inline-flex flex-wrap items-center gap-x-2 gap-y-1">
                    {connLinked.length > 0 && (
                      <span className="text-muted-foreground">
                        {connLinked.map((l) => formatLinked(l, t)).join(" · ")}
                      </span>
                    )}
                    {connAbnormal && (
                      <span className="inline-flex items-center gap-1.5 text-attention">
                        <StatusDot s={DOT[c.status.state] ?? "idle"} />
                        <span>{t(`pages:plugins.state.${DOT[c.status.state] ? c.status.state : "stopped"}`)}</span>
                      </span>
                    )}
                    {compAbnormal && c.companion_status && (
                      <Badge
                        tone={c.companion_status.state === "waiting" ? "warning" : "neutral"}
                        size="sm"
                      >
                        {t("pages:plugins.companionShort")}: {t(`pages:plugins.stateShort.${c.companion_status.state}`)}
                      </Badge>
                    )}
                  </span>
                ) : undefined
              }
            >
              <Button
                size="xs"
                variant="ghost"
                className="text-muted-foreground"
                onClick={() => go(connectionDetailHref(c.connection, acct?.id))}
                data-plugin-connection-open
              >
                {t("pages:plugins.manage")}
                <Chevron />
              </Button>
            </IntegrationRow>
            {err && (
              <pre
                className="max-h-40 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-attention/10 px-3 py-2 font-mono type-footnote text-foreground/85"
                data-connection-error
              >
                {err}
              </pre>
            )}
          </div>
        )
      })}
    </div>
  )
}

function DriverState({ p, privateBytes }: { p: Plugin; privateBytes: number }) {
  const t = useT()
  const dest = pluginDestination(p)
  if (!dest && privateBytes === 0) return null
  return (
    <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg bg-muted/40 px-3 py-2">
      <span className="type-footnote text-muted-foreground tabular-nums">
        {privateBytes > 0 ? t("pages:plugins.privateData", { size: formatBytesCompact(privateBytes) }) : ""}
      </span>
      {dest && (
        <Button size="xs" variant="outline" onClick={() => go(dest.href)} data-plugin-destination={dest.kind}>
          {t("pages:plugins.toData")}
          <ArrowUpRightIcon className="size-3.5" aria-hidden />
        </Button>
      )}
    </div>
  )
}

/** a theme plugin on this client: registered (and chosen in 外观), or refused with the reasons */
function ThemeState({ s, p }: { s: PluginStore; p: Plugin }) {
  const t = useT()
  const st = usePluginTheme(s.id, p.id)
  if (st?.errors) {
    return (
      <div className="flex items-start gap-2 rounded-lg bg-attention/10 px-3 py-2 type-footnote" data-plugin-theme="refused">
        <CircleAlertIcon className="mt-0.5 size-3.5 shrink-0 text-attention" aria-hidden />
        <span className="min-w-0">
          <span className="font-medium">{t("pages:plugins.themeRefused")}</span>{" "}
          <span className="break-words text-muted-foreground">
            {st.errors.slice(0, THEME_REFUSED_ERROR_LIMIT).join("; ")}
          </span>
        </span>
      </div>
    )
  }
  return (
    <div className="flex items-center justify-end" data-plugin-theme={st?.id ?? "pending"}>
      <Button size="xs" variant="outline" onClick={() => go("#/settings/look")} data-plugin-theme-open>
        {t("pages:plugins.themeOpen")}
        <ArrowUpRightIcon className="size-3.5" aria-hidden />
      </Button>
    </div>
  )
}

/* ═════════ Tab 2: Store ═════════ */

function StoreTab({
  v,
  all,
  reload,
  changed,
  onOpenDetail,
  onOpenSources,
}: {
  v: PluginsView
  all: PluginEntry[]
  reload: () => Promise<void>
  changed: () => Promise<void>
  onOpenDetail: (e: PluginEntry) => void
  onOpenSources: () => void
}) {
  const t = useT()
  const [query, setQuery] = useState("")
  const [kindFilter, setKindFilter] = useState<PluginKindFilter>("all")
  const [domainFilter, setDomainFilter] = useState<PluginDomainId | "all">("all")
  const [storeFilter, setStoreFilter] = useState<string>("all")
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({})

  const stores = useMemo(() => orderedStores(v.stores), [v.stores])
  const storeDomains = useMemo(() => availableStoreDomains(all), [all])
  const domainLabels = useMemo<Partial<Record<PluginDomainId, string>>>(() => {
    const out: Partial<Record<PluginDomainId, string>> = {}
    for (const d of storeDomains) out[d.id] = t(`pages:plugins.domain.${d.id}`)
    return out
  }, [storeDomains, t])

  const filtered = useMemo(
    () =>
      filterStoreEntries(all, {
        query,
        kind: kindFilter,
        domain: domainFilter,
        storeId: storeFilter === "all" ? null : storeFilter,
        locale: lang(),
        domainLabels,
      }),
    [all, query, kindFilter, domainFilter, storeFilter, domainLabels],
  )
  const hasFilter = query.trim().length > 0 || kindFilter !== "all" || domainFilter !== "all" || storeFilter !== "all"

  const kindOptions: SegmentOption<PluginKindFilter>[] = [
    { value: "all", label: t("pages:plugins.filterAll"), data: { "data-store-filter": "all" } },
    { value: "provider", label: t("pages:plugins.kindProvider"), data: { "data-store-filter": "provider" } },
    { value: "driver", label: t("pages:plugins.kindDriver"), data: { "data-store-filter": "driver" } },
    { value: "theme", label: t("pages:plugins.kindTheme"), data: { "data-store-filter": "theme" } },
  ]

  const onKindChange = (next: PluginKindFilter) => {
    setKindFilter(next)
    if (next === "driver" || next === "theme") setDomainFilter("all")
  }

  if (!stores.length) {
    return (
      <div data-plugins-store>
        <EmptyState
          icon={<PlugIcon />}
          title={t("pages:plugins.empty")}
          text={t(v.owner ? "pages:plugins.emptyOwner" : "pages:plugins.emptyOther")}
          action={
            v.owner ? (
              <Button size="sm" variant="outline" onClick={onOpenSources} data-plugins-open-sources>
                {t("pages:plugins.manageSources")}
              </Button>
            ) : undefined
          }
        />
      </div>
    )
  }

  const visibleStores = stores.filter((s) => storeFilter === "all" || s.id === storeFilter)
  const toggleStore = (id: string) => setCollapsed((prev) => ({ ...prev, [id]: !prev[id] }))
  const showDomainChips = storeDomains.length > 0 && kindFilter !== "driver" && kindFilter !== "theme"

  return (
    <div className="flex flex-col gap-5" data-plugins-store>
      <div className="flex flex-col gap-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <Input
            className="min-w-[180px] flex-1"
            value={query}
            onChange={(ev) => setQuery(ev.target.value)}
            onClear={() => setQuery("")}
            clearable
            prefix={<SearchIcon className="size-3.5" />}
            placeholder={t("pages:plugins.searchPlaceholder")}
            aria-label={t("pages:plugins.searchPlaceholder")}
            data-plugins-search
          />
          {stores.length > 1 && (
            <Select value={storeFilter} onValueChange={(val) => setStoreFilter(val ?? "all")}>
              <SelectTrigger className="min-w-36" aria-label={t("pages:plugins.filterStore")} data-plugins-store-filter>
                <SelectValue placeholder={t("pages:plugins.allSources")} />
              </SelectTrigger>
              <SelectContent align="end">
                <SelectItem value="all">{t("pages:plugins.allSources")}</SelectItem>
                {stores.map((s) => (
                  <SelectItem key={s.id} value={s.id}>
                    {storeName(s)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
        </div>

        <div className="flex flex-wrap items-center justify-between gap-2">
          <SegmentedControl
            variant="buttons"
            size="sm"
            value={kindFilter}
            onChange={onKindChange}
            options={kindOptions}
            aria-label={t("pages:plugins.filterKindAria")}
            data={{ "data-plugins-kind-filter": "" }}
          />
          <span className="type-footnote text-muted-foreground" data-plugins-store-summary>
            {t("pages:plugins.storeCatalogSummary", { count: filtered.length })}
          </span>
        </div>

        {showDomainChips && (
          <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label={t("pages:plugins.filterDomainAria")} data-store-domain-chips>
            <button
              type="button"
              onClick={() => setDomainFilter("all")}
              className={
                "inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 type-footnote transition-colors " +
                (domainFilter === "all"
                  ? "bg-foreground text-background font-medium"
                  : "bg-card text-muted-foreground shadow-[var(--lift)] hover:text-foreground")
              }
              data-store-domain="all"
            >
              {t("pages:plugins.filterAll")}
            </button>
            {storeDomains.map((d) => (
              <button
                key={d.id}
                type="button"
                onClick={() => setDomainFilter(d.id)}
                className={
                  "inline-flex h-7 items-center gap-1.5 rounded-full px-2.5 type-footnote transition-colors " +
                  (domainFilter === d.id
                    ? "bg-foreground text-background font-medium"
                    : "bg-card text-muted-foreground shadow-[var(--lift)] hover:text-foreground")
                }
                data-store-domain={d.id}
              >
                <DomainGlyph domain={d.id} className="size-3.5" />
                <span>{t(`pages:plugins.domain.${d.id}`)}</span>
                <span className="tabular-nums opacity-70">{d.count}</span>
              </button>
            ))}
          </div>
        )}
      </div>

      {!v.owner && <p className="type-footnote text-muted-foreground">{t("pages:plugins.ownerOnly")}</p>}

      {visibleStores.map((s) => {
        const entries = filtered.filter((e) => e.store.id === s.id)
        const unread = s.checked == null
        /* Hide empty stores when actively filtering, unless it's the only selected store */
        if (hasFilter && !entries.length && storeFilter === "all") return null
        /* Official library and all stores default expanded for immediate browsing */
        const isOpen = !collapsed[s.id]
        const listedCount = s.plugins.filter((p) => p.listed).length

        return (
          <section
            key={s.id}
            className="flex flex-col gap-3"
            data-store-catalog={s.id}
            data-store-expanded={isOpen}
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <button
                type="button"
                aria-expanded={isOpen}
                onClick={() => toggleStore(s.id)}
                className="inline-flex min-w-0 items-center gap-1.5 text-left type-callout font-medium text-foreground hover:opacity-80"
                data-store-toggle={s.id}
              >
                {isOpen ? (
                  <ChevronDownIcon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
                ) : (
                  <ChevronRightIcon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
                )}
                <span className="truncate">{storeName(s)}</span>
                {s.official && (
                  <Badge tone="info" size="sm" data-store-official>
                    {t("pages:plugins.official")}
                  </Badge>
                )}
                {s.private && (
                  <Badge variant="secondary" size="sm" icon={<LockIcon className="size-3" />} data-store-private>
                    {t("pages:plugins.privateStore")}
                  </Badge>
                )}
                <Badge variant="secondary" size="sm" data-store-plugin-count>
                  {t("pages:plugins.count", { count: hasFilter ? entries.length : listedCount })}
                </Badge>
              </button>
              <span className="type-footnote text-muted-foreground">
                {unread ? t("pages:plugins.neverRead") : t("pages:plugins.readAt", { when: ago(s.checked!) })}
              </span>
            </div>

            {isOpen && (
              <>
                {unread && <UnreadStore s={s} owner={v.owner} reload={reload} />}
                {entries.length > 0 && (
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    {entries.map((entry) => (
                      <StorePluginCard
                        key={pluginEntryKey(entry.store.id, entry.plugin.id)}
                        entry={entry}
                        v={v}
                        changed={changed}
                        onOpenDetail={() => onOpenDetail(entry)}
                      />
                    ))}
                  </div>
                )}
                {!unread && !entries.length && !hasFilter && (
                  <p className="rounded-lg bg-muted/40 px-3 py-2.5 type-footnote text-muted-foreground">
                    {t("pages:plugins.storeHasNoPlugins")}
                  </p>
                )}
              </>
            )}
          </section>
        )
      })}

      {hasFilter && filtered.length === 0 && (
        <EmptyState
          icon={<SearchIcon />}
          title={t("pages:plugins.noMatchesTitle")}
          text={t("pages:plugins.noMatchesSub")}
          action={
            <Button
              size="sm"
              variant="outline"
              onClick={() => {
                setQuery("")
                setKindFilter("all")
                setDomainFilter("all")
                setStoreFilter("all")
              }}
              data-plugins-reset-filters
            >
              {t("pages:plugins.resetFilters")}
            </Button>
          }
          data-plugins-no-matches
        />
      )}
    </div>
  )
}

function StorePluginCard({
  entry,
  v,
  changed,
  onOpenDetail,
}: {
  entry: PluginEntry
  v: PluginsView
  changed: () => Promise<void>
  onOpenDetail: () => void
}) {
  const t = useT()
  const { store: s, plugin: p } = entry
  const [busy, act] = useBusy()
  const name = nameOf(p)
  const I = kindIcon(p)
  const why = p.unsupported
    ? t("pages:plugins.needsNewer")
    : !p.available
      ? t("pages:plugins.noBuild", { target: v.target })
      : ""
  const canInstall = canInstallPlugin(p, v.owner)
  const canUpdate = canUpgradePlugin(p, v.owner)
  const caps = p.capabilities ?? []
  const domains = domainsOfPlugin(p)
  const note = latestChangelog(p, lang())
  const latestVer = p.latest || p.version

  const installOrUpdate = async () => {
    const label = p.installed ? t("pages:plugins.updated", { name }) : t("pages:plugins.installed", { name })
    if (await act(() => pluginsApi.install(s.id, p.id), label)) await changed()
  }

  return (
    <Card
      as="article"
      interactive
      data-plugin={p.id}
      data-plugin-installed={p.installed?.version ?? ""}
      data-plugin-kind={p.kind}
    >
      <CardHeader
        icon={
          <span className="grid size-8 place-items-center rounded-lg bg-muted text-muted-foreground">
            <I className="size-4" aria-hidden />
          </span>
        }
        title={
          <button type="button" onClick={onOpenDetail} className="text-left" data-plugin-open>
            {name}
          </button>
        }
        description={
          <span className="mt-1 flex flex-wrap items-center gap-1">
            {caps.length === 0 && domains.length === 0 && (
              <Badge variant="secondary" size="sm">
                {t(kindKey(p), { kind: p.kind })}
              </Badge>
            )}
            {p.installed ? (
              canUpdate ? (
                <Badge tone="warning" size="sm">
                  {t("pages:plugins.upgradable", { version: latestVer })}
                </Badge>
              ) : (
                <Badge variant="secondary" size="sm">
                  {t("pages:plugins.badgeInstalled")}
                </Badge>
              )
            ) : null}
            {(p.has_companion || p.installed?.has_companion) && (
              <Badge variant="secondary" size="sm" icon={<CpuIcon className="size-3" />}>
                {t("pages:plugins.companionShort")}
              </Badge>
            )}
          </span>
        }
      />

      <CardContent className="flex flex-1 flex-col gap-2">
        <p className="line-clamp-2 type-callout text-muted-foreground" data-plugin-summary>
          {say(p.summary)}
        </p>
        {(caps.length > 0 || domains.length > 0) && (
          <div className="flex flex-wrap items-center gap-1" data-store-card-capabilities>
            {caps.length > 0 ? (
              <>
                {caps.slice(0, STORE_CARD_CAPABILITY_LIMIT).map((c) => (
                  <Badge key={c.id} tone={capabilityRiskTone(c.risk)} size="sm">
                    {say(c.label) || c.id}
                  </Badge>
                ))}
                {caps.length > STORE_CARD_CAPABILITY_LIMIT && (
                  <span className="type-footnote text-muted-foreground">
                    +{caps.length - STORE_CARD_CAPABILITY_LIMIT}
                  </span>
                )}
              </>
            ) : (
              domains.map((d) => (
                <Badge key={d} variant="secondary" size="sm">
                  {t(`pages:plugins.domain.${d}`)}
                </Badge>
              ))
            )}
          </div>
        )}
        {note && (
          <p className="line-clamp-1 type-footnote text-tertiary" data-plugin-changelog-preview>
            {t("pages:plugins.latestNotePrefix")} {note}
          </p>
        )}
      </CardContent>

      <CardFooter>
        <span className="inline-flex min-w-0 items-center gap-1.5 truncate">
          <span className="font-mono" data-plugin-version>
            v{latestVer}
          </span>
          {why && (
            <span className="truncate text-attention" data-plugin-why={p.unsupported ? "unsupported" : "unavailable"}>
              {why}
            </span>
          )}
        </span>

        <span className="ms-auto flex shrink-0 items-center gap-1.5">
          {canInstall ? (
            <Button
              type="button"
              size="xs"
              variant="outline"
              disabled={busy}
              onClick={(ev) => {
                ev.stopPropagation()
                void installOrUpdate()
              }}
              data-plugin-install
            >
              {busy ? <Spinner className="size-3" /> : <DownloadIcon className="size-3" />}
              {t(busy ? "pages:plugins.installing" : "pages:plugins.install")}
            </Button>
          ) : canUpdate ? (
            <Button
              type="button"
              size="xs"
              variant="outline"
              disabled={busy}
              onClick={(ev) => {
                ev.stopPropagation()
                void installOrUpdate()
              }}
              data-plugin-install
            >
              {busy ? <Spinner className="size-3" /> : <DownloadIcon className="size-3" />}
              {t("pages:plugins.update")}
            </Button>
          ) : (
            <span className="type-footnote font-medium text-foreground/80">{t("pages:plugins.viewDetail")}</span>
          )}
        </span>
      </CardFooter>
    </Card>
  )
}

function UnreadStore({ s, owner, reload }: { s: PluginStore; owner: boolean; reload: () => Promise<void> }) {
  const t = useT()
  const [busy, act] = useBusy()
  const read = async () => {
    const r = await act(() => pluginsApi.refresh(s.id))
    if (!r) return
    toast(r.error ? t("pages:plugins.readFailed", { error: r.error }) : t("pages:plugins.readDone"))
    await reload()
  }
  return (
    <Notice
      tone="info"
      data-store-unread-notice={s.id}
      action={
        owner && (
          <Button size="sm" variant="outline" disabled={busy} onClick={() => void read()} data-store-read>
            {busy ? <Spinner className="size-3.5" /> : <RefreshCwIcon />}
            {t("pages:plugins.read")}
          </Button>
        )
      }
    >
      {t(owner ? "pages:plugins.unreadOwner" : "pages:plugins.unreadOther", { name: storeName(s) })}
    </Notice>
  )
}

/* ═════════ Tab 3: Sources ═════════ */

function SourcesTab({ v, reload }: { v: PluginsView; reload: () => Promise<void> }) {
  const t = useT()
  const stores = useMemo(() => orderedStores(v.stores), [v.stores])

  return (
    <div className="flex flex-col gap-6" data-plugins-sources>
      <Section label={`${t("pages:plugins.librariesSection")} · ${stores.length}`}>
        {stores.length > 0 ? (
          <Panel>
            {stores.map((s) => (
              <StoreRow key={s.id} s={s} owner={v.owner} reload={reload} />
            ))}
          </Panel>
        ) : (
          <EmptyState icon={<PlugIcon />} title={t("pages:plugins.empty")} text={t(v.owner ? "pages:plugins.emptyOwner" : "pages:plugins.emptyOther")} />
        )}
      </Section>

      {v.owner ? (
        <Section label={t("pages:plugins.addSection")} note={t("pages:plugins.addSub")}>
          <AddStore reload={reload} />
        </Section>
      ) : (
        <p className="type-footnote text-muted-foreground">{t("pages:plugins.ownerOnly")}</p>
      )}
    </div>
  )
}

function StoreRow({ s, owner, reload }: { s: PluginStore; owner: boolean; reload: () => Promise<void> }) {
  const t = useT()
  const [busy, act] = useBusy()
  const [rm, setRm] = useState(false)
  const name = storeName(s)
  const unread = s.checked == null
  const used = storeInstalledCount(s)

  const refresh = async () => {
    const r = await act(() => pluginsApi.refresh(s.id))
    if (!r) return
    toast(r.error ? t("pages:plugins.readFailed", { error: r.error }) : t("pages:plugins.readDone"))
    await reload()
  }

  const remove = async () => {
    if (await act(() => pluginsApi.removeStore(s.id), t("pages:plugins.storeRemoved"))) {
      setRm(false)
      await reload()
    }
  }

  return (
    <div data-plugin-store={s.id} data-store-unread={unread} data-store-private={Boolean(s.private)}>
      <Row
        title={
          <span className="inline-flex flex-wrap items-center gap-1.5" data-store-name>
            {name}
            {s.official && (
              <Badge tone="info" size="sm" data-store-official>
                {t("pages:plugins.official")}
              </Badge>
            )}
            {s.private && (
              <Badge variant="secondary" size="sm" icon={<LockIcon className="size-3" />} data-store-private-badge>
                {t("pages:plugins.privateStore")}
              </Badge>
            )}
          </span>
        }
        sub={
          <span className="flex flex-col gap-0.5">
            {s.address && (
              <span className="break-all font-mono" data-store-address>
                {s.address}
              </span>
            )}
            <Meta inline>
              <span data-store-checked>
                {unread ? t("pages:plugins.neverRead") : t("pages:plugins.readAt", { when: ago(s.checked!) })}
              </span>
              {!unread && <span>{t("pages:plugins.count", { count: s.plugins.length })}</span>}
              {used > 0 && <span>{t("pages:plugins.installedInStore", { count: used })}</span>}
            </Meta>
            {(s.error || s.failed) && (
              <span className="whitespace-pre-wrap break-words text-destructive" data-store-error>
                {s.error ? t("pages:plugins.readFailed", { error: s.error }) : t("pages:plugins.readFailedBefore")}
              </span>
            )}
          </span>
        }
      >
        {owner && (
          <span className="flex shrink-0 items-center gap-0.5">
            <Button
              size="icon-sm"
              variant="ghost"
              className="text-muted-foreground"
              disabled={busy}
              onClick={() => void refresh()}
              aria-label={t("pages:plugins.readAgain", { name })}
              title={t("pages:plugins.readAgain", { name })}
              data-store-refresh
            >
              {busy ? <Spinner className="size-3.5" /> : <RefreshCwIcon />}
            </Button>
            <Button
              size="icon-sm"
              variant="ghost"
              className="text-muted-foreground"
              disabled={busy || used > 0}
              onClick={() => setRm(true)}
              aria-label={t("pages:plugins.removeStore", { name })}
              title={used > 0 ? t("pages:plugins.removeStoreInUse") : t("pages:plugins.removeStore", { name })}
              data-store-remove
            >
              <TrashIcon />
            </Button>
          </span>
        )}
      </Row>

      <AlertDialog open={rm} onOpenChange={setRm}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("pages:plugins.removeStoreTitle", { name })}</AlertDialogTitle>
            <AlertDialogDescription>{t("pages:plugins.removeStoreSub")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel>
            <AlertDialogAction variant="destructive" disabled={busy} onClick={() => void remove()} data-store-remove-confirm>
              {t("common:action.remove")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  )
}

/** owner only: add a public or private plugin library (optional Bearer token stored in Vault) */
function AddStore({ reload }: { reload: () => Promise<void> }) {
  const t = useT()
  const [address, setAddress] = useState("")
  const [token, setToken] = useState("")
  const [showAuth, setShowAuth] = useState(false)
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")

  const submit = async () => {
    const addr = address.trim()
    if (!addr || busy) return
    setBusy(true)
    setErr("")
    try {
      const auth = showAuth ? token.trim() : ""
      await pluginsApi.addStore(addr, auth || undefined)
      setAddress("")
      setToken("")
      setShowAuth(false)
      toast(t("pages:plugins.added"))
      await reload()
    } catch (e) {
      if (e instanceof Unauthenticated) report(e)
      else setErr((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <Card data-plugin-add>
      <form
        className="flex flex-col gap-3"
        autoComplete="off"
        onSubmit={(ev) => {
          ev.preventDefault()
          void submit()
        }}
      >
        <div className="flex flex-col gap-2 sm:flex-row">
          <Input
            className="min-w-0 flex-1 font-mono"
            value={address}
            maxLength={2000}
            onChange={(ev) => setAddress(ev.target.value)}
            placeholder={t("pages:plugins.addPlaceholder")}
            aria-label={t("pages:plugins.add")}
            autoComplete="off"
            spellCheck={false}
            disabled={busy}
            data-plugin-add-address
          />
          <Button type="submit" variant="outline" disabled={busy || !address.trim()} data-plugin-add-go>
            {busy ? <Spinner className="size-4" /> : t("pages:plugins.add")}
          </Button>
        </div>

        <div className="flex items-center justify-between gap-2">
          <button
            type="button"
            className="inline-flex items-center gap-1.5 type-footnote text-muted-foreground hover:text-foreground"
            onClick={() => {
              setShowAuth((v) => !v)
              if (showAuth) setToken("")
            }}
            data-plugin-add-auth-toggle
          >
            <LockIcon className="size-3.5" aria-hidden />
            <span>{t(showAuth ? "pages:plugins.hidePrivateAuth" : "pages:plugins.showPrivateAuth")}</span>
          </button>
        </div>

        {showAuth && (
          <Field>
            <FieldLabel htmlFor="plugin-store-token">
              {t("pages:plugins.authTokenLabel")}
              <LockIcon className="ml-1 inline size-3 text-muted-foreground" aria-hidden />
            </FieldLabel>
            <Input
              id="plugin-store-token"
              type="password"
              className="font-mono"
              value={token}
              onChange={(ev) => setToken(ev.target.value)}
              placeholder={t("pages:plugins.authTokenPlaceholder")}
              autoComplete="off"
              spellCheck={false}
              disabled={busy}
              data-plugin-add-token
            />
            <FieldDescription>{t("pages:plugins.authTokenHint")}</FieldDescription>
          </Field>
        )}

        {err && (
          <pre
            className="max-h-36 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-sans type-footnote text-destructive"
            role="alert"
            data-plugin-add-error
          >
            {err}
          </pre>
        )}
      </form>
    </Card>
  )
}

/* ═════════ Plugin Detail & Version History Sheet ═════════ */

function PluginDetailSheet({
  entry,
  v,
  mine,
  onClose,
  changed,
  onRequestUninstall,
  onRequestCompanion,
}: {
  entry: PluginEntry | null
  v: PluginsView
  mine: RAccount[]
  onClose: () => void
  changed: () => Promise<void>
  onRequestUninstall: (e: PluginEntry) => void
  onRequestCompanion: (e: PluginEntry) => void
}) {
  const t = useT()
  const [busyKey, setBusyKey] = useState<string | null>(null)
  const [err, setErr] = useState("")

  useEffect(() => {
    setErr("")
    setBusyKey(null)
  }, [entry?.store.id, entry?.plugin.id])

  if (!entry) return null

  const { store: s, plugin: p } = entry
  const inst = p.installed
  const name = nameOf(p)
  const I = kindIcon(p)
  const dest = pluginDestination(p)
  const companion = summarizeCompanion(p)
  const versions = versionHistory(p)
  const caps = p.capabilities ?? []
  const linkedTotals = pluginLinkedTotals(p)
  const privateBytes = inst?.private_data_bytes ?? 0
  const identities = p.identities ?? []
  const configPreview = inst?.config?.length ? inst.config : p.config
  const companionConfigPreview = inst?.companion?.config ?? []
  const why = p.unsupported
    ? t("pages:plugins.needsNewer")
    : !p.available
      ? t("pages:plugins.noBuild", { target: v.target })
      : ""
  const canInstall = canInstallPlugin(p, v.owner)
  const canUpdate = canUpgradePlugin(p, v.owner)

  const runAction = async (key: string, fn: () => Promise<unknown>, okToast: string) => {
    setBusyKey(key)
    setErr("")
    try {
      await fn()
      toast(okToast)
      await changed()
    } catch (e) {
      if (e instanceof Unauthenticated) report(e)
      else setErr((e as Error).message)
    } finally {
      setBusyKey(null)
    }
  }

  return (
    <Sheet open onOpenChange={(open) => !open && !busyKey && onClose()}>
      <SheetContent
        side="right"
        className="w-full overflow-hidden p-0 sm:max-w-lg"
        data-plugin-detail-sheet={p.id}
      >
        <SheetHeader className="border-b border-border/60 pr-12">
          <div className="flex items-start gap-3">
            <span className="grid size-10 shrink-0 place-items-center rounded-lg bg-muted text-muted-foreground">
              <I className="size-5" aria-hidden />
            </span>
            <div className="min-w-0 flex-1">
              <SheetTitle className="truncate">{name}</SheetTitle>
              <SheetDescription className="mt-0.5 flex flex-wrap items-center gap-1.5">
                <span className="font-mono">{p.id}</span>
                {inst && (
                  <>
                    <span>·</span>
                    <span className="font-mono">v{inst.version}</span>
                  </>
                )}
                <span>·</span>
                <span>{t(kindKey(p), { kind: p.kind })}</span>
                <span>·</span>
                <span>{storeName(s)}</span>
                {p.homepage && /^https?:\/\//.test(p.homepage) && (
                  <>
                    <span>·</span>
                    <a
                      href={p.homepage}
                      target="_blank"
                      rel="noreferrer"
                      className="inline-flex items-center gap-0.5 hover:text-foreground hover:underline"
                    >
                      {t("pages:plugins.homepage")}
                      <ExternalLinkIcon className="size-3" aria-hidden />
                    </a>
                  </>
                )}
              </SheetDescription>
            </div>
          </div>
        </SheetHeader>

        <div className="flex flex-1 flex-col gap-5 overflow-y-auto px-6 py-5">
          <p className="type-body text-muted-foreground">{say(p.summary)}</p>

          {/* Primary actions */}
          <div className="flex flex-wrap items-center gap-2" data-plugin-detail-actions>
            {!inst ? (
              canInstall ? (
                <Button
                  size="sm"
                  disabled={!!busyKey}
                  onClick={() =>
                    void runAction(
                      "install",
                      () => pluginsApi.install(s.id, p.id),
                      t("pages:plugins.installed", { name }),
                    )
                  }
                  data-plugin-detail-install
                >
                  {busyKey === "install" ? <Spinner className="size-3.5" /> : <DownloadIcon className="size-3.5" />}
                  {t("pages:plugins.installVersion", { version: p.latest || p.version })}
                </Button>
              ) : why ? (
                <Badge tone="warning" size="md">
                  {why}
                </Badge>
              ) : (
                <span className="type-footnote text-muted-foreground">{t("pages:plugins.ownerOnly")}</span>
              )
            ) : (
              <>
                {canUpdate && (
                  <Button
                    size="sm"
                    disabled={!!busyKey}
                    onClick={() =>
                      void runAction(
                        "upgrade",
                        () => pluginsApi.install(s.id, p.id),
                        t("pages:plugins.updated", { name }),
                      )
                    }
                    data-plugin-detail-upgrade
                  >
                    {busyKey === "upgrade" ? <Spinner className="size-3.5" /> : <DownloadIcon className="size-3.5" />}
                    {t("pages:plugins.upgradeTo", { version: p.version })}
                  </Button>
                )}

                {v.owner && inst.previous_version && (
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={!!busyKey}
                    onClick={() =>
                      void runAction(
                        "rollback-prev",
                        () => pluginsApi.rollback(s.id, p.id),
                        t("pages:plugins.rolledBack", { name, version: inst.previous_version! }),
                      )
                    }
                    data-plugin-rollback
                  >
                    {busyKey === "rollback-prev" ? (
                      <Spinner className="size-3.5" />
                    ) : (
                      <RotateCcwIcon className="size-3.5" />
                    )}
                    {t("pages:plugins.rollbackTo", { version: inst.previous_version })}
                  </Button>
                )}

                {dest && (
                  <Button
                    size="sm"
                    variant="outline"
                    onClick={() => {
                      onClose()
                      go(dest.href)
                    }}
                    data-plugin-detail-destination={dest.kind}
                  >
                    {t(
                      dest.kind === "integrations"
                        ? "pages:plugins.toIntegrations"
                        : dest.kind === "appearance"
                          ? "pages:plugins.themeOpen"
                          : "pages:plugins.toData",
                    )}
                    <ArrowUpRightIcon className="size-3.5" aria-hidden />
                  </Button>
                )}

                {v.owner && (
                  <Button
                    size="sm"
                    variant="ghost"
                    className="text-destructive hover:bg-destructive/10 hover:text-destructive"
                    disabled={!!busyKey}
                    onClick={() => onRequestUninstall(entry)}
                    data-plugin-detail-uninstall
                  >
                    <TrashIcon className="size-3.5" />
                    {t("pages:plugins.uninstall")}
                  </Button>
                )}
              </>
            )}
          </div>

          {err && (
            <pre
              className="max-h-44 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-mono type-footnote text-destructive"
              role="alert"
              data-plugin-detail-error
            >
              {err}
            </pre>
          )}

          {/* Platform & supported identities */}
          {(p.platform || identities.length > 0) && (
            <div className="flex flex-col gap-2">
              <h4 className="type-footnote font-medium text-muted-foreground">{t("pages:plugins.sectionPlatform")}</h4>
              <div className="flex flex-wrap items-center gap-1.5">
                {p.platform && (
                  <Badge variant="secondary" size="md">
                    {say(p.platform_name) || p.platform}
                  </Badge>
                )}
                {identities.map((id) => (
                  <Badge key={id} variant="outline" size="md">
                    {t(id === "self" ? "pages:plugins.identitySelf" : "pages:plugins.identityBot")}
                  </Badge>
                ))}
              </div>
            </div>
          )}

          {/* Declared capabilities */}
          {caps.length > 0 && (
            <div className="flex flex-col gap-2" data-plugin-capabilities>
              <h4 className="type-footnote font-medium text-muted-foreground">{t("pages:plugins.sectionCapabilities")}</h4>
              <Panel>
                {caps.map((cap) => (
                  <Row
                    key={cap.id}
                    title={say(cap.label) || cap.id}
                    sub={<span className="font-mono">{cap.id}</span>}
                  >
                    <Badge tone={capabilityRiskTone(cap.risk)} size="sm">
                      {t(`pages:plugins.risk.${cap.risk}`)}
                    </Badge>
                  </Row>
                ))}
              </Panel>
            </div>
          )}

          {/* Linked data & private footprint (when installed) */}
          {inst && (linkedTotals.length > 0 || privateBytes > 0) && (
            <div className="flex flex-col gap-2" data-plugin-detail-linked>
              <h4 className="type-footnote font-medium text-muted-foreground">{t("pages:plugins.sectionLinked")}</h4>
              <div className="flex flex-wrap items-center gap-2">
                {linkedTotals.map((link) => (
                  <a
                    key={link.domain}
                    href={link.href}
                    onClick={onClose}
                    className={
                      "inline-flex items-center gap-1 rounded-lg bg-muted/60 px-3 py-1.5 type-footnote font-medium hover:bg-accent " +
                      (link.errors ? "text-attention" : "text-foreground")
                    }
                    data-plugin-detail-linked-item={link.domain}
                  >
                    <DomainGlyph domain={link.domain} className="size-3.5 text-muted-foreground" />
                    <span>{formatLinked(link, t)}</span>
                    <ArrowUpRightIcon className="size-3 text-tertiary" aria-hidden />
                  </a>
                ))}
                {privateBytes > 0 && (
                  <span className="inline-flex items-center rounded-lg bg-muted/60 px-3 py-1.5 type-footnote text-muted-foreground tabular-nums">
                    {t("pages:plugins.privateData", { size: formatBytesCompact(privateBytes) })}
                  </span>
                )}
              </div>
            </div>
          )}

          {/* Bundled companion daemon */}
          {companion && (
            <div className="flex flex-col gap-2" data-plugin-detail-companion>
              <div className="flex items-center justify-between gap-2">
                <h4 className="type-footnote font-medium text-muted-foreground">
                  {t("pages:plugins.sectionCompanion")}
                </h4>
                {v.owner && companion.scope === "shared" && (
                  <Button size="xs" variant="outline" onClick={() => onRequestCompanion(entry)}>
                    {t(companion.configured ? "pages:plugins.reconfigure" : "pages:plugins.configure")}
                  </Button>
                )}
              </div>
              <Panel>
                <Row
                  title={companion.id}
                  sub={t(
                    companion.scope === "shared"
                      ? "pages:plugins.companionScopeShared"
                      : "pages:plugins.companionScopePerInstance",
                  )}
                >
                  {(companion.state === "unconfigured" ||
                    companion.state === "waiting" ||
                    companion.state === "stopped" ||
                    companion.state === "starting") && (
                    <Badge
                      tone={
                        companion.state === "waiting" || companion.state === "unconfigured"
                          ? "warning"
                          : companion.state === "stopped"
                            ? "danger"
                            : "info"
                      }
                      size="sm"
                      dot
                      live={companion.state === "starting"}
                    >
                      {companion.state === "unconfigured"
                        ? t("pages:plugins.health.needsConfig")
                        : t(`pages:plugins.stateShort.${companion.state}`)}
                    </Badge>
                  )}
                </Row>
                {companion.endpoint && (
                  <Row
                    title={t("pages:plugins.companionEndpoint")}
                    sub={<span className="break-all font-mono">{companion.endpoint}</span>}
                  />
                )}
                {companion.error && (
                  <div className="px-4 py-2.5">
                    <pre className="max-h-36 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-attention/10 px-3 py-2 font-mono type-footnote text-foreground/85">
                      {companion.error}
                    </pre>
                  </div>
                )}
              </Panel>
            </div>
          )}

          {/* Read-only configuration preview */}
          {(configPreview.length > 0 || companionConfigPreview.length > 0) && (
            <div className="flex flex-col gap-2" data-plugin-config-preview>
              <h4 className="type-footnote font-medium text-muted-foreground">
                {t("pages:plugins.sectionConfigPreview")}
              </h4>
              <ConfigPreviewList fields={configPreview} />
              {companionConfigPreview.length > 0 && (
                <>
                  <p className="mt-1 type-footnote text-muted-foreground">
                    {t("pages:plugins.companionConfigPreviewTitle")}
                  </p>
                  <ConfigPreviewList fields={companionConfigPreview} />
                </>
              )}
            </div>
          )}

          {/* Active connections snapshot (when installed) */}
          {inst && p.connections.length > 0 && (
            <div className="flex flex-col gap-2">
              <h4 className="type-footnote font-medium text-muted-foreground">
                {t("pages:plugins.sectionActiveConnections", { count: p.connections.length })}
              </h4>
              <Panel>
                {p.connections.map((c) => {
                  const acct = accountOf(mine, c.connection)
                  const connLabel = c.account_name || (acct ? acct.display_name || acct.handle : "") || t("pages:plugins.myConnection")
                  const connLinked = (c.linked ?? []).filter((l) => l.count > 0 || (l.errors ?? 0) > 0)
                  const connAbnormal = isAbnormalProcessState(c.status.state)
                  return (
                    <Row
                      key={c.instance}
                      title={connLabel}
                      sub={
                        connLinked.length > 0 || connAbnormal ? (
                          <span className="inline-flex flex-wrap items-center gap-x-2 gap-y-0.5">
                            {connLinked.length > 0 && (
                              <span>{connLinked.map((l) => formatLinked(l, t)).join(" · ")}</span>
                            )}
                            {connAbnormal && (
                              <span className="inline-flex items-center gap-1.5 text-attention">
                                <StatusDot s={DOT[c.status.state] ?? "idle"} />
                                {t(`pages:plugins.state.${DOT[c.status.state] ? c.status.state : "stopped"}`)}
                              </span>
                            )}
                          </span>
                        ) : undefined
                      }
                      onClick={() => {
                        onClose()
                        go(connectionDetailHref(c.connection, acct?.id))
                      }}
                    >
                      <Chevron />
                    </Row>
                  )
                })}
              </Panel>
            </div>
          )}

          {/* Version history & changelogs */}
          {versions.length > 0 && (
            <div className="flex flex-col gap-2" data-plugin-versions>
              <h4 className="type-footnote font-medium text-muted-foreground">{t("pages:plugins.sectionVersions")}</h4>
              <Panel>
                {versions.map((ver) => {
                  const isCurrent = inst?.version === ver.version
                  const isCachedPrev = inst?.previous_version === ver.version
                  const switchAction = canSwitchVersion(p, ver, v.owner)
                  const note = say(ver.changelog)
                  const rowBusy = busyKey === `ver:${ver.version}`

                  return (
                    <Row
                      key={ver.version}
                      data-plugin-version-row={ver.version}
                      title={
                        <span className="inline-flex flex-wrap items-center gap-1.5">
                          <span className="font-mono">v{ver.version}</span>
                          {isCurrent && (
                            <Badge tone="success" size="sm">
                              {t("pages:plugins.versionCurrent")}
                            </Badge>
                          )}
                          {isCachedPrev && (
                            <Badge variant="secondary" size="sm">
                              {t("pages:plugins.versionCached")}
                            </Badge>
                          )}
                          {ver.has_companion && (
                            <Badge variant="secondary" size="sm">
                              {t("pages:plugins.companionShort")}
                            </Badge>
                          )}
                          {!ver.compatible && (
                            <Badge tone="warning" size="sm">
                              {t("pages:plugins.needsNewer")}
                            </Badge>
                          )}
                        </span>
                      }
                      sub={
                        <span className="flex flex-col gap-0.5">
                          {note && <span>{note}</span>}
                          <Meta inline>
                            {ver.released_at != null && (
                              <span>
                                {date(ver.released_at, { year: "numeric", month: "short", day: "numeric" })}
                              </span>
                            )}
                            <span className="font-mono">protocol v{ver.protocol}</span>
                            {ver.min_hub && <span className="font-mono">Hub ≥ {ver.min_hub}</span>}
                          </Meta>
                        </span>
                      }
                    >
                      {switchAction && (
                        <Button
                          size="xs"
                          variant="outline"
                          disabled={!!busyKey}
                          onClick={() =>
                            void runAction(
                              `ver:${ver.version}`,
                              () =>
                                switchAction === "rollback"
                                  ? pluginsApi.rollback(s.id, p.id, ver.version)
                                  : pluginsApi.install(s.id, p.id, ver.version),
                              switchAction === "rollback"
                                ? t("pages:plugins.rolledBack", { name, version: ver.version })
                                : t("pages:plugins.installed", { name }),
                            )
                          }
                          data-plugin-version-switch={ver.version}
                        >
                          {rowBusy ? (
                            <Spinner className="size-3" />
                          ) : switchAction === "rollback" ? (
                            t("pages:plugins.switchVersion")
                          ) : (
                            t("pages:plugins.install")
                          )}
                        </Button>
                      )}
                    </Row>
                  )
                })}
              </Panel>
            </div>
          )}
        </div>
      </SheetContent>
    </Sheet>
  )
}

function ConfigPreviewList({ fields }: { fields: PluginConfigField[] }) {
  const t = useT()
  return (
    <Panel>
      {fields.map((f) => (
        <Row
          key={f.key}
          title={
            <span className="inline-flex flex-wrap items-center gap-1.5">
              <span>{say(f.label) || f.key}</span>
              {f.secret && (
                <Badge variant="secondary" size="sm" icon={<LockIcon className="size-3" />}>
                  {t("pages:plugins.vaultEncrypted")}
                </Badge>
              )}
              <Badge variant="outline" size="sm">
                {t(f.required ? "pages:plugins.fieldRequired" : "pages:plugins.fieldOptional")}
              </Badge>
            </span>
          }
          sub={f.hint ? say(f.hint) : undefined}
        />
      ))}
    </Panel>
  )
}

/* ═════════ Uninstall Confirmation Dialog (Explicit Impact Summary) ═════════ */

function UninstallDialog({
  entry,
  mine,
  onClose,
  onDone,
}: {
  entry: PluginEntry
  mine: RAccount[]
  onClose: () => void
  onDone: () => Promise<void>
}) {
  const t = useT()
  const { store: s, plugin: p } = entry
  const impact = summarizeUninstallImpact(p)
  const [purgeData, setPurgeData] = useState(false)
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")

  if (!impact) return null
  const name = nameOf(p)

  const confirm = async () => {
    setBusy(true)
    setErr("")
    try {
      await pluginsApi.uninstall(s.id, p.id, impact.canPurgeCompanionData && purgeData)
      toast(t("pages:plugins.uninstalled", { name }))
      await onDone()
    } catch (e) {
      if (e instanceof Unauthenticated) report(e)
      else setErr((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <AlertDialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <AlertDialogContent className="sm:max-w-md" data-plugin-uninstall-dialog={p.id}>
        <AlertDialogHeader>
          <AlertDialogTitle>{t("pages:plugins.uninstallTitle", { name })}</AlertDialogTitle>
          <AlertDialogDescription>{t("pages:plugins.uninstallImpactIntro")}</AlertDialogDescription>
        </AlertDialogHeader>

        <div className="flex flex-col gap-3">
          {impact.blockedByConnections && (
            <Notice
              tone="attention"
              data-plugin-uninstall-blocked
              action={
                <Button
                  size="xs"
                  variant="ghost"
                  onClick={() => {
                    onClose()
                    go("#/integrations")
                  }}
                >
                  {t("pages:plugins.toIntegrations")}
                </Button>
              }
            >
              {t("pages:plugins.uninstallBlockedByConnections", {
                count: impact.activeConnections.length,
                names: impact.activeConnections
                  .map((c) => {
                    const a = accountOf(mine, c.connection)
                    return a ? a.display_name || a.handle : t("pages:plugins.myConnection")
                  })
                  .join(t("pages:plugins.listSep")),
              })}
            </Notice>
          )}

          <div
            className="flex flex-col gap-2.5 rounded-lg bg-muted/50 p-3.5 type-callout"
            data-plugin-uninstall-impact
          >
            <div>
              <p className="font-medium text-destructive">{t("pages:plugins.uninstallWillRemove")}</p>
              <ul className="mt-1 list-disc space-y-1 pl-5 type-footnote text-muted-foreground">
                <li>
                  {impact.isTheme
                    ? t("pages:plugins.uninstallItemTheme", { version: impact.installedVersion })
                    : impact.previousVersion
                      ? t("pages:plugins.uninstallItemPackageWithCache", {
                          version: impact.installedVersion,
                          previous: impact.previousVersion,
                        })
                      : t("pages:plugins.uninstallItemPackage", { version: impact.installedVersion })}
                </li>
                {impact.hasCompanion && (
                  <li>
                    {impact.removesVaultSecrets
                      ? t("pages:plugins.uninstallItemCompanionShared", { id: impact.companionId ?? "" })
                      : t("pages:plugins.uninstallItemCompanion")}
                  </li>
                )}
                {impact.canPurgeCompanionData && purgeData && (
                  <li className="text-destructive">{t("pages:plugins.uninstallItemPurgeData")}</li>
                )}
              </ul>
            </div>

            <div className="border-t border-border/60 pt-2">
              <p className="font-medium text-foreground">{t("pages:plugins.uninstallWillKeep")}</p>
              <ul className="mt-1 list-disc space-y-1 pl-5 type-footnote text-muted-foreground">
                <li>{t(impact.isTheme ? "pages:plugins.uninstallKeepTheme" : "pages:plugins.uninstallKeepHistory")}</li>
                {impact.canPurgeCompanionData && !purgeData && (
                  <li>{t("pages:plugins.uninstallKeepCompanionData")}</li>
                )}
              </ul>
            </div>
          </div>

          {impact.canPurgeCompanionData && (
            <AffectCheckbox
              variant="card"
              checked={purgeData}
              disabled={busy}
              onChange={(ev) => setPurgeData(ev.target.checked)}
              label={t("pages:plugins.purgeCompanionDataLabel")}
              description={t("pages:plugins.purgeCompanionDataDesc")}
              data-plugin-uninstall-purge
            />
          )}

          {err && (
            <pre
              className="max-h-36 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-sans type-footnote text-destructive"
              role="alert"
              data-plugin-uninstall-error
            >
              {err}
            </pre>
          )}
        </div>

        <AlertDialogFooter>
          <AlertDialogCancel disabled={busy}>{t("common:action.cancel")}</AlertDialogCancel>
          <AlertDialogAction
            variant="destructive"
            disabled={busy || impact.blockedByConnections}
            onClick={(ev) => {
              ev.preventDefault()
              void confirm()
            }}
            data-plugin-uninstall-confirm
          >
            {busy && <Spinner className="size-3.5" />}
            {t("pages:plugins.uninstall")}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}

/* ═════════ Shared Companion Daemon Configuration Dialog (Owner-Only) ═════════ */

function CompanionConfigDialog({
  entry,
  onClose,
  onDone,
}: {
  entry: PluginEntry
  onClose: () => void
  onDone: () => Promise<void>
}) {
  const t = useT()
  const { store: s, plugin: p } = entry
  const comp = p.installed?.companion
  const fields = comp?.config ?? []
  const [vals, setVals] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")
  const [noVault, setNoVault] = useState(false)

  useEffect(() => {
    vaultApi.status().then(
      (x) => setNoVault(!x.initialized),
      () => {},
    )
  }, [])

  if (!comp) return null
  const name = nameOf(p)
  const title = t("pages:plugins.companionConfigTitle", { name })
  const filled = fields.every((f) => !f.required || (vals[f.key] ?? "").trim().length > 0)

  const submit = async () => {
    setBusy(true)
    setErr("")
    const config: Record<string, string> = {}
    for (const f of fields) {
      if ((vals[f.key] ?? "").trim()) config[f.key] = vals[f.key]
    }
    try {
      await pluginsApi.configureCompanion(s.id, p.id, config)
      setVals({})
      toast(t("pages:plugins.companionConfigured", { name }))
      await onDone()
    } catch (e) {
      if (e instanceof Unauthenticated) report(e)
      else setErr((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  if (noVault) {
    return (
      <Dialog open onOpenChange={(o) => !o && onClose()}>
        <DialogContent className="sm:max-w-[440px]" data-plugin-companion-dialog="no-vault">
          <DialogHeader>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription>{t("accounts:connect.noVault")}</DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={onClose}>
              {t("common:action.cancel")}
            </Button>
            <Button
              onClick={() => {
                onClose()
                go("#/vault")
              }}
              data-go-enable-vault
            >
              {t("accounts:connect.enableVault")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    )
  }

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="sm:max-w-[480px]" data-plugin-companion-dialog={comp.id}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{t("pages:plugins.companionConfigSub", { id: comp.id })}</DialogDescription>
        </DialogHeader>
        <form
          className="contents"
          autoComplete="off"
          onSubmit={(ev) => {
            ev.preventDefault()
            if (!busy && filled) void submit()
          }}
        >
          <FieldGroup className="gap-4">
            {fields.map((f) => (
              <Field key={f.key}>
                <FieldLabel htmlFor={"cf-" + f.key}>
                  {say(f.label) || f.key}
                  {f.secret && (
                    <LockIcon
                      className="ml-1 inline size-3 text-muted-foreground"
                      aria-label={t("accounts:connect.secret")}
                    />
                  )}
                  {!f.required && (
                    <span className="ml-1 font-normal text-muted-foreground">{t("accounts:connect.optional")}</span>
                  )}
                </FieldLabel>
                <Input
                  id={"cf-" + f.key}
                  className="font-mono"
                  type={f.secret ? "password" : "text"}
                  autoComplete="off"
                  spellCheck={false}
                  required={f.required}
                  disabled={busy}
                  value={vals[f.key] ?? ""}
                  onChange={(ev) => setVals({ ...vals, [f.key]: ev.target.value })}
                  data-companion-field={f.key}
                />
                {f.hint && <FieldDescription>{say(f.hint)}</FieldDescription>}
              </Field>
            ))}
          </FieldGroup>
          <button type="submit" hidden />
        </form>
        {busy && <p className="type-footnote text-muted-foreground">{t("pages:plugins.companionStarting")}</p>}
        {err && (
          <pre
            className="max-h-56 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-mono type-footnote text-destructive"
            role="alert"
            data-plugin-companion-error
          >
            {err}
          </pre>
        )}
        <DialogFooter>
          <Button variant="outline" disabled={busy} onClick={onClose}>
            {t("common:action.cancel")}
          </Button>
          <Button disabled={busy || !filled} onClick={() => void submit()} data-plugin-companion-save>
            {busy && <Spinner />}
            {t("pages:plugins.companionSaveAndStart")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
