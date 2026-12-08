/* Settings · My devices · Machines list (#/settings/mydevices): one 2-line clickable row/card per Node (local first),
 * strictly obeying: 1 card = 1 entry, zero decorative machine icons, compact inline load bars,
 * HoverCard on bound Bots, and collapsible archived-empty-device footer. */
import { PlusIcon } from "lucide-react"
import { useT } from "@/i18n"
import { num } from "@/i18n/format"
import { ActorAvatar } from "@/components/actor-avatar"
import { Button } from "@/components/ui/button"
import { HoverCard } from "@/components/affect/hover-card-clean"
import { Tooltip } from "@/components/affect/tooltip-clean"
import { go, Loading, openSheet } from "@/ui"
import { deviceWorkEvidence, useStore } from "@/store"
import type { RNodeBoundBot, RVitals } from "@/api"
import { fillTone, hostLine, hostOf, linkRoute, loadPct, memPct, nodeStatus, statusText, type NodeView } from "@/device-model"
import { useDevices } from "@/devices-data"
import { deviceGroups } from "@/devices-work"
import { harnessSummary } from "@/node-harness-model"
import { Chip, StatusDot } from "@/devices-ui"
import { nodeHref, type NodeTab } from "@/node-detail-model"
import { cn } from "cn"

export { nodeHref }

/** Active agent/session counts tracked on one Node. */
export function agentsLine(v: NodeView): { n: number; working: number } {
  if (v.device && deviceWorkEvidence().loaded) {
    const g = deviceGroups(v.device.id)
    return { n: g.attention.length + g.current.length, working: g.running }
  }
  return { n: v.running ?? 0, working: v.running ?? 0 }
}

function LoadMeter({ label, pct }: { label: string; pct: number | null }) {
  const fill = pct != null ? pct / 100 : null
  const tone = fillTone(fill)
  const clamped = pct == null ? 0 : Math.max(0, Math.min(100, pct))
  return (
    <span className="inline-flex items-center gap-1.5 tabular-nums text-muted-foreground">
      <span>{label}</span>
      <span className="text-foreground">{pct != null ? `${num(pct)}%` : "—"}</span>
      <span className="devices-meter-track" aria-hidden>
        <span
          className="devices-meter-fill"
          data-tone={tone}
          style={{ width: `${pct != null ? clamped : 0}%` }}
        />
      </span>
    </span>
  )
}

function BoundBotsCard({ bots }: { bots: RNodeBoundBot[] }) {
  const t = useT()
  if (bots.length === 0) {
    return (
      <div className="max-w-72 type-footnote text-muted-foreground" data-node-bot-hovercard>
        {t("devices:card.noBoundBots")}
      </div>
    )
  }
  return (
    <div className="flex max-w-72 flex-col gap-2" data-node-bot-hovercard>
      <div className="type-footnote font-medium text-foreground">{t("devices:card.boundBotsTitle")}</div>
      <ul className="flex flex-col gap-1.5">
        {bots.map((bot) => (
          <li key={bot.id} className="flex items-center gap-2 type-footnote">
            <ActorAvatar actorId={bot.id} name={bot.name} size={20} tooltip={false} />
            <span className="min-w-0 flex-1 truncate text-foreground">{bot.name}</span>
            <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
              {bot.harness}
            </span>
          </li>
        ))}
      </ul>
    </div>
  )
}

function MachineTooltipContent({ v, host, facts }: { v: NodeView; host: ReturnType<typeof hostOf>; facts: string }) {
  const t = useT(), route = linkRoute(v)
  const parts = [
    facts,
    host.hostname,
    route ? t(`devices:route.${route}`) + (v.node?.link?.tls ? " · TLS" : "") : "",
    v.version ? `v${v.version}` : "",
  ].filter(Boolean)
  if (!parts.length) return v.id
  return <span className="tabular-nums">{parts.join(" · ")}</span>
}

/** One Node card: strictly 2 lines, entire card clickable to open the Node page. */
export function NodeCard({
  v,
  hrefFor = nodeHref,
}: {
  v: NodeView
  hrefFor?: (id: string, tab?: NodeTab) => string
}) {
  const t = useT(), { hubVersion, vitals, harnesses, harnessesError } = useDevices()
  useStore()
  const vit: RVitals | undefined = vitals?.[v.id]
  const l = v.linked ? vit?.latest : undefined
  const s = nodeStatus(v, hubVersion), host = hostOf(v, vit?.latest), facts = hostLine(host)
  const lp = loadPct(l), mp = memPct(l)
  const harness = harnessesError ? t("devices:harness.readFailed") : harnessSummary(v, harnesses?.[v.id], hubVersion)
  const name = v.local ? t("devices:map.localNode") : v.name
  const boundBots = v.boundBots ?? []
  const running = v.running ?? 0
  const max = v.max
  const sess30d = v.sessions30d ?? 0
  const open = () => go(hrefFor(v.id))

  return (
    <div
      role="button"
      tabIndex={0}
      className={cn("devices-node-row", !v.linked && "opacity-75")}
      onClick={open}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault()
          open()
        }
      }}
      data-node-row={v.id}
      data-node-card={s.kind}
    >
      {/* Line 1: name + status on left, compact sessions + CPU + Memory load bars on right */}
      <div className="flex min-w-0 flex-wrap items-center justify-between gap-x-4 gap-y-1">
        <div className="flex min-w-48 max-w-full flex-1 items-center gap-2">
          <Tooltip content={<MachineTooltipContent v={v} host={host} facts={facts} />}>
            <span className="min-w-0 truncate type-headline text-foreground" data-node-name>{name}</span>
          </Tooltip>
          {v.local && <Chip>{t("devices:map.builtIn")}</Chip>}
          <span className="inline-flex shrink-0 items-center gap-1.5 type-footnote text-muted-foreground" data-node-status={s.kind}>
            <StatusDot status={s} />
            <span>{s.kind === "online" ? t("devices:status.online") : statusText(s)}</span>
          </span>
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1 type-footnote tabular-nums">
          <span className="text-muted-foreground" data-node-agents={running}>
            {t("devices:card.runningCount")} <span className="text-foreground">{max != null ? `${running}/${max}` : running}</span>
          </span>
          <span data-metric="cpu"><LoadMeter label={t("devices:vitals.cpuShort")} pct={lp} /></span>
          <span data-metric="memory"><LoadMeter label={t("devices:vitals.memShort")} pct={mp} /></span>
        </div>
      </div>

      {/* Line 2: active AI tools on left, bound Bots (HoverCard) + 30d sessions on right */}
      <div className="flex min-w-0 flex-wrap items-center justify-between gap-x-4 gap-y-1 type-footnote">
        <span className="min-w-0 flex-1 truncate text-muted-foreground" title={harness} data-node-harness>
          {harness}
        </span>
        <span className="flex shrink-0 items-center gap-2 tabular-nums">
          <HoverCard side="bottom" align="end" content={<BoundBotsCard bots={boundBots} />}>
            <span
              tabIndex={0}
              className="devices-link"
              onClick={(e) => e.stopPropagation()}
              onKeyDown={(e) => e.stopPropagation()}
              data-node-bound-bots={boundBots.length}
            >
              {t("devices:card.boundBots", { count: boundBots.length })}
            </span>
          </HoverCard>
          <span className="text-tertiary" aria-hidden>·</span>
          <span className="text-muted-foreground" data-node-sessions-30d={sess30d}>
            {t("devices:card.sessions30d", { count: sess30d })}
          </span>
        </span>
      </div>
    </div>
  )
}

/** Machine list with compact header, archived ghost-device toggle, and revoked foldout. */
export function NodesGrid({
  action = true,
  hrefFor = nodeHref,
}: {
  action?: boolean
  hrefFor?: (id: string, tab?: NodeTab) => string
}) {
  const t = useT(), { views, archivedCount, includeArchived, setIncludeArchived, nodesRead, nodesError } = useDevices()
  const live = views.filter((v) => v.state !== "revoked" && !v.autoArchived)
  const gone = views.filter((v) => v.state === "revoked")

  return (
    <section className="flex min-w-0 flex-col gap-3" data-nodes>
      <header className="flex flex-wrap items-center justify-between gap-2">
        <h2 className="type-headline text-foreground">{t("devices:nodes.title", { n: live.length })}</h2>
        {action && (
          <Button size="sm" variant="outline" onClick={() => openSheet("addDevice", { kind: "node" })} data-pair>
            <PlusIcon />{t("devices:nodes.add")}
          </Button>
        )}
      </header>
      {nodesError && (
        <p role="alert" className="rounded-lg bg-destructive/10 px-3 py-2 type-callout text-destructive" data-node-error>
          {t("devices:nodes.unavailable")} · {nodesError}
        </p>
      )}
      {!nodesRead && !nodesError && !live.length ? (
        <Loading className="py-8" />
      ) : (
        <div className="flex flex-col gap-2">
          {live.map((v) => <NodeCard key={v.id} v={v} hrefFor={hrefFor} />)}
        </div>
      )}

      {(archivedCount > 0 || includeArchived || gone.length > 0) && (
        <div className="flex flex-wrap items-center gap-x-4 gap-y-2 pt-1 type-footnote text-muted-foreground">
          {(archivedCount > 0 || includeArchived) && (
            <button
              type="button"
              className="devices-link"
              onClick={() => setIncludeArchived(!includeArchived)}
              data-nodes-archived-toggle
            >
              {includeArchived ? t("devices:nodes.hideArchived") : t("devices:nodes.showArchived", { count: archivedCount })}
            </button>
          )}
          {gone.length > 0 && (
            <details className="w-full" data-nodes-revoked>
              <summary className="cursor-pointer py-1 hover:text-foreground">
                {t("devices:nodes.revokedN", { count: gone.length })}
              </summary>
              <div className="mt-2 flex flex-col gap-1 opacity-75">
                {gone.map((v) => (
                  <button
                    key={v.id}
                    type="button"
                    className="flex items-center justify-between rounded-lg px-3 py-1.5 text-left type-callout hover:bg-accent/60"
                    onClick={() => go(hrefFor(v.id))}
                    data-node-row={v.id}
                  >
                    <span className="min-w-0 flex-1 truncate">{v.name}</span>
                    <span className="type-footnote text-muted-foreground">{t(`devices:status.${nodeStatus(v).kind}`)}</span>
                  </button>
                ))}
              </div>
            </details>
          )}
        </div>
      )}
    </section>
  )
}
