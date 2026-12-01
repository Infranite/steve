import { useEffect, useRef, useState } from "react"
import { ChevronRightIcon, LockIcon, XIcon } from "lucide-react"
import { SessionPermission } from "@/approval"
import { PlacementWhy } from "@/bot-dispatch"
import { Composer, type ComposerHandle } from "@/composer"
import { HarnessMark } from "@/components/harness-mark"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { formatEffortMapping } from "@/effort-picker"
import { useT } from "@/i18n"
import { COMPOSER_REF_FOCUS_DELAY_MS } from "@/item-workbench/constants"
import { Robot } from "@/robot"
import { botName, getSession, hm, interrupt, sessSend, useDeviceInventory, useSession } from "@/store"
import { SessionCards } from "@/thread/decision-card"
import { RunBar, Transcript } from "@/thread/transcript"
import { Status } from "@/ui"

export interface QuotedRefItem {
  id: string
  label: string
}

/**
 * Real Session transcript + composer embedded directly inside an editor pane:
 * uses the exact same <Robot>, <Transcript>, <SessionCards>, <RunBar>, and <Composer>
 * components as SessionView.
 */
export function EmbeddedSessionPane({
  sid,
  refs,
  onRemoveRef,
  onClearRefs,
  focusTick,
}: {
  sid: string
  refs: QuotedRefItem[]
  onRemoveRef: (id: string) => void
  onClearRefs: () => void
  focusTick: number
}) {
  const t = useT()
  const s = useSession(sid) ?? getSession(sid)
  const scroller = useRef<HTMLDivElement>(null)
  const composer = useRef<ComposerHandle | null>(null)
  const devices = useDeviceInventory(!!s?.node)
  const [runtimeOpen, setRuntimeOpen] = useState(false)

  useEffect(() => {
    if (!focusTick) return
    const timer = window.setTimeout(() => composer.current?.focus(), COMPOSER_REF_FOCUS_DELAY_MS)
    return () => window.clearTimeout(timer)
  }, [focusTick])

  if (!s) return null

  const run = s.st === "run"
  const botId = s.b ?? "steve"
  const cue = run ? "think" : s.st === "wait" ? "inspect" : s.st === "ended" ? "success" : "idle"
  const device = s.node && devices.find((d) => d.node_id === s.node || d.id === s.node)

  return (
    <div className="flex h-full min-h-0 flex-col bg-background" data-embedded-session={sid}>
      {/* Scrollable Session stream (mirrors SessionView's Page body) */}
      <div ref={scroller} className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        <div className="mx-auto w-full max-w-[720px] px-4 pt-4 pb-6 sm:px-6">
          {/* SessionMuseHeader equivalent inside the pane */}
          <div className="mb-5 flex flex-col gap-2 border-b border-border/55 pb-3.5" data-session-muse-header>
            <div className="flex flex-wrap items-center gap-3">
              <div className="shrink-0 rounded-full" data-muse-mascot="session">
                <Robot k={botId} size={36} live cue={cue} listenGlobalCue={false} />
              </div>
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-baseline gap-2">
                  <span className="type-headline text-foreground">{botName(botId)}</span>
                  {s.n > 0 && <span className="type-footnote tabular-nums text-tertiary">#{s.n}</span>}
                  <Status s={s.st} sess className="type-footnote" />
                </div>
                {s.title && (
                  <p className="mt-0.5 truncate type-footnote text-muted-foreground">{s.title}</p>
                )}
              </div>
            </div>
          </div>

          <Transcript k={sid} scroll={scroller} />
          <SessionCards k={sid} />
        </div>
      </div>

      {/* Bottom runtime line + RunBar + unified Composer */}
      <div className="mx-auto w-full max-w-[720px] shrink-0 px-4 pb-3 pt-1 sm:px-6" data-embedded-session-footer={sid}>
        <Collapsible open={runtimeOpen} onOpenChange={setRuntimeOpen} data-session-runtime-wrap>
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 py-1.5 type-footnote text-tertiary" data-session-runtime>
            {device ? (
              <span data-runtime-device>{t("views:session.runsOn", { device: device.name })}</span>
            ) : s.node ? (
              <span data-runtime-device>{t("views:session.runsOn", { device: s.node })}</span>
            ) : null}
            <SessionPermission id={sid} showApplied={false} />
            {!s.ro && (
              <CollapsibleTrigger
                className="group/rt inline-flex cursor-pointer items-center gap-0.5 hover:text-foreground"
                data-session-runtime-more
              >
                {t("views:session.runtimeMore")}
                <ChevronRightIcon className="size-3 transition-transform duration-180 group-data-[panel-open]/rt:rotate-90" />
              </CollapsibleTrigger>
            )}
          </div>
          {!s.ro && (
            <CollapsibleContent>
              <div className="mb-2 flex flex-col gap-1 border-l border-border/60 pl-2 type-footnote text-tertiary">
                <span>
                  {t("views:session.effortLabel")}{" "}
                  <span className="text-muted-foreground">{formatEffortMapping(t, s.effortMapping, s.h, s.reasoningEffort)}</span>
                </span>
                {s.placement && <PlacementWhy value={s.placement} />}
              </div>
            </CollapsibleContent>
          )}
        </Collapsible>

        <RunBar k={sid} />

        {/* Reference pills unified with ItemView's composer-ref style (bg-blue/10 text-blue) */}
        {refs.length > 0 && (
          <div className="mb-2 flex flex-wrap items-center gap-1.5" data-composer-refs>
            {refs.map((item) => (
              <span
                key={item.id}
                className="inline-flex max-w-full items-center gap-1 rounded-md bg-blue/10 px-2 py-0.5 type-footnote text-blue"
                data-composer-ref={item.label}
              >
                <span className="truncate">{t("views:item.workbench.refAttach.label", { title: item.label })}</span>
                <button
                  type="button"
                  aria-label={t("views:item.workbench.refAttach.clear")}
                  onClick={() => onRemoveRef(item.id)}
                  className="cursor-pointer rounded hover:bg-blue/15"
                >
                  <XIcon className="size-3" />
                </button>
              </span>
            ))}
          </div>
        )}

        {s.ro ? (
          <div className="flex flex-wrap items-center gap-3 rounded-xl bg-muted/60 px-4 py-3" data-readonly>
            <LockIcon className="size-4 text-muted-foreground" />
            <span className="min-w-0 flex-1 type-callout text-muted-foreground">{t("views:session.readOnly")}</span>
          </div>
        ) : (
          <Composer
            key={sid}
            draftKey={`proto-files:${sid}`}
            handle={composer}
            testId={`session-${sid}`}
            model={hm(s)}
            modelIcon={<HarnessMark harness={s.harness ?? s.h} />}
            placeholder={s.st === "ended" ? t("views:session.endedPlaceholder") : t("views:session.placeholder")}
            busy={run}
            steers
            onStop={() => interrupt(sid)}
            onSend={(text, files, _refs, _mentions, _clientId, how) => {
              const prefix = refs.map((r) => `[${r.label}]`).join(" ")
              const body = prefix ? `${prefix} ${text}`.trim() : text
              onClearRefs()
              return sessSend(sid, body, how, files)
            }}
            context={
              s.ctxUsed && s.ctxSize
                ? { value: s.ctxUsed / s.ctxSize, title: t("views:session.ctxUsed", { pct: Math.round((s.ctxUsed / s.ctxSize) * 100) }) }
                : undefined
            }
          />
        )}
      </div>
    </div>
  )
}
