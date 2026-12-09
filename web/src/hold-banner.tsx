import { RefreshCwIcon, RocketIcon } from "lucide-react"
import { Trans } from "react-i18next"
import { localDrainLongWait } from "@/device-model"
import { useT } from "@/i18n"
import { longDur } from "@/i18n/format"
import { useNow } from "@/lib/use-now"
import { st, useShellSelector } from "@/store"

/** while the Hub holds new turns for a release: what it waits for, and that new messages go after it */
export function HoldBanner() {
  const h = useShellSelector(() => st.hold), t = useT()
  if (!h) return null
  const wait = h.running > 0 ? t("shell:queue.waitTurns", { count: h.running }) : t("shell:queue.restartNow")
  return (
    <div role="status" className="flex shrink-0 items-center gap-2 border-b bg-blue/8 px-4 py-2 type-footnote text-foreground/80 sm:px-6" data-hold>
      <RocketIcon className="size-3.5 shrink-0 text-blue" aria-hidden />
      <span className="min-w-0"><Trans t={t} i18nKey="shell:queue.hold" values={{ item: h.item, wait }} components={{ link: <a href={"#/items/" + h.item} className="font-mono tabular-nums underline-offset-2 hover:underline" /> }} /></span>
    </div>
  )
}

/** while an older colocated local service Node finishes active turns before automatic replacement */
export function LocalNodeBanner() {
  const updating = useShellSelector(() => st.localNodeUpdating), t = useT()
  const owner = useShellSelector(() => st.owner)
  const now = useNow(!!updating && !updating.switching && updating.running > 0)
  if (!updating) return null
  const longWait = localDrainLongWait(updating, now)
  const wait = updating.switching || updating.running <= 0
    ? t("shell:queue.localNodeSwitchNow")
    : longWait && updating.draining_since != null
      ? t("shell:queue.waitTurnsLong", { count: updating.running, time: longDur(Math.max(0, now - updating.draining_since)) })
      : t("shell:queue.waitTurns", { count: updating.running })
  return (
    <div role="status" className="flex shrink-0 items-center gap-2 border-b bg-orange/10 px-4 py-2 type-footnote text-foreground/85 sm:px-6" data-local-node-updating>
      <RefreshCwIcon className="size-3.5 shrink-0 animate-spin text-orange" aria-hidden />
      <span className="min-w-0 flex-1">{t("shell:queue.localNodeUpdating", { wait })}</span>
      {owner && !updating.switching && updating.running > 0 && (
        <a href="#/settings/mydevices/nodes/local/settings" className="shrink-0 font-medium steve-link" data-local-node-banner-switch>
          {t("shell:queue.localNodeManage")}
        </a>
      )}
    </div>
  )
}
