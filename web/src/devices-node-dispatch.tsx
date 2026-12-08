/* Dispatch eligibility panel for a single Node: shows every workspace Bot with its real avatar,
 * one concise status line explaining whether tasks can land here, and either a bind Switch (when
 * toggleable) or a direct remediation action link/button. */
import { useCallback, useEffect, useRef, useState } from "react"
import { ActorAvatar } from "@/components/actor-avatar"
import { Switch } from "@/components/affect/switch-clean"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { api } from "@/api"
import { useDevices } from "@/devices-data"
import type { NodeBotEligibility, NodeBotEligibilityReason, NodeDispatchEligibilityView } from "@/gen"
import { useT } from "@/i18n"
import { nodeHref, type NodeTab } from "@/node-detail-model"
import { st, toast } from "@/store"
import { go } from "@/ui"
import { cn } from "cn"

export function botDispatchReasonKey(code: NodeBotEligibilityReason): string {
  switch (code) {
    case "ok":
    case "needs_repo":
    case "tag_mismatch":
    case "sign_in":
    case "model_unavailable":
    case "harness_unavailable":
    case "paused":
    case "node_offline":
    case "permission":
      return `devices:dispatch.reason.${code}`
    case "unavailable":
      return "devices:dispatch.reason.unavailable"
  }
}

export function NodeDispatchSection({
  nodeId,
  onOpenTab,
}: {
  nodeId: string
  onOpenTab?: (tab: NodeTab) => void
}) {
  const t = useT()
  const { reloadNodes, reloadHarnesses } = useDevices()
  const [view, setView] = useState<NodeDispatchEligibilityView | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState("")
  const [savingBot, setSavingBot] = useState<string | null>(null)
  const seqRef = useRef(0)

  const load = useCallback(async () => {
    const seq = ++seqRef.current
    setError("")
    setLoading(true)
    try {
      const next = await api.nodeDispatch(nodeId)
      if (seqRef.current !== seq) return
      setView(next)
    } catch (e) {
      if (seqRef.current !== seq) return
      setError((e as Error).message)
    } finally {
      if (seqRef.current === seq) setLoading(false)
    }
  }, [nodeId])

  useEffect(() => {
    setView(null)
    setError("")
    setSavingBot(null)
    setLoading(true)
    void load()
    return () => {
      seqRef.current += 1
    }
  }, [load])

  const toggleBind = async (bot: NodeBotEligibility, bound: boolean) => {
    if (!st.owner || savingBot) return
    const seq = seqRef.current
    setSavingBot(bot.bot_id)
    try {
      const next = await api.setNodeBotBinding(nodeId, bot.bot_id, { bound })
      if (seqRef.current !== seq) return
      setView(next)
      reloadNodes()
      reloadHarnesses()
    } catch (e) {
      if (seqRef.current !== seq) return
      toast((e as Error).message)
    } finally {
      if (seqRef.current === seq) setSavingBot(null)
    }
  }

  const runBotAction = (bot: NodeBotEligibility) => {
    switch (bot.action_kind) {
      case "link_repo":
        go("#/projects")
        break
      case "edit_tags":
        if (onOpenTab) onOpenTab("settings")
        else go(nodeHref(nodeId, "settings"))
        break
      case "fix_harness":
        if (onOpenTab) onOpenTab("harness")
        else go(nodeHref(nodeId, "harness"))
        break
      case "resume_node":
        if (onOpenTab) onOpenTab("settings")
        else go(nodeHref(nodeId, "settings"))
        break
      case "none":
        break
    }
  }

  const bots = Array.isArray(view?.bots) ? view.bots : []

  return (
    <section className="flex min-w-0 flex-col gap-2" data-node-dispatch={nodeId}>
      <header className="flex items-center justify-between gap-2">
        <h2 className="type-headline text-foreground">{t("devices:dispatch.title")}</h2>
        {view && (
          <span className="type-footnote tabular-nums text-muted-foreground">
            {t("devices:dispatch.eligibleCount", {
              eligible: bots.filter((b) => b.eligible).length,
              total: bots.length,
            })}
          </span>
        )}
      </header>

      {error && (
        <p role="alert" className="type-footnote text-destructive" data-node-dispatch-error>
          {error}
        </p>
      )}

      {loading && !view ? (
        <div className="devices-surface flex items-center justify-center py-6">
          <Spinner className="size-4 text-muted-foreground" />
        </div>
      ) : !view || bots.length === 0 ? (
        <div className="devices-surface px-4 py-3 type-callout text-muted-foreground" data-node-dispatch-empty>
          {t("devices:dispatch.empty")}
        </div>
      ) : (
        <div className="devices-surface divide-y divide-border/70">
          {bots.map((bot) => {
            const busy = savingBot === bot.bot_id
            const statusText = t(botDispatchReasonKey(bot.reason_code) as "devices:dispatch.reason.ok", {
              detail: bot.reason_detail ?? "",
              harness: bot.harness,
            })
            const toolSummary = bot.follows_default || !bot.model
              ? `${bot.harness} · ${t("devices:dispatch.followsDefault")}`
              : `${bot.harness} · ${bot.model}`
            return (
              <div
                key={bot.bot_id}
                className="flex flex-wrap items-center gap-3 px-4 py-3"
                data-dispatch-bot={bot.bot_id}
                data-dispatch-eligible={bot.eligible ? "true" : "false"}
                data-dispatch-reason={bot.reason_code}
              >
                <ActorAvatar actorId={bot.bot_id} name={bot.name} size={28} tooltip={false} />
                <div className="min-w-0 flex-1 basis-48">
                  <div className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                    <span className="truncate type-callout font-medium text-foreground">{bot.name}</span>
                    <span className="truncate font-mono text-[11.5px] text-muted-foreground">{toolSummary}</span>
                  </div>
                  <p className={cn("truncate type-footnote", bot.eligible ? "text-muted-foreground" : "text-attention")}>
                    {statusText}
                  </p>
                </div>
                <div className="ml-auto flex shrink-0 items-center gap-2">
                  {busy && <Spinner className="size-3.5 text-muted-foreground" />}
                  {!bot.eligible && bot.action_kind !== "none" && (
                    <Button
                      size="xs"
                      variant="outline"
                      onClick={() => runBotAction(bot)}
                      data-dispatch-action={bot.action_kind}
                    >
                      {t(`devices:dispatch.action.${bot.action_kind}`, { defaultValue: t("devices:attn.open") })}
                    </Button>
                  )}
                  {bot.can_toggle_bind && (
                    <Switch
                      size="sm"
                      checked={bot.bound}
                      disabled={!st.owner || busy}
                      onChange={(e) => void toggleBind(bot, e.currentTarget.checked)}
                      aria-label={t("devices:dispatch.bindAria", { bot: bot.name })}
                      data-dispatch-bind={bot.bot_id}
                    />
                  )}
                </div>
              </div>
            )
          })}
        </div>
      )}
    </section>
  )
}
