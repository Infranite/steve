/* Single-connection detail view (#/settings/connections/connections/:id?focus=<domain>):
 * one account = one card, showing only the capabilities this connection actually has, direct jumps to its linked data,
 * live capability toggles, and abnormal-only status badges. */
import { useEffect, useState } from "react"
import { Trans } from "react-i18next"
import {
  ArrowUpRightIcon,
  CalendarIcon,
  ChevronRightIcon,
  ContactRoundIcon,
  ExternalLinkIcon,
  FileTextIcon,
  GitPullRequestIcon,
  ListChecksIcon,
  MailIcon,
  MessagesSquareIcon,
  PauseIcon,
  PlayIcon,
  PlugIcon,
  RefreshCwIcon,
  TriangleAlertIcon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { Spinner } from "@/components/ui/spinner"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Badge } from "@/components/affect/badge-clean"
import { IntegrationRow } from "@/components/affect/integration-settings-clean"
import { Disclosure, Empty, go, Group, Page, Row, SectionLabel } from "@/ui"
import { SettingsFrame } from "@/settings-shell"
import { Select } from "@/view-shared"
import { t as tr, useT } from "@/i18n"
import { tm, toast } from "@/store"
import { useBusy } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { hasExternalWritePolicy, ServiceWritePolicy } from "@/accounts/write-policy"
import { accountsApi, capLabel, CONN_STATUS } from "@/api/accounts"
import {
  channelsApi,
  type ChannelAccount,
  type Rule,
  type Space,
  type Trigger,
} from "@/api/channels"
import { TriggerAdvancedControls, TriggerWordsEditor } from "@/channels/trigger-controls"
import { SEND_DELAY_OPTIONS_S } from "@/channels/trigger-model"
import {
  areaLabel,
  domainLabel,
  domainOfArea,
  feishuGrantUrl,
  viaService,
  type CapState,
  type DomainId,
  type FeishuAppDetail,
  type FeishuUserDetail,
  type IAdapter,
  type IConnection,
  type ILinkedSummary,
  type Integrations,
  type MissingRow,
} from "@/api/integrations"
import {
  areaAvailableCodes,
  capabilitiesInDomain,
  displayableHandle,
  findResolvedConnection,
  siblingConnections,
  toggleSingleCap,
  type ConnectionAttention,
  type ResolvedConnection,
} from "@/integrations/connections-model"
import { selfSideOf } from "@/integrations/sides"
import { SelfButtons } from "@/integrations/feishu"
import { CalendarSection } from "@/integrations/calendar"
import { CleanupDialog, type DisconnectRequest } from "@/integrations/disconnect"
import { OwnerChip } from "../people/owner-chip"

const DOMAIN_ICONS: Record<DomainId, typeof PlugIcon> = {
  im: MessagesSquareIcon,
  calendar: CalendarIcon,
  docs: FileTextIcon,
  directory: ContactRoundIcon,
  mail: MailIcon,
  repo: GitPullRequestIcon,
  tasks: ListChecksIcon,
}

export function DomainGlyph({ domain, className = "size-4 text-muted-foreground" }: { domain: DomainId; className?: string }) {
  const Icon = DOMAIN_ICONS[domain] ?? PlugIcon
  return <Icon className={className} strokeWidth={1.6} aria-hidden />
}

/** Abnormal status text; returns `null` when healthy. */
export function attentionText(a: ConnectionAttention | null, t: ReturnType<typeof useT>): string | null {
  if (!a) return null
  switch (a.kind) {
    case "not_installed": return t("api:connStatus.notInstalled")
    case "reauth": return t("api:connStatus.reauth")
    case "revoked": return t("api:connStatus.revoked")
    case "error": return t("api:connStatus.error")
    case "paused": return t("api:connStatus.paused")
    case "missing": return t("integrations:line.missing", { count: a.count })
    case "sync_error": return t("integrations:linked.syncErrors", { count: a.count })
  }
}

/** Status badge rendered ONLY when a connection is abnormal (healthy rows stay quiet). */
export function AttentionBadge({ attention }: { attention: ConnectionAttention | null }) {
  const t = useT()
  const label = attentionText(attention, t)
  if (!attention || !label) return null
  const tone =
    attention.kind === "error" || attention.kind === "revoked" || attention.kind === "not_installed"
      ? "danger"
      : attention.kind === "paused"
        ? "neutral"
        : "warning"
  return <Badge tone={tone} dot data-conn-attention={attention.kind}>{label}</Badge>
}

export function formatLinkedCount(link: ILinkedSummary, t: ReturnType<typeof useT>, compact = true): string {
  switch (link.domain) {
    case "im": return t("integrations:linked.im", { count: link.count })
    case "calendar":
      return compact && link.active !== undefined && link.active !== link.count
        ? t("integrations:linked.calendarActive", { active: link.active, count: link.count })
        : t("integrations:linked.calendar", { count: link.count })
    case "repo": return t("integrations:linked.repo", { count: link.count })
    case "mail": return t("integrations:linked.mail", { count: link.count })
    case "directory": return t("integrations:linked.directory", { count: link.count })
    default: return String(link.count)
  }
}

export function formatLinkedSub(link: ILinkedSummary, t: ReturnType<typeof useT>): string | null {
  if (link.errors && link.errors > 0) return t("integrations:linked.syncErrors", { count: link.errors })
  if (link.domain === "calendar" && link.active !== undefined && link.count > 0) {
    return t("integrations:detail.activeCount", { count: link.active })
  }
  if (link.domain === "mail" && link.active && link.active > 0) {
    return t("integrations:linked.mailUnread", { count: link.active })
  }
  return null
}

const DOMAIN_LINK_HREF: Partial<Record<DomainId, string>> = {
  calendar: "#/calendar",
  mail: "#/mail",
  repo: "#/settings/connections/github",
  directory: "#/orgs",
  docs: "#/knowledge",
}

const DOMAIN_LINK_LABEL: Partial<Record<DomainId, "openCalendar" | "openMail" | "openRepos" | "openDirectory" | "openKnowledge">> = {
  calendar: "openCalendar",
  mail: "openMail",
  repo: "openRepos",
  directory: "openDirectory",
  docs: "openKnowledge",
}

const join = (xs: string[]) => xs.join(tr("integrations:list.sep"))
const appOf = (c?: IConnection) => (c?.detail && "app_id" in c.detail ? (c.detail as FeishuAppDetail) : undefined)
const userOf = (c?: IConnection) => (c?.detail && "requested" in c.detail ? (c.detail as FeishuUserDetail) : undefined)

function missingOf(c: IConnection): MissingRow[] {
  const d = (c.detail as { missing?: MissingRow[] } | undefined)?.missing
  if (d) return d
  return c.capabilities.flatMap((a) =>
    a.missing_scopes.map((scope) => ({
      scope,
      purpose: areaLabel(a.area),
      level: "required" as const,
      status: "missing" as const,
    })),
  )
}

const LEVELS = ["required", "suggested", "directory", "optional"] as const
const levelLabel = (l: string) =>
  (LEVELS as readonly string[]).includes(l) ? tr(`integrations:inst.level.${l as (typeof LEVELS)[number]}`) : ""

type Preset = { v: "reply" | "draft" | "record"; rules: Rule[] }
const BOT_PRESETS: Preset[] = [
  { v: "reply", rules: [{ when: { kind: "mention_or_dm" }, act: "reply" }] },
  { v: "draft", rules: [{ when: { kind: "mention_or_dm" }, act: "draft" }] },
  { v: "record", rules: [{ when: { kind: "all" }, act: "record" }] },
]
const SELF_PRESETS: Preset[] = [
  { v: "draft", rules: [{ when: { kind: "dm" }, act: "draft" }, { when: { kind: "mention" }, act: "draft" }, { when: { kind: "all" }, act: "record" }] },
  { v: "record", rules: [{ when: { kind: "all" }, act: "record" }] },
]
const norm = (rs: Rule[]) => JSON.stringify(rs.map((r) => ({ when: r.when, act: r.act })))
const presetOf = (ps: Preset[], rs: Rule[] | null): string | undefined =>
  rs ? ps.find((p) => norm(p.rules) === norm(rs))?.v ?? "custom" : undefined

const Blocked = ({ children, ...rest }: { children: React.ReactNode; [k: string]: unknown }) => (
  <div className="flex items-start gap-1.5 type-footnote text-attention" role="note" {...rest}>
    <TriangleAlertIcon className="mt-0.5 size-3.5 shrink-0" aria-hidden />
    <span>{children}</span>
  </div>
)

/** Renders one switch per atomic capability code so disabling and re-enabling a read-only
 * connection never silently grants a write capability (e.g. `repo.write`, `mail.send`, `msg.send`). */
function CapAreaRows({
  cap,
  installed,
  availableCaps,
  enabledCaps,
  capBusy,
  onToggle,
  link,
  sectionDomain,
  preferCapLabel = false,
}: {
  cap: CapState
  installed: boolean
  availableCaps: readonly string[]
  enabledCaps: readonly string[]
  capBusy: boolean
  onToggle: (code: string, on: boolean) => void
  link?: { href: string; label: string }
  sectionDomain?: DomainId
  preferCapLabel?: boolean
}) {
  const t = useT()
  const codes = areaAvailableCodes(cap, availableCaps)
  const missingBadge = cap.state === "missing" ? <Badge tone="warning" dot>{t("integrations:inst.cap.missing")}</Badge> : null
  const missingSub = cap.state === "missing" && cap.missing_scopes.length > 0 ? cap.missing_scopes.join(", ") : undefined
  const linkEl = link ? (
    <a href={link.href} className="inline-flex items-center gap-0.5 type-footnote text-blue hover:underline">
      {link.label}<ArrowUpRightIcon className="size-3" />
    </a>
  ) : null

  if (installed && codes.length > 1) {
    return (
      <>
        {codes.map((code, idx) => (
          <Row
            key={`${cap.area}:${code}`}
            title={
              <span className="inline-flex flex-wrap items-center gap-2">
                <span>{capLabel(code)}</span>
                {idx === 0 && missingBadge}
              </span>
            }
            sub={idx === 0 ? missingSub : undefined}
            data-detail-section={idx === 0 ? sectionDomain : undefined}
            data-cap-area={cap.area}
            data-cap-code={code}
            data-cap-state={cap.state}
          >
            <div className="flex items-center gap-2.5">
              {idx === 0 && linkEl}
              <Switch
                checked={enabledCaps.includes(code)}
                disabled={capBusy || cap.state === "missing"}
                onCheckedChange={(on) => onToggle(code, on)}
                aria-label={capLabel(code)}
                data-cap-toggle={code}
              />
            </div>
          </Row>
        ))}
      </>
    )
  }

  const singleCode = installed && codes.length === 1 ? codes[0] : null
  const titleText = preferCapLabel && singleCode ? capLabel(singleCode) : areaLabel(cap.area)
  return (
    <Row
      title={
        <span className="inline-flex flex-wrap items-center gap-2">
          <span>{titleText}</span>
          {missingBadge}
        </span>
      }
      sub={missingSub}
      data-detail-section={sectionDomain}
      data-cap-area={cap.area}
      data-cap-code={singleCode ?? undefined}
      data-cap-state={cap.state}
    >
      <div className="flex items-center gap-2.5">
        {linkEl}
        {singleCode && (
          <Switch
            checked={enabledCaps.includes(singleCode)}
            disabled={capBusy || cap.state === "missing"}
            onCheckedChange={(on) => onToggle(singleCode, on)}
            aria-label={titleText}
            data-cap-toggle={singleCode}
          />
        )}
      </div>
    </Row>
  )
}

export function ConnectionDetailView({
  connId,
  focus,
  x,
  reload,
  onDisconnect,
  embedded = false,
  back: backProp,
  paneId = "connections",
}: {
  connId: string
  focus?: string
  x: Integrations
  reload: () => void
  onDisconnect: (req: DisconnectRequest) => void
  embedded?: boolean
  back?: [string, string]
  paneId?: string
}) {
  const t = useT()
  const resolved = findResolvedConnection(x, connId)
  const back: [string, string] = backProp ?? ["#/settings/connections", t("integrations:page.title")]
  if (!resolved) {
    const empty = <Empty title={t("integrations:detail.notFound")} sub={t("integrations:detail.notFoundSub")} />
    return embedded ? (
      <SettingsFrame title={back[1]} back={back} wide paneId={paneId}>{empty}</SettingsFrame>
    ) : (
      <Page title={t("integrations:page.title")} back={back}>{empty}</Page>
    )
  }
  return <DetailBody resolved={resolved} focus={focus} x={x} reload={reload} onDisconnect={onDisconnect} embedded={embedded} back={back} paneId={paneId} />
}

function DetailBody({
  resolved,
  focus,
  x,
  reload,
  onDisconnect,
  embedded,
  back,
  paneId,
}: {
  resolved: ResolvedConnection
  focus?: string
  x: Integrations
  reload: () => void
  onDisconnect: (req: DisconnectRequest) => void
  embedded: boolean
  back: [string, string]
  paneId: string
}) {
  const t = useT()
  const c = resolved.connection
  const p = resolved.provider
  const name = c.name || c.handle
  const isBot = c.identity === "bot" || c.identity === "app"
  const kind: "steve" | "you" = isBot ? "steve" : "you"
  const service = viaService(c, p)
  const nativeFeishu = resolved.providerId === "feishu" && !service
  const imCaps = capabilitiesInDomain(c, "im")
  const calCaps = capabilitiesInDomain(c, "calendar")
  const otherCaps = c.capabilities.filter((cap) => {
    if (cap.state === "planned") return false
    const d = domainOfArea(cap.area)
    return d !== "im" && d !== "calendar"
  })
  const hasIm = imCaps.length > 0
  const hasCal = calCaps.length > 0
  const siblings = siblingConnections(x, resolved)
  const userDetail = userOf(c)
  const appConn =
    (userDetail?.app_connection ? findResolvedConnection(x, userDetail.app_connection)?.connection : undefined)
    ?? siblings.find((s) => s.connection.identity === "bot" || s.connection.identity === "app")?.connection
  const app = appOf(c) ?? appOf(appConn)

  const C = useHubQuery(
    ["integrations", "channels", "detail", c.id],
    () => (hasIm ? channelsApi.accounts(x) : Promise.resolve([])),
    { events: ["connection", "channel", "persona"], refetchOnVisible: true },
  )
  const chans = C.data ?? null
  const chan = chans?.find((a) => a.connection.id === c.id) ?? null
  const siblingChan = siblings.length > 0 ? chans?.find((a) => a.connection.id === siblings[0].connection.id) ?? null : null

  const [capBusy, actCap] = useBusy()
  const [testBusy, actTest] = useBusy()
  const [pauseBusy, actPause] = useBusy()
  const [localCaps, setLocalCaps] = useState<string[] | null>(null)
  const [clean, setClean] = useState(false)

  useEffect(() => {
    setLocalCaps(null)
  }, [c.id, c.caps?.join(",")])

  useEffect(() => {
    if (!focus) return
    const el = document.querySelector(`[data-detail-section="${CSS.escape(focus)}"]`)
    if (el) el.scrollIntoView({ behavior: "smooth", block: "nearest" })
  }, [focus])

  const enabledCaps = localCaps ?? c.caps ?? c.capabilities.flatMap((cap) => (cap.state === "on" ? cap.caps : []))
  const availableCaps = c.available_caps ?? []

  const toggleCapCode = async (code: string, on: boolean) => {
    if (!availableCaps.includes(code)) return
    const prev = enabledCaps
    const next = toggleSingleCap(prev, availableCaps, code, on)
    setLocalCaps(next)
    const ok = await actCap(() => accountsApi.patchConnection(c.id, { caps: next }), t("common:state.saved"))
    if (ok) reload()
    else setLocalCaps(prev)
  }

  const togglePause = async () => {
    const next = c.status !== "paused"
    const ok = await actPause(
      () => accountsApi.patchConnection(c.id, { paused: next }),
      next ? t("integrations:detail.pausedToast") : t("integrations:detail.resumedToast"),
    )
    if (ok) reload()
  }

  const runTest = async () => {
    const r = await actTest(() => accountsApi.test(c.id))
    if (r) {
      toast(r.status === "ok" ? t("integrations:detail.testOk") : t("integrations:inst.checkedStatus", { status: CONN_STATUS[r.status]?.[0] ?? r.status }))
      reload()
    }
  }

  const handle = displayableHandle(c)
  const tenant = c.tenant_name?.trim()
  const metaParts: string[] = [resolved.providerName]
  if (c.plugin_id && c.plugin_id !== resolved.providerId) metaParts.push(c.plugin_id)
  if (tenant && tenant !== name && tenant !== resolved.providerName) metaParts.push(tenant)
  if (c.identity === "bot") metaParts.push(t("integrations:view.botTag"))
  if (handle) metaParts.push(handle)

  const linked = (c.linked ?? []).filter((l) => l.count > 0 || (l.errors ?? 0) > 0)
  const missing = missingOf(c)
  const showPermissions = c.installed && (missing.length > 0 || c.status === "reauth")
  const primaryDomain = resolved.domains[0] ?? "im"

  const titleNode = (
    <span className="inline-flex flex-wrap items-center gap-2.5">
      <span>{name}</span>
      <AttentionBadge attention={resolved.attention} />
    </span>
  )
  const leadNode = (
    <span className="grid size-11 place-items-center rounded-xl bg-card shadow-[var(--lift)]">
      <DomainGlyph domain={primaryDomain} className="size-5 text-muted-foreground" />
    </span>
  )
  const toolbarNode = (
    <div className="flex flex-wrap items-center gap-1.5">
      {app?.console_url && (
        <Button size="sm" variant="ghost" nativeButton={false} render={<a href={app.console_url} target="_blank" rel="noreferrer noopener" />}>
          {t("integrations:inst.console")}<ExternalLinkIcon className="size-3.5" />
        </Button>
      )}
      {c.installed && c.status !== "revoked" && (
        <>
          <Button size="sm" variant="outline" disabled={testBusy} onClick={() => void runTest()} data-conn-test>
            {testBusy ? <Spinner className="size-3.5" /> : <RefreshCwIcon className="size-3.5" />}
            {t("integrations:detail.test")}
          </Button>
          <Button size="sm" variant="outline" disabled={pauseBusy} onClick={() => void togglePause()} data-conn-pause>
            {pauseBusy ? <Spinner className="size-3.5" /> : c.status === "paused" ? <PlayIcon className="size-3.5" /> : <PauseIcon className="size-3.5" />}
            {c.status === "paused" ? t("integrations:detail.resume") : t("integrations:detail.pause")}
          </Button>
        </>
      )}
    </div>
  )
  const body = (
    <>
      {clean && <CleanupDialog target={{ connection_id: c.id }} name={name} onClose={() => setClean(false)} onDone={() => setClean(false)} />}

      <div className="flex flex-col gap-6" data-connection-detail={c.id} data-connection-focus={focus ?? ""}>
        {(!c.installed || c.status !== "ok" || c.warning) && (
          <div className="flex flex-col gap-2 rounded-xl bg-attention/10 px-4 py-3">
            {!c.installed && <Blocked data-blocked="not_installed">{t("api:notInstalledNote")}</Blocked>}
            {c.installed && c.status === "reauth" && <Blocked data-blocked="reauth">{isBot ? t("integrations:inst.reauthSteve") : t("integrations:inst.reauthYou")}</Blocked>}
            {c.status === "paused" && <Blocked data-blocked="paused">{t("integrations:inst.paused")}</Blocked>}
            {c.status === "error" && <Blocked data-blocked="error">{c.health.last_error ? t("integrations:inst.errorWith", { error: c.health.last_error }) : t("integrations:inst.errorPlain")}</Blocked>}
            {c.warning && <Blocked data-blocked="warning">{c.warning}</Blocked>}
          </div>
        )}

        {linked.length > 0 && (
          <section data-linked-strip>
            <SectionLabel>{t("integrations:detail.linked")}</SectionLabel>
            <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
              {linked.map((link) => {
                const sub = formatLinkedSub(link, t)
                return (
                  <a
                    key={link.domain}
                    href={link.href}
                    className="group flex flex-col gap-1 rounded-xl bg-card px-4 py-3 shadow-[var(--lift)] transition-colors duration-180 hover:bg-accent/50"
                    data-linked-card={link.domain}
                  >
                    <div className="flex items-center justify-between gap-2 text-muted-foreground">
                      <span className="inline-flex items-center gap-1.5 type-footnote">
                        <DomainGlyph domain={link.domain} className="size-3.5" />
                        {domainLabel(link.domain)}
                      </span>
                      <ArrowUpRightIcon className="size-3.5 text-tertiary transition-colors group-hover:text-foreground" aria-hidden />
                    </div>
                    <div className="type-headline tabular-nums">{formatLinkedCount(link, t, false)}</div>
                    {sub && (
                      <div className={link.errors ? "type-footnote text-attention" : "type-footnote text-muted-foreground"}>
                        {sub}
                      </div>
                    )}
                  </a>
                )
              })}
            </div>
          </section>
        )}

        {hasIm && (
          <section data-detail-section="im" className={focus === "im" ? "scroll-mt-6" : undefined}>
            <div className="mb-1.5 flex items-center justify-between gap-2 px-1">
              <SectionLabel className="mb-0"><span className="inline-flex items-center gap-1.5"><DomainGlyph domain="im" className="size-3.5" />{domainLabel("im")}</span></SectionLabel>
              <a href={"#/channels/acc/" + c.id} className="inline-flex items-center gap-1 type-footnote text-blue hover:underline" data-detail-im-groups>
                {t("integrations:detail.manageGroups")}<ArrowUpRightIcon className="size-3" />
              </a>
            </div>
            <Group>
              {imCaps.map((cap) => (
                <CapAreaRows
                  key={cap.area}
                  cap={cap}
                  installed={c.installed}
                  availableCaps={availableCaps}
                  enabledCaps={enabledCaps}
                  capBusy={capBusy}
                  onToggle={(code, on) => void toggleCapCode(code, on)}
                />
              ))}
              {c.identity === "self" && hasExternalWritePolicy(c.detail) && (
                <IntegrationRow
                  title={t("accounts:writePolicy.hub")}
                  hint={t(enabledCaps.includes("msg.send_as_user") ? "accounts:writePolicy.hubOnNote" : "accounts:writePolicy.hubOffNote")}
                  data-hub-write-policy={enabledCaps.includes("msg.send_as_user") ? "on" : "off"}
                >
                  <a href={"#/settings/connections/accounts/" + c.account_id} className="inline-flex items-center gap-1 type-footnote text-muted-foreground hover:text-foreground">
                    {t("accounts:writePolicy.manage")}<ChevronRightIcon className="size-4 text-tertiary" />
                  </a>
                </IntegrationRow>
              )}
              <ServiceWritePolicy detail={c.detail} />
            </Group>
            {chan && <ChannelSettingsBlock kind={kind} c={c} chan={chan} onChanged={() => void C.reload()} />}
            {siblingChan && chan && <SharedVoiceNote bot={isBot ? chan : siblingChan} me={isBot ? siblingChan : chan} />}
          </section>
        )}

        {hasCal && c.installed && (
          <section data-detail-section="calendar" className={focus === "calendar" ? "scroll-mt-6" : undefined}>
            <div className="mb-1.5 flex items-center justify-between gap-2 px-1">
              <SectionLabel className="mb-0"><span className="inline-flex items-center gap-1.5"><DomainGlyph domain="calendar" className="size-3.5" />{domainLabel("calendar")}</span></SectionLabel>
              <a href="#/calendar" className="inline-flex items-center gap-1 type-footnote text-blue hover:underline" data-detail-cal-open>
                {t("integrations:detail.openCalendar")}<ArrowUpRightIcon className="size-3" />
              </a>
            </div>
            {calCaps.some((cap) => areaAvailableCodes(cap, availableCaps).length > 0) && (
              <div className="mb-2">
                <Group>
                  {calCaps.map((cap) => (
                    <CapAreaRows
                      key={cap.area}
                      cap={cap}
                      installed={c.installed}
                      availableCaps={availableCaps}
                      enabledCaps={enabledCaps}
                      capBusy={capBusy}
                      onToggle={(code, on) => void toggleCapCode(code, on)}
                      preferCapLabel
                    />
                  ))}
                </Group>
              </div>
            )}
            <CalendarSection conn={c.id} bare />
          </section>
        )}

        {otherCaps.length > 0 && (
          <section data-detail-section="other">
            <SectionLabel>{t("integrations:detail.capabilities")}</SectionLabel>
            <Group>
              {otherCaps.map((cap) => {
                const domain = domainOfArea(cap.area)
                const href = DOMAIN_LINK_HREF[domain]
                const linkKey = DOMAIN_LINK_LABEL[domain]
                return (
                  <CapAreaRows
                    key={cap.area}
                    cap={cap}
                    installed={c.installed}
                    availableCaps={availableCaps}
                    enabledCaps={enabledCaps}
                    capBusy={capBusy}
                    onToggle={(code, on) => void toggleCapCode(code, on)}
                    sectionDomain={domain}
                    link={href && linkKey ? { href, label: t(`integrations:detail.${linkKey}`) } : undefined}
                  />
                )
              })}
            </Group>
          </section>
        )}

        {showPermissions && (
          nativeFeishu ? (
            isBot ? <BotPermissionsBlock c={c} app={app} onRechecked={reload} /> : <UserPermissionsBlock c={c} app={app} appConn={appConn} side={selfSideOf(p.adapters) as IAdapter | null} />
          ) : (
            <Blocked>{t("integrations:inst.missingScopes", { list: join(missing.map((m) => m.scope)) })}</Blocked>
          )
        )}

        <Group>
          <Row title={t("integrations:inst.owner")} data-conn-owner>
            <OwnerChip objectType="connection" objectId={c.id} />
          </Row>
        </Group>

        <div className="flex flex-wrap items-center justify-between gap-2 border-t pt-4">
          <Collapsible className="min-w-0 flex-1">
            <CollapsibleTrigger className="rounded-md type-footnote text-muted-foreground hover:text-foreground" data-tech-toggle>
              {t("integrations:inst.tech")}
            </CollapsibleTrigger>
            <CollapsibleContent data-tech>
              <dl className="mt-2 grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 type-footnote text-muted-foreground">
                <dt>ID</dt><dd className="break-all font-mono">{c.id} · {c.adapter}</dd>
                {c.plugin_id && <><dt>{t("integrations:detail.plugin")}</dt><dd className="break-all font-mono">{c.plugin_id}</dd></>}
                {app && <><dt>App ID</dt><dd className="break-all font-mono">{app.app_id}</dd></>}
                <dt>{t("integrations:inst.lastOk")}</dt><dd>{c.health.last_ok ? tm(c.health.last_ok) : "—"}</dd>
                {c.health.last_error && <><dt>{t("integrations:inst.lastError")}</dt><dd className="break-all">{c.health.last_error}</dd></>}
              </dl>
            </CollapsibleContent>
          </Collapsible>
          <div className="flex items-center gap-1">
            {hasIm && (
              <Button size="sm" variant="ghost" className="text-muted-foreground" onClick={() => setClean(true)} data-cleanup-identity={kind}>
                {t("integrations:inst.cleanup")}
              </Button>
            )}
            <Button
              size="sm"
              variant="ghost"
              className="text-destructive"
              onClick={() => onDisconnect({
                title: t("integrations:inst.disconnectWhat", { what: name }),
                name,
                leaving: [{ id: c.id, label: name, stops: isBot ? t("integrations:inst.stopsSteve") : t("integrations:inst.stopsYou") }],
                keptNote: nativeFeishu ? t("integrations:inst.keptNoteFeishu") : undefined,
              })}
              data-disconnect-identity={kind}
            >
              {t("integrations:detail.disconnect")}
            </Button>
          </div>
        </div>
      </div>
    </>
  )
  return embedded ? (
    <SettingsFrame title={titleNode} sub={metaParts.join(" · ")} lead={leadNode} toolbar={toolbarNode} back={back} wide paneId={paneId}>
      {body}
    </SettingsFrame>
  ) : (
    <Page title={titleNode} sub={metaParts.join(" · ")} lead={leadNode} toolbar={toolbarNode} back={back} max={760}>
      {body}
    </Page>
  )
}

function ChannelSettingsBlock({
  kind,
  c,
  chan,
  onChanged,
}: {
  kind: "steve" | "you"
  c: IConnection
  chan: ChannelAccount
  onChanged: () => void
}) {
  const t = useT()
  const [busy, act] = useBusy()
  const presets = kind === "steve" ? BOT_PRESETS : SELF_PRESETS
  const [v, setV] = useState(() => presetOf(presets, chan.rules))
  const [aiMark, setAiMark] = useState(chan.aiMark)
  const [delay, setDelay] = useState<string>(chan.sendDelay.set === null ? "default" : String(chan.sendDelay.set))
  const [trigger, setTrigger] = useState<Trigger | null>(chan.trigger)
  const [allSpaces, setAllSpaces] = useState<Space[] | null>(null)

  useEffect(() => {
    setV(presetOf(presets, chan.rules))
    setAiMark(chan.aiMark)
    setDelay(chan.sendDelay.set === null ? "default" : String(chan.sendDelay.set))
    setTrigger(chan.trigger)
  }, [chan, presets])

  useEffect(() => {
    if (kind !== "you" || !chan.trigger) return
    let live = true
    channelsApi.spaces().then((xs) => live && setAllSpaces(xs), () => live && setAllSpaces(chan.spaces))
    return () => { live = false }
  }, [c.id, kind, chan.trigger !== null])

  const caps = (area: string) => c.capabilities.find((a) => a.area === area)
  const sendAsYou = !!caps("send_as_you")?.caps.includes("msg.send_as_user")
  const noSend = kind === "you" && !sendAsYou

  const savePreset = async (nv: string) => {
    const pr = presets.find((x) => x.v === nv)
    if (!pr) return
    const old = v
    setV(nv)
    const ok = await act(() => channelsApi.patchAccount(c.id, { rules: pr.rules }), t("common:state.saved"))
    if (ok) onChanged()
    else setV(old)
  }

  const saveAiMark = async (on: boolean) => {
    const old = aiMark
    setAiMark(on)
    const ok = await act(() => channelsApi.patchAccount(c.id, { ai_mark: on }), t(on ? "channels:account.aiMarkOn" : "channels:account.aiMarkOff"))
    if (ok) onChanged()
    else setAiMark(old)
  }

  const saveDelay = async (nv: string) => {
    const old = delay
    setDelay(nv)
    const ok = await act(() => channelsApi.patchAccount(c.id, { send_delay_s: nv === "default" ? null : Number(nv) }), t("channels:account.sendDelaySaved"))
    if (ok) onChanged()
    else setDelay(old)
  }

  const saveTrigger = async (patch: Partial<Trigger>): Promise<boolean> => {
    if (!trigger) return false
    const old = trigger
    setTrigger({ ...old, ...patch })
    const ok = await act(() => channelsApi.patchAccount(c.id, { trigger: patch }), t("channels:account.triggerSaved"))
    if (ok) {
      onChanged()
      return true
    }
    setTrigger(old)
    return false
  }

  const options = [
    ...presets.map((x) => ({ v: x.v as string, l: t(`integrations:inst.preset.${x.v}`) })),
    ...(v === "custom" ? [{ v: "custom", l: t("integrations:inst.preset.custom") }] : []),
  ]
  const delayOptions = [
    { v: "default", l: t("channels:account.sendDelayDefault", { n: chan.sendDelay.def }) },
    ...SEND_DELAY_OPTIONS_S.map((n) => ({ v: String(n), l: t("channels:account.sendDelaySeconds", { n }) })),
  ]
  const spaces = allSpaces ?? chan.spaces

  return (
    <div className="mt-4 flex flex-col gap-2" data-channel-settings data-spaces-loaded={kind !== "you" || !chan.trigger || allSpaces !== null ? "true" : "false"}>
      <SectionLabel className="mb-0">{t("integrations:detail.channelSettings")}</SectionLabel>
      <Group>
        <Row title={kind === "steve" ? t("integrations:inst.defaultNew") : t("integrations:inst.defaultAny")} data-default-role={v}>
          {noSend ? (
            <span className="type-callout text-muted-foreground" data-default-locked>{t("integrations:inst.recordOnly")}</span>
          ) : v !== undefined ? (
            <Select align="end" testId={"default-role-" + kind} disabled={busy} value={v} onChange={(nv) => void savePreset(nv)} options={options} />
          ) : null}
          {busy && <Spinner className="size-3" />}
        </Row>

        {kind === "steve" && chan.persona && (
          <Row title={t("integrations:inst.persona")} onClick={() => go("#/channels/personas/" + chan.persona!.id)} data-persona>
            <span className="type-callout text-muted-foreground">{chan.persona.name}</span>
            <ChevronRightIcon className="size-4 text-tertiary" />
          </Row>
        )}

        {kind === "you" && trigger && (
          <>
            <Row
              title={t("integrations:detail.triggerEnable")}
              sub={trigger.on && c.status !== "ok" ? <Blocked data-blocked="trigger">{t("integrations:inst.botCommandBlocked", { status: CONN_STATUS[c.status]?.[0] ?? c.status })}</Blocked> : undefined}
              data-bot-trigger={trigger.on ? "on" : "off"}
            >
              <Switch
                checked={trigger.on}
                disabled={busy}
                onCheckedChange={(on) => void saveTrigger({ on })}
                aria-label={t("integrations:detail.triggerEnable")}
                data-trigger-on
              />
            </Row>

            <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5 sm:flex-row sm:items-center sm:justify-between" data-trigger-words>
              <span className="shrink-0 type-body">{t("integrations:detail.triggerWords")}</span>
              <TriggerWordsEditor words={trigger.words} busy={busy} onSave={saveTrigger} showAddButton />
            </div>
          </>
        )}

        {kind === "you" && (
          <Row title={t("channels:account.aiMarkTitle")}>
            <Switch
              aria-label={t("channels:account.aiMarkTitle")}
              checked={aiMark}
              disabled={busy}
              onCheckedChange={(on) => void saveAiMark(on)}
              data-detail-ai-mark
            />
          </Row>
        )}

        <Row title={t("channels:account.sendDelayTitle")}>
          <Select
            align="end"
            testId="detail-send-delay"
            disabled={busy}
            value={delay}
            onChange={(nv) => void saveDelay(nv)}
            options={delayOptions}
          />
        </Row>
      </Group>

      {kind === "you" && trigger && (
        <Disclosure label={t("integrations:detail.triggerMore")} data-trigger-more-toggle>
          <div className="pt-2" data-trigger-advanced>
            <Group>
              <TriggerAdvancedControls trigger={trigger} spaces={spaces} busy={busy} onSave={saveTrigger} />
            </Group>
          </div>
        </Disclosure>
      )}
    </div>
  )
}

function SharedVoiceNote({ bot, me }: { bot: ChannelAccount; me: ChannelAccount }) {
  const t = useT()
  const groups = (a: ChannelAccount) => (a.spaces ?? []).filter((s) => s.status === "active" && s.kind !== "dm")
  const mine = groups(me)
  const shared: Space[] = groups(bot).filter((s) => mine.some((m) => m.id === s.id))
  if (shared.length === 0) return null
  return (
    <div className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 px-1 type-footnote text-muted-foreground" data-voice-rule data-shared-groups={shared.length}>
      <span>{t("integrations:inst.sharedGroups")}</span>
      {shared.slice(0, 6).map((s) => (
        <a key={s.id} className="steve-link" href={"#/channels/space/" + s.id} data-shared-group>{s.name}</a>
      ))}
      {shared.length > 6 && <span>{t("integrations:inst.andMore", { count: shared.length })}</span>}
    </div>
  )
}

function MissingList({ rows }: { rows: MissingRow[] }) {
  return (
    <ul className="flex flex-col gap-1" data-missing-list>
      {rows.map((r) => (
        <li key={r.scope} className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5" data-missing={r.scope}>
          <span className="type-callout">{r.purpose}</span>
          <span className="type-footnote text-muted-foreground">
            {levelLabel(r.level)}{r.refused_at ? " · " + tr("integrations:inst.refusedAt", { time: tm(r.refused_at) }) : ""}
          </span>
        </li>
      ))}
    </ul>
  )
}

function BotPermissionsBlock({ c, app, onRechecked }: { c: IConnection; app?: FeishuAppDetail; onRechecked: () => void }) {
  const t = useT()
  const [busy, act] = useBusy()
  const rows = missingOf(c)
  const grant = app?.grant?.url ?? (app && rows.length ? feishuGrantUrl(app.domain, app.app_id, rows.map((r) => r.scope), true) : undefined)
  const check = async () => {
    const r = await act(() => accountsApi.test(c.id))
    if (r) {
      toast(r.status === "ok" ? t("integrations:inst.rechecked") : t("integrations:inst.checkedStatus", { status: CONN_STATUS[r.status]?.[0] ?? r.status }))
      onRechecked()
    }
  }
  return (
    <div className="flex flex-col gap-2 rounded-xl bg-muted/60 p-4" data-permissions-block="bot" data-missing-count={rows.length}>
      <div className="type-callout font-medium">{t("integrations:inst.botMissing", { count: rows.length })}</div>
      <MissingList rows={rows} />
      <div className="flex flex-wrap items-center gap-2 pt-1">
        {grant && (
          <Button size="sm" nativeButton={false} render={<a href={grant} target="_blank" rel="noreferrer noopener" data-grant-link={app?.grant?.from ?? "steve"} />}>
            <ExternalLinkIcon />{t("integrations:inst.grant")}
          </Button>
        )}
        {app && (
          <Button size="sm" variant="outline" nativeButton={false} render={<a href={app.publish_url} target="_blank" rel="noreferrer noopener" data-publish-link />}>
            {t("integrations:inst.publish")}<ExternalLinkIcon />
          </Button>
        )}
        <Button size="sm" variant="outline" disabled={busy} onClick={() => void check()} data-recheck>
          {busy ? <Spinner /> : <RefreshCwIcon />}{t("integrations:inst.recheckDone")}
        </Button>
      </div>
    </div>
  )
}

function UserPermissionsBlock({
  c,
  app,
  appConn,
  side,
}: {
  c: IConnection
  app?: FeishuAppDetail
  appConn?: IConnection
  side: IAdapter | null
}) {
  const t = useT()
  const rows = missingOf(c)
  const d = userOf(c)
  const via = d?.app_connection ?? appConn?.id
  return (
    <div className="flex flex-col gap-2 rounded-xl bg-muted/60 p-4" data-permissions-block="you" data-missing-count={rows.length}>
      <div className="type-callout font-medium">
        {rows.length > 0 ? t("integrations:inst.youMissing", { count: rows.length }) : t("integrations:inst.reauthExpired")}
      </div>
      {rows.length > 0 && <MissingList rows={rows} />}
      <div className="flex flex-wrap items-center gap-2 pt-1">
        <SelfButtons app={via ?? ""} disabled={!via} label={t("integrations:inst.reauth")} scopes={rows.map((x) => x.scope)} reauthOf={c.id} side={side} />
      </div>
      {rows.length > 0 && app && (
        <div className="type-footnote text-muted-foreground">
          <Trans
            t={t}
            i18nKey="integrations:inst.consoleHint"
            components={{ a: <a className="steve-link" href={feishuGrantUrl(app.domain, app.app_id, rows.map((x) => x.scope), false)} target="_blank" rel="noreferrer noopener" data-user-grant-link /> }}
          />
        </div>
      )}
    </div>
  )
}
