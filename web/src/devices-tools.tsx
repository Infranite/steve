/* By-Tool cross-machine overview: aggregates each AI tool across all live Nodes,
 * showing ready machine coverage, serving Bots with real avatars, default model per machine,
 * and a gentle hint when different machines report different default models for a Bot following default. */
import { useState } from "react"
import { ChevronDownIcon } from "lucide-react"
import { ActorAvatar } from "@/components/actor-avatar"
import { Badge } from "@/components/affect/badge-clean"
import { HarnessMark } from "@/components/harness-mark"
import { go, Loading } from "@/ui"
import { useDevices } from "@/devices-data"
import { useT } from "@/i18n"
import { nodeHref, type NodeTab } from "@/node-detail-model"
import { aggregateToolsAcrossNodes, type AggregatedToolView, type ToolNodePresence } from "@/node-harness-model"
import { cn } from "cn"

function ToolRow({
  tool,
  hrefFor,
}: {
  tool: AggregatedToolView
  hrefFor: (id: string, tab: NodeTab) => string
}) {
  const t = useT()
  return (
    <div className="harness-tool-row" data-tool-row={tool.id}>
      <div className="flex flex-wrap items-center gap-3">
        <HarnessMark harness={tool.id} className="size-4 shrink-0" />
        <span className="type-callout font-medium text-foreground">{tool.name}</span>
        <span className="type-footnote tabular-nums text-muted-foreground">
          {t("devices:tools.readyCoverage", { ready: tool.readyNodes, total: tool.totalNodes })}
        </span>
        {tool.sessions30d > 0 && (
          <span className="type-footnote tabular-nums text-muted-foreground">
            {t("devices:card.sessions30d", { count: tool.sessions30d })}
          </span>
        )}
        {tool.servingBots.length > 0 && (
          <span className="ml-auto flex flex-wrap items-center gap-2">
            {tool.servingBots.map((bot) => (
              <span key={bot.bot_id} className="inline-flex items-center gap-1.5 type-footnote text-foreground">
                <ActorAvatar actorId={bot.bot_id} name={bot.name} size={18} tooltip={false} />
                <span>{bot.name}</span>
                {bot.model && (
                  <span className="font-mono text-[11.5px] text-muted-foreground">
                    {bot.model}
                  </span>
                )}
              </span>
            ))}
          </span>
        )}
      </div>

      {tool.hasDefaultDrift && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg bg-attention/10 px-3 py-1.5 type-footnote" data-tool-drift={tool.id}>
          <span className="text-attention">{t("devices:tools.driftHint")}</span>
          <a
            href="#/bots"
            className="devices-link shrink-0 font-medium"
            onClick={(e) => {
              e.preventDefault()
              go("#/bots")
            }}
            data-tool-drift-fix={tool.id}
          >
            {t("devices:tools.pinBotModel")}
          </a>
        </div>
      )}

      <div className="flex flex-col divide-y divide-border/50 rounded-lg bg-muted/30">
        {tool.perNode.map((p) => (
          <ToolMachineLine key={p.nodeId} presence={p} hrefFor={hrefFor} />
        ))}
      </div>
    </div>
  )
}

function ToolMachineLine({
  presence: p,
  hrefFor,
}: {
  presence: ToolNodePresence
  hrefFor: (id: string, tab: NodeTab) => string
}) {
  const t = useT()
  const ok = p.linked && p.available === true && p.takeover !== "disabled"
  const dotCls = p.takeover === "disabled"
    ? "bg-muted-foreground/40"
    : !p.linked
      ? "bg-muted-foreground/50"
      : ok
        ? "bg-success"
        : p.takeover === "managed"
          ? "bg-destructive"
          : "bg-attention"

  return (
    <button
      type="button"
      className="flex w-full min-w-0 flex-wrap items-center gap-x-3 gap-y-1 px-3 py-2 text-left type-footnote hover:bg-accent/50"
      onClick={() => go(hrefFor(p.nodeId, "harness"))}
      data-tool-node={p.nodeId}
    >
      <span className={cn("size-2 shrink-0 rounded-full", dotCls)} aria-hidden />
      <span className="min-w-0 font-medium text-foreground">{p.local ? t("devices:map.localNode") : p.nodeName}</span>
      {p.version && <span className="font-mono text-muted-foreground">{p.version}</span>}
      {p.defaultModel ? (
        <span className="min-w-0 truncate text-muted-foreground">
          <code className="font-mono text-foreground/90">{p.defaultModel}</code>
        </span>
      ) : p.degradedReason ? (
        <span className="text-attention">{t(`devices:harness.reasonBadge.${p.degradedReason}`)}</span>
      ) : !p.linked ? (
        <span className="text-muted-foreground">{t("devices:work.offline")}</span>
      ) : !p.installed ? (
        <span className="text-muted-foreground">{t("devices:tools.notInstalled")}</span>
      ) : null}
      <span className="ml-auto shrink-0 text-muted-foreground">
        {t(`devices:harness.takeover.${p.takeover === "managed" ? "in_use" : p.takeover === "standby" ? "available" : "collapsed"}`)}
      </span>
    </button>
  )
}

export function DevicesToolsView({
  hrefFor = nodeHref,
}: {
  hrefFor?: (id: string, tab: NodeTab) => string
} = {}) {
  const t = useT()
  const { views, harnesses, nodesRead, harnessesError } = useDevices()
  const [collapsedOpen, setCollapsedOpen] = useState(false)

  if (!nodesRead && !views.length) return <Loading className="py-8" />

  const grouped = aggregateToolsAcrossNodes(views, harnesses)
  const inUse = grouped.filter((g) => g.section === "in_use")
  const available = grouped.filter((g) => g.section === "available")
  const collapsed = grouped.filter((g) => g.section === "collapsed")

  return (
    <section className="flex min-w-0 flex-col gap-4" data-devices-tools>
      {harnessesError && (
        <p className="type-footnote text-attention">{t("devices:harness.readFailed")}</p>
      )}
      {grouped.length === 0 ? (
        <div className="devices-surface px-4 py-6 text-center type-callout text-muted-foreground">
          {t("devices:harness.unreported")}
        </div>
      ) : (
        <>
          {inUse.length > 0 && (
            <div className="flex flex-col gap-2" data-tools-section="in_use">
              <div className="flex items-center gap-2">
                <h2 className="type-headline text-foreground">{t("devices:harness.section.in_use")}</h2>
                <Badge tone="neutral" size="sm" count={inUse.length} />
              </div>
              <div className="harness-tool-list">
                {inUse.map((tool) => <ToolRow key={tool.id} tool={tool} hrefFor={hrefFor} />)}
              </div>
            </div>
          )}

          {available.length > 0 && (
            <div className="flex flex-col gap-2" data-tools-section="available">
              <div className="flex items-center gap-2">
                <h2 className="type-headline text-foreground">{t("devices:harness.section.available")}</h2>
                <Badge tone="neutral" size="sm" count={available.length} />
              </div>
              <div className="harness-tool-list">
                {available.map((tool) => <ToolRow key={tool.id} tool={tool} hrefFor={hrefFor} />)}
              </div>
            </div>
          )}

          {collapsed.length > 0 && (
            <div className="flex flex-col gap-2" data-tools-section="collapsed" data-open={collapsedOpen ? "true" : "false"}>
              <button
                type="button"
                className="harness-sec-toggle"
                aria-expanded={collapsedOpen}
                onClick={() => setCollapsedOpen((o) => !o)}
                data-tools-section-toggle="collapsed"
              >
                <span className="size-2 shrink-0 rounded-full bg-muted-foreground/50" aria-hidden />
                <span className="type-callout font-medium text-foreground">{t("devices:harness.section.collapsed")}</span>
                <Badge tone="neutral" count={collapsed.length} />
                <ChevronDownIcon className={cn("ml-auto size-4 text-muted-foreground transition-transform duration-150", collapsedOpen && "rotate-180")} aria-hidden />
              </button>
              {collapsedOpen && (
                <div className="harness-tool-list">
                  {collapsed.map((tool) => <ToolRow key={tool.id} tool={tool} hrefFor={hrefFor} />)}
                </div>
              )}
            </div>
          )}
        </>
      )}
    </section>
  )
}
