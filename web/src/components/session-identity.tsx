import { HarnessMark, ModelMark } from "@/components/harness-mark"
import { useT } from "@/i18n"
import { botName, type Sess, useDeviceInventory } from "@/store"
import { Status } from "@/ui"
import { ActorAvatar } from "@/components/actor-avatar"

export function SessionIdentity({ session, compact = false, showNode = true, showStatus = true }: { session: Sess; compact?: boolean; showNode?: boolean; showStatus?: boolean }) {
  const t = useT()
  const harness = session.h ?? t("core:unknownHarness")
  const model = session.m ?? t("core:unknownModel")
  const devices = useDeviceInventory(showNode && !!session.node)
  const node = showNode
    ? (session.node ? devices.find((d) => d.node_id === session.node || d.id === session.node)?.name ?? session.node : t("core:unknownNode"))
    : null
  const bot = session.b ? botName(session.b) : t("core:unknownBot")
  return (
    <span className="inline-flex min-w-0 items-center gap-1.5" data-execution-identity
      title={[bot, harness, model, node].filter(Boolean).join(" · ")}>
      {session.b && <ActorAvatar actorId={session.b} size={16} />}
      <span className={compact ? "sr-only" : "truncate"}>{bot}</span>
      {/* compact (a list row): the Bot's face only; the harness and model are in the title, not two more marks */}
      {!compact && <HarnessMark harness={session.harness} title={harness} className="size-3.5" />}
      <span className={compact ? "sr-only" : "truncate"}>{harness}</span>
      {!compact && <ModelMark model={session.m} className="size-3.5" />}
      <span className={compact ? "sr-only" : "truncate"}>{model}</span>
      {node && <span className={compact ? "sr-only" : "truncate"}>{node}</span>}
      {!compact && showStatus && <Status s={session.st} sess />}
    </span>
  )
}
