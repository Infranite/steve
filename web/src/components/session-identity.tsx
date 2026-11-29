import { HarnessMark, ModelMark } from "@/components/harness-mark"
import { useT } from "@/i18n"
import { botName, type Sess, useDeviceInventory } from "@/store"
import { Status } from "@/ui"
import { ActorAvatar } from "@/components/actor-avatar"

/** `compact`: one mark for a list row, everything else in the title and for assistive tech — `"face"` the Bot's avatar
 *  (the harness's mark when the session has no Bot), `"harness"` the harness's mark (a list already scoped to one Bot) */
export function SessionIdentity({ session, compact, showNode = true, showStatus = true }: { session: Sess; compact?: "face" | "harness"; showNode?: boolean; showStatus?: boolean }) {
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
      {session.b && compact !== "harness" && <ActorAvatar actorId={session.b} size={16} />}
      <span className={compact ? "sr-only" : "truncate"}>{bot}</span>
      {(!compact || compact === "harness" || !session.b) && <HarnessMark harness={session.harness} title={harness} className="size-3.5" />}
      <span className={compact ? "sr-only" : "truncate"}>{harness}</span>
      {!compact && <ModelMark model={session.m} className="size-3.5" />}
      <span className={compact ? "sr-only" : "truncate"}>{model}</span>
      {node && <span className={compact ? "sr-only" : "truncate"}>{node}</span>}
      {!compact && showStatus && <Status s={session.st} sess />}
    </span>
  )
}
