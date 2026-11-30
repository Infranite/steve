import { useState } from "react"
import { RotateCcwIcon } from "lucide-react"
import { proposalsApi, type ProposalAuditView } from "@/api/proposals"
import { Button } from "@/components/ui/button"
import { useHubQuery } from "@/data/use-hub-query"
import { useT } from "@/i18n"
import { ago } from "@/i18n/format"
import { st, toast, useShellSelector } from "@/store"
import { Empty, go, Loading, Page, Panel, Row } from "@/ui"
import { auditActionLabel, safeHref, sourceLabel, type Translate } from "./shared"

const PROPOSAL_EVENTS = ["proposal"] as const
const CAP_DIFF_RE = /^(unlimited|limit:(\d+))\s*(?:→|->)\s*(unlimited|limit:(\d+))$/

function formatCapToken(token: string, digits: string | undefined, t: Translate): string {
  if (token === "unlimited") return t("proposals:audit.capTokenUnlimited")
  return t("proposals:audit.capTokenLimit", { count: Number(digits ?? 0) })
}

function formatCapSummary(raw: string, t: Translate): string {
  const m = CAP_DIFF_RE.exec(raw.trim())
  if (!m) return raw
  return `${formatCapToken(m[1], m[2], t)} → ${formatCapToken(m[3], m[4], t)}`
}

function formatAuditActor(
  actor: string,
  me: { user_id?: string | null; party_id?: string | null; name?: string | null } | null | undefined,
  t: Translate,
): string | null {
  const trimmed = actor.trim()
  if (!trimmed) return null
  if (trimmed === "steve") return t("proposals:audit.actorSteve")
  if (
    trimmed === "me"
    || trimmed === me?.user_id
    || trimmed === me?.party_id
    || trimmed.startsWith("usr_")
  ) {
    return me?.name?.trim() || t("proposals:audit.actorYou")
  }
  return trimmed
}

export function ProposalAuditViewPage() {
  const t = useT()
  const me = useShellSelector(() => st.me)
  const [busyId, setBusyId] = useState<string | null>(null)
  const q = useHubQuery<{ logs: ProposalAuditView[] }>(
    ["proposals-audit"],
    (signal) => proposalsApi.auditList(100, signal),
    { events: PROPOSAL_EVENTS },
  )

  const undo = async (id: string) => {
    setBusyId(id)
    try {
      await proposalsApi.auditUndo(id)
      toast(t("proposals:audit.undoDone"))
      await q.reload()
    } catch (error) {
      toast((error as Error).message)
    } finally {
      setBusyId(null)
    }
  }

  const logs = q.data?.logs ?? []

  return (
    <Page
      title={t("proposals:audit.title")}
      sub={t("proposals:audit.sub")}
      back={["#/proposals", t("proposals:audit.back")]}
    >
      {q.loading && !q.data ? (
        <Loading />
      ) : q.error ? (
        <Empty title={t("proposals:page.loadFailed", { error: q.error.message })} />
      ) : logs.length === 0 ? (
        <Empty title={t("proposals:audit.empty")} data-proposals-audit-empty />
      ) : (
        <Panel data-proposals-audit-list>
          {logs.map((log) => {
            const href = safeHref(log.source_link)
            const canUndo = log.undoable && log.undone_at == null
            const title = log.action === "settings_updated" && log.title === "settings"
              ? t("proposals:audit.settingsTitle")
              : (log.title || auditActionLabel(log.action, t))
            const rawDetail = (log.summary || log.reason || "").trim()
            const detailLine = !rawDetail
              ? ""
              : log.action === "settings_updated"
                ? formatCapSummary(rawDetail, t)
                : log.action === "parent_synthesized"
                  ? rawDetail.split(",").map((part) => part.trim()).filter(Boolean).join(" · ")
                  : rawDetail
            const subParts = [
              auditActionLabel(log.action, t),
              log.source_kind ? sourceLabel(log.source_kind, t) : null,
              formatAuditActor(log.actor, me, t),
              ago(log.created_at),
            ].filter(Boolean)
            return (
              <Row
                key={log.id}
                title={title}
                sub={(
                  <span className="flex flex-col gap-0.5">
                    <span>{subParts.join(" · ")}</span>
                    {detailLine && (
                      <span className="text-muted-foreground">{detailLine}</span>
                    )}
                    {href && (
                      <span>
                        <a href={href} className="text-blue hover:underline">
                          {t("proposals:drawer.openSource")}
                        </a>
                      </span>
                    )}
                  </span>
                )}
                onClick={log.proposal_id ? () => go(`#/proposals/${log.proposal_id}`) : undefined}
                controls
                data-audit-row={log.id}
              >
                {log.undone_at != null ? (
                  <span className="type-footnote text-tertiary">{t("proposals:audit.undone")}</span>
                ) : canUndo ? (
                  <Button
                    size="sm"
                    variant="outline"
                    disabled={busyId === log.id}
                    data-audit-undo={log.id}
                    onClick={() => void undo(log.id)}
                  >
                    <RotateCcwIcon className="size-3.5" />
                    <span>{t("proposals:audit.undo")}</span>
                  </Button>
                ) : null}
              </Row>
            )
          })}
        </Panel>
      )}
    </Page>
  )
}
