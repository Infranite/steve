/* Single-connection detail view (#/integrations/connections/:id?focus=<domain>):
 * one account = one card, showing only the capabilities this connection actually has, direct jumps to its linked data,
 * live capability toggles, and abnormal-only status badges. */
import { useEffect, useState } from "react"
import { Trans } from "react-i18next"
import {
  ArrowUpRightIcon,
  BanIcon,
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
  XIcon,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { Spinner } from "@/components/ui/spinner"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Badge } from "@/components/affect/badge-clean"
import { IntegrationRow } from "@/components/affect/integration-settings-clean"
import { Disclosure, Empty, go, Group, Page, Row, SectionLabel, Segmented } from "@/ui"
import { Select } from "@/view-shared"
import { t as tr, useT } from "@/i18n"
import { tm, toast } from "@/store"
import { useBusy } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { hasExternalWritePolicy, ServiceWritePolicy } from "@/accounts/write-policy"
import { accountsApi, CONN_STATUS } from "@/api/accounts"
import {
  attentionOf,
  channelsApi,
  isDm,
  spaceTitle,
  TRIGGER_ALL_DMS,
  TRIGGER_EVERYWHERE,
  type ChannelAccount,
  type Rule,
  type Space,
  type Trigger,
} from "@/api/channels"
import { ScopePicker } from "@/channels/account"
import {
  MAX_IGNORE_PREFIXES,
  MAX_IGNORE_PREFIX_LEN,
  MAX_TRIGGER_WORDS,
  SEND_DELAY_OPTIONS_S,
  TRIGGER_SCOPE_PREVIEW_MAX,
  prepareTriggerWordAdd,
  triggerScopeKind,
  triggerWhoKind,
} from "@/channels/trigger-model"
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
  capabilitiesInDomain,
  displayableHandle,
  findResolvedConnection,
  siblingConnections,
  type ConnectionAttention,
  type ResolvedConnection,
} from "@/integrations/connections-model"
import { selfSideOf } from "@/integrations/sides"
import { SelfButtons } from "@/integrations/feishu"
import { CalendarSection } from "@/integrations/calendar"
import { CleanupDialog, DisconnectDialog } from "@/integrations/disconnect"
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
  repo: "#/github",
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

function capabilityCodesOf(cap: CapState, available: string[]): string[] {
  if (cap.caps.length > 0) return cap.caps
  if (cap.area === "channel") return available.filter((c) => c === "msg.receive" || c === "msg.send")
  if (cap.area === "send_as_you") return available.filter((c) => c === "msg.send_as_user")
  if (cap.area === "calendar") return available.filter((c) => c.startsWith("cal."))
  if (cap.area === "mail") return available.filter((c) => c.startsWith("mail."))
  if (cap.area === "repo") return available.filter((c) => c.startsWith("repo."))
  if (cap.area === "directory") return available.filter((c) => c.startsWith("directory."))
  return []
}

export function ConnectionDetailView({
  connId,
  focus,
  x,
  reload,
}: {
  connId: string
  focus?: string
  x: Integrations
  reload: () => void
}) {
  const t = useT()
  const resolved = findResolvedConnection(x, connId)
  const back: [string, string] = ["#/integrations", t("integrations:page.title")]
  if (!resolved) {
    return (
      <Page title={t("integrations:page.title")} back={back}>
        <Empty title={t("integrations:detail.notFound")} sub={t("integrations:detail.notFoundSub")} />
      </Page>
    )
  }
  return <DetailBody resolved={resolved} focus={focus} x={x} reload={reload} />
}

function DetailBody({
  resolved,
  focus,
  x,
  reload,
}: {
  resolved: ResolvedConnection
  focus?: string
  x: Integrations
  reload: () => void
}) {
  const t = useT()
  const c = resolved.connection
  const p = resolved.provider
  const name = c.name || c.handle
  const isBot = c.identity === "bot" || c.identity === "app"
  const kind: "steve" | "you" = isBot ? "steve" : "you"
  const app = appOf(c)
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
  const appConn = siblings.find((s) => s.connection.identity === "bot" || s.connection.identity === "app")?.connection

  const C = useHubQuery(
    ["integrations", "channels", "detail", c.id],
    () => (hasIm ? channelsApi.accounts() : Promise.resolve([])),
    { events: ["connection", "space", "channel"] },
  )
  const chans = C.data ?? null
  const chan = chans?.find((a) => a.connection.id === c.id) ?? null
  const siblingChan = siblings.length > 0 ? chans?.find((a) => a.connection.id === siblings[0].connection.id) ?? null : null

  const [capBusy, actCap] = useBusy()
  const [testBusy, actTest] = useBusy()
  const [pauseBusy, actPause] = useBusy()
  const [localCaps, setLocalCaps] = useState<string[] | null>(null)
  const [leave, setLeave] = useState(false)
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

  const toggleCapCodes = async (codes: string[], on: boolean) => {
    if (codes.length === 0) return
    const prev = enabledCaps
    const next = on
      ? [...new Set([...prev, ...codes])]
      : prev.filter((x) => !codes.includes(x))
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
  const metaParts: string[] = [resolved.providerName]
  if (c.plugin_id && c.plugin_id !== resolved.providerId) metaParts.push(c.plugin_id)
  if (c.identity === "bot") metaParts.push(t("integrations:view.botTag"))
  if (handle) metaParts.push(handle)

  const linked = (c.linked ?? []).filter((l) => l.count > 0 || (l.errors ?? 0) > 0)
  const missing = missingOf(c)
  const showPermissions = c.installed && (missing.length > 0 || c.status === "reauth")
  const primaryDomain = resolved.domains[0] ?? "im"

  return (
    <Page
      title={
        <span className="inline-flex flex-wrap items-center gap-2.5">
          <span>{name}</span>
          <AttentionBadge attention={resolved.attention} />
        </span>
      }
      sub={metaParts.join(" · ")}
      lead={
        <span className="grid size-11 place-items-center rounded-xl bg-card shadow-[var(--lift)]">
          <DomainGlyph domain={primaryDomain} className="size-5 text-muted-foreground" />
        </span>
      }
      toolbar={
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
      }
      back={["#/integrations", t("integrations:page.title")]}
      max={760}
    >
      {leave && (
        <DisconnectDialog
          title={t("integrations:inst.disconnectWhat", { what: name })}
          name={name}
          leaving={[{ id: c.id, label: name, stops: isBot ? t("integrations:inst.stopsSteve") : t("integrations:inst.stopsYou") }]}
          onClose={() => setLeave(false)}
          onDone={() => { setLeave(false); reload(); go("#/integrations") }}
          keptNote={nativeFeishu ? t("integrations:inst.keptNoteFeishu") : undefined}
        />
      )}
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
              {imCaps.map((cap) => {
                const codes = capabilityCodesOf(cap, availableCaps)
                const toggleable = c.installed && codes.length > 0 && codes.every((code) => availableCaps.includes(code))
                const checked = codes.length > 0 ? codes.every((code) => enabledCaps.includes(code)) : cap.state === "on"
                return (
                  <Row
                    key={cap.area}
                    title={
                      <span className="inline-flex flex-wrap items-center gap-2">
                        <span>{areaLabel(cap.area)}</span>
                        {cap.state === "missing" && (
                          <Badge tone="warning" dot>{t("integrations:inst.cap.missing")}</Badge>
                        )}
                      </span>
                    }
                    sub={cap.state === "missing" && cap.missing_scopes.length > 0 ? cap.missing_scopes.join(", ") : undefined}
                    data-cap-area={cap.area}
                    data-cap-state={cap.state}
                  >
                    {toggleable && (
                      <Switch
                        checked={checked}
                        disabled={capBusy || cap.state === "missing"}
                        onCheckedChange={(on) => void toggleCapCodes(codes, on)}
                        aria-label={areaLabel(cap.area)}
                        data-cap-toggle={codes[0]}
                      />
                    )}
                  </Row>
                )
              })}
              {c.identity === "self" && hasExternalWritePolicy(c.detail) && (
                <IntegrationRow
                  title={t("accounts:writePolicy.hub")}
                  hint={t(enabledCaps.includes("msg.send_as_user") ? "accounts:writePolicy.hubOnNote" : "accounts:writePolicy.hubOffNote")}
                  data-hub-write-policy={enabledCaps.includes("msg.send_as_user") ? "on" : "off"}
                >
                  <a href={"#/accounts/" + c.account_id} className="inline-flex items-center gap-1 type-footnote text-muted-foreground hover:text-foreground">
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
            {availableCaps.includes("cal.read") && (
              <div className="mb-2">
                <Group>
                  <Row title={t("api:cap.calRead")} data-cap-area="calendar">
                    <Switch
                      checked={enabledCaps.includes("cal.read")}
                      disabled={capBusy}
                      onCheckedChange={(on) => void toggleCapCodes(["cal.read"], on)}
                      aria-label={t("api:cap.calRead")}
                      data-cap-toggle="cal.read"
                    />
                  </Row>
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
                const codes = capabilityCodesOf(cap, availableCaps)
                const toggleable = c.installed && codes.length > 0 && codes.every((code) => availableCaps.includes(code))
                const checked = codes.length > 0 ? codes.every((code) => enabledCaps.includes(code)) : cap.state === "on"
                const href = DOMAIN_LINK_HREF[domain]
                const linkKey = DOMAIN_LINK_LABEL[domain]
                return (
                  <Row
                    key={cap.area}
                    title={
                      <span className="inline-flex flex-wrap items-center gap-2">
                        <span>{areaLabel(cap.area)}</span>
                        {cap.state === "missing" && <Badge tone="warning" dot>{t("integrations:inst.cap.missing")}</Badge>}
                      </span>
                    }
                    sub={cap.state === "missing" && cap.missing_scopes.length > 0 ? cap.missing_scopes.join(", ") : undefined}
                    data-detail-section={domain}
                    data-cap-area={cap.area}
                    data-cap-state={cap.state}
                  >
                    <div className="flex items-center gap-2.5">
                      {href && linkKey && (
                        <a href={href} className="inline-flex items-center gap-0.5 type-footnote text-blue hover:underline">
                          {t(`integrations:detail.${linkKey}`)}<ArrowUpRightIcon className="size-3" />
                        </a>
                      )}
                      {toggleable && (
                        <Switch
                          checked={checked}
                          disabled={capBusy || cap.state === "missing"}
                          onCheckedChange={(on) => void toggleCapCodes(codes, on)}
                          aria-label={areaLabel(cap.area)}
                          data-cap-toggle={codes[0]}
                        />
                      )}
                    </div>
                  </Row>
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
            <Button size="sm" variant="ghost" className="text-destructive" onClick={() => setLeave(true)} data-disconnect-identity={kind}>
              {t("integrations:detail.disconnect")}
            </Button>
          </div>
        </div>
      </div>
    </Page>
  )
}

type TriggerScope = "all" | "dms" | "some"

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
  const [word, setWord] = useState("")
  const [prefix, setPrefix] = useState("")
  const [picking, setPicking] = useState(false)
  const [some, setSome] = useState(false)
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

  const saveTrigger = async (patch: Partial<Trigger>, toastMsg?: string): Promise<boolean> => {
    if (!trigger) return false
    const old = trigger
    setTrigger({ ...old, ...patch })
    const ok = await act(() => channelsApi.patchAccount(c.id, { trigger: patch }), toastMsg)
    if (ok) {
      onChanged()
      return true
    }
    setTrigger(old)
    return false
  }

  const addTriggerWord = async () => {
    if (!trigger) return
    const res = prepareTriggerWordAdd(word, trigger.words)
    if (!res.ok) {
      if (res.reason === "invalid") toast(t("channels:trigger.invalid"))
      if (res.reason !== "invalid") setWord("")
      return
    }
    const ok = await saveTrigger({ words: [...trigger.words, res.word] }, t("channels:account.triggerSaved"))
    if (ok) setWord("")
  }

  const removeTriggerWord = (w: string) => {
    if (!trigger) return
    void saveTrigger({ words: trigger.words.filter((x) => x !== w) }, t("channels:account.triggerSaved"))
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
  const scope: TriggerScope = trigger ? (some ? "some" : triggerScopeKind(trigger.where, TRIGGER_EVERYWHERE, TRIGGER_ALL_DMS)) : "all"
  const chosen = trigger ? trigger.where.filter((x) => x !== TRIGGER_ALL_DMS && x !== TRIGGER_EVERYWHERE) : []
  const byId = new Map(spaces.map((x) => [x.id, x]))
  const blocked = spaces.filter((x) => attentionOf(x) === "blocked")
  const blockedHere = scope === "all" ? blocked : scope === "dms" ? blocked.filter(isDm) : blocked.filter((x) => chosen.includes(x.id))
  const word0 = trigger?.words[0] ?? "/bot"
  const whoKind = trigger ? triggerWhoKind(trigger.who) : "me"

  const setScope = (next: TriggerScope) => {
    if (next === "some") {
      setSome(true)
      if (!chosen.length) setPicking(true)
      return
    }
    setSome(false)
    void saveTrigger({ where: [next === "all" ? TRIGGER_EVERYWHERE : TRIGGER_ALL_DMS] }, t("channels:account.triggerSaved"))
  }

  const ignorePrefixes = trigger?.ignore_prefixes ?? []

  return (
    <div className="mt-4 flex flex-col gap-2" data-channel-settings>
      <SectionLabel className="mb-0">{t("integrations:detail.channelSettings")}</SectionLabel>
      <Group>
        <Row title={kind === "steve" ? t("integrations:inst.defaultNew") : t("integrations:inst.defaultAny")} data-default-role={v}>
          {noSend ? (
            <span className="type-callout text-muted-foreground" data-default-locked>{t("integrations:inst.recordOnly")}</span>
          ) : v !== undefined ? (
            <Select align="end" testId={"default-role-" + kind} value={v} onChange={(nv) => void savePreset(nv)} options={options} />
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
                onCheckedChange={(on) => void saveTrigger({ on }, t("channels:account.triggerSaved"))}
                aria-label={t("integrations:detail.triggerEnable")}
                data-trigger-on
              />
            </Row>

            <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5 sm:flex-row sm:items-center sm:justify-between" data-trigger-words>
              <span className="shrink-0 type-body">{t("integrations:detail.triggerWords")}</span>
              <div className="flex min-w-0 flex-wrap items-center gap-1.5 sm:justify-end">
                {trigger.words.map((w) => (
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
                      onClick={() => removeTriggerWord(w)}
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
                    void addTriggerWord()
                  }}
                >
                  <Input
                    aria-label={t("channels:trigger.addAria")}
                    className="h-7 w-24 rounded-full font-mono md:type-footnote"
                    placeholder={t("channels:trigger.addPlaceholder")}
                    value={word}
                    disabled={busy || trigger.words.length >= MAX_TRIGGER_WORDS}
                    onChange={(e) => setWord(e.target.value)}
                    data-trigger-word-input
                  />
                  <Button
                    type="submit"
                    size="xs"
                    variant="outline"
                    disabled={busy || !word.trim() || trigger.words.length >= MAX_TRIGGER_WORDS}
                    data-trigger-word-add
                  >
                    {t("channels:trigger.addPrefix")}
                  </Button>
                </form>
              </div>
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
                              void saveTrigger({ where: rest.length ? rest : [TRIGGER_EVERYWHERE] }, t("channels:account.triggerSaved"))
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
                      void saveTrigger({ who: [next === "anyone" ? "*" : "me"] }, t("channels:account.triggerSaved"))
                    }
                  }}
                  options={[
                    ["me", t("channels:trigger.whoMe")],
                    ["anyone", t("channels:trigger.whoAnyone")],
                    ...(whoKind === "some" ? [["some", t("channels:trigger.whoSome", { count: trigger.who.filter((x) => x !== "me").length })] as const] : []),
                  ] as any}
                />
              </div>

              <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5" data-trigger-reply={trigger.reply ?? "thread"}>
                <div className="type-body">{t("channels:trigger.reply")}</div>
                <Segmented
                  full
                  className="w-full"
                  size="sm"
                  value={trigger.reply ?? "thread"}
                  onChange={(next) => void saveTrigger({ reply: next }, t("channels:account.triggerSaved"))}
                  options={[
                    ["thread", t("channels:trigger.replyThread")],
                    ["quote", t("channels:trigger.replyQuote")],
                    ["message", t("channels:trigger.replyMessage")],
                  ] as const}
                />
              </div>

              <Row title={t("channels:trigger.mark")}>
                <Switch
                  aria-label={t("channels:trigger.markAria")}
                  checked={trigger.mark}
                  disabled={busy}
                  onCheckedChange={(on) => void saveTrigger({ mark: on }, t("channels:account.triggerSaved"))}
                  data-trigger-mark
                />
              </Row>

              <div className="flex min-w-0 flex-col gap-2 px-2 py-2.5" data-trigger-ignore>
                <div className="type-body">{t("channels:trigger.ignorePrefixes")}</div>
                {ignorePrefixes.length > 0 && (
                  <div className="flex flex-wrap gap-1">
                    {ignorePrefixes.map((p) => (
                      <span key={p} className="inline-flex min-w-0 max-w-full items-center gap-1 rounded-full bg-muted px-2 py-1 type-footnote">
                        <span className="break-all font-mono">{p}</span>
                        <button
                          type="button"
                          aria-label={t("channels:trigger.removePrefix", { prefix: p })}
                          disabled={busy}
                          onClick={() => void saveTrigger({ ignore_prefixes: ignorePrefixes.filter((x) => x !== p) }, t("channels:account.triggerSaved"))}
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
                    void saveTrigger({ ignore_prefixes: [...ignorePrefixes, trimmed] }, t("channels:account.triggerSaved")).then((ok) => {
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
            </Group>
          </div>
        </Disclosure>
      )}

      {picking && trigger && (
        <ScopePicker
          spaces={spaces}
          chosen={chosen}
          onClose={() => setPicking(false)}
          onSave={async (ids) => {
            const ok = await saveTrigger({ where: ids.length ? ids : [TRIGGER_EVERYWHERE] }, t("channels:account.triggerSaved"))
            if (ok) {
              setPicking(false)
              setSome(ids.length > 0)
            }
          }}
          busy={busy}
        />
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
