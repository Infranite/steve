/* Folded "Steve noted n from <source> →" overflow rows shown at the bottom of My to-dos (#1207). */
import { useCallback, useEffect, useRef, useState } from "react"
import { ArrowRightIcon, ChevronDownIcon, ExternalLinkIcon, XIcon } from "lucide-react"
import { cn } from "cn"
import { attentionApi } from "@/api/attention"
import type { AttentionNotedBucket } from "@/gen"
import { useT } from "@/i18n"
import { toast, useHubEvents } from "@/store"
import { isExternalTodoLink, safeTodoLink } from "./model"

export function formatClosedByLabel(
  t: ReturnType<typeof useT>,
  closedLabel?: string | null,
): string | null {
  const raw = closedLabel?.trim()
  if (!raw) return null
  if (raw === "replied") return t("todos:closedBy.replied")
  if (raw === "merged on GitHub") return t("todos:closedBy.mergedOnGitHub")
  return raw
}

export function AttentionNotedRows({
  workspace,
  compact = false,
}: {
  workspace: string | null | undefined
  compact?: boolean
}) {
  const t = useT()
  const [buckets, setBuckets] = useState<AttentionNotedBucket[]>([])
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set())
  const [dismissing, setDismissing] = useState<Set<string>>(() => new Set())
  const seqRef = useRef(0)
  const mountedRef = useRef(true)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const load = useCallback(() => {
    if (!workspace) {
      setBuckets([])
      return
    }
    const seq = ++seqRef.current
    const client = attentionApi.forWorkspace(workspace)
    client.noted().then(
      (rows) => {
        if (!mountedRef.current || seq !== seqRef.current) return
        setBuckets(Array.isArray(rows) ? rows : [])
      },
      () => {
        /* Fail quietly in standalone fixtures where /me/attention/noted is unmocked. */
      },
    )
  }, [workspace])

  useEffect(() => {
    setExpanded(new Set())
    load()
  }, [load])

  useHubEvents(["digest"], load, 400)

  if (!workspace || buckets.length === 0) return null

  const toggle = (key: string) => {
    setExpanded((prev) => {
      const next = new Set(prev)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  const dismiss = async (sourceKey: string) => {
    if (dismissing.has(sourceKey)) return
    setDismissing((prev) => new Set(prev).add(sourceKey))
    try {
      await attentionApi.forWorkspace(workspace).dismissNoted(sourceKey)
      setBuckets((prev) => prev.filter((b) => b.source_key !== sourceKey))
    } catch (e) {
      toast((e as Error)?.message || t("core:error.generic"))
    } finally {
      setDismissing((prev) => {
        const next = new Set(prev)
        next.delete(sourceKey)
        return next
      })
    }
  }

  return (
    <div className={cn("flex min-w-0 flex-col gap-1", compact ? "mt-1" : "mt-2")} data-attention-noted-list>
      {buckets.map((bucket) => {
        const isOpen = expanded.has(bucket.source_key)
        const count = Number(bucket.count)
        return (
          <div
            key={bucket.source_key}
            className="min-w-0 rounded-lg"
            data-attention-noted-bucket={bucket.source_key}
          >
            <div className="flex min-w-0 items-center gap-1">
              <button
                type="button"
                aria-expanded={isOpen}
                onClick={() => toggle(bucket.source_key)}
                data-attention-noted-toggle={bucket.source_key}
                className={cn(
                  "flex min-w-0 flex-1 items-center gap-1.5 rounded-lg text-left type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent/70 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                  compact ? "px-2 py-1" : "px-3 py-1.5",
                )}
              >
                {compact && <span className="w-4 shrink-0" aria-hidden />}
                <span className="min-w-0 truncate">
                  {t("pages:chatTodos.notedFolded", { count, source: bucket.source_label })}
                </span>
                {isOpen ? (
                  <ChevronDownIcon className="size-3 shrink-0 text-tertiary" aria-hidden />
                ) : (
                  <ArrowRightIcon className="size-3 shrink-0 text-tertiary" aria-hidden />
                )}
              </button>
              <button
                type="button"
                disabled={dismissing.has(bucket.source_key)}
                onClick={() => void dismiss(bucket.source_key)}
                aria-label={t("pages:chatTodos.notedDismiss", { source: bucket.source_label })}
                title={t("pages:chatTodos.notedDismiss", { source: bucket.source_label })}
                data-attention-noted-dismiss={bucket.source_key}
                className="flex size-6 shrink-0 items-center justify-center rounded text-tertiary transition-colors hover:bg-foreground/8 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                <XIcon className="size-3" />
              </button>
            </div>
            {isOpen && (
              <ul
                className={cn(
                  "mt-0.5 flex flex-col gap-0.5 rounded-lg bg-muted/45 py-1.5",
                  compact ? "ml-6 mr-2 px-2.5" : "mx-3 px-3",
                )}
                data-attention-noted-entries={bucket.source_key}
              >
                {bucket.entries.map((entry) => {
                  const href = safeTodoLink(entry.link)
                  const external = href ? isExternalTodoLink(href) : false
                  return (
                    <li key={entry.id} className="flex min-w-0 items-center justify-between gap-2 py-0.5 type-footnote">
                      {href ? (
                        <a
                          href={href}
                          target={external ? "_blank" : undefined}
                          rel={external ? "noopener noreferrer" : undefined}
                          className="inline-flex min-w-0 items-center gap-1 truncate text-foreground/85 hover:text-foreground hover:underline"
                        >
                          <span className="truncate">{entry.title}</span>
                          {external && <ExternalLinkIcon className="size-3 shrink-0 text-tertiary" aria-hidden />}
                        </a>
                      ) : (
                        <span className="min-w-0 truncate text-foreground/85">{entry.title}</span>
                      )}
                    </li>
                  )
                })}
              </ul>
            )}
          </div>
        )
      })}
    </div>
  )
}
