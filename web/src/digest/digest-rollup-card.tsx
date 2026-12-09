import {
  AlertTriangleIcon,
  ArrowLeftIcon,
  CheckCircle2Icon,
  ChevronDownIcon,
  ExternalLinkIcon,
  ShieldAlertIcon,
  SparklesIcon,
  XIcon,
} from "lucide-react"
import { useEffect, useMemo, useState } from "react"
import { cn } from "cn"
import { Badge } from "@/components/affect/badge-clean"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import type {
  DigestBatchSummary,
  DigestInputConv,
  DigestRollup,
  DigestRollupNeedsOwner,
  InferredTodoKind,
} from "@/gen"
import { useT } from "@/i18n"
import { st, useShellSelector } from "@/store"
import { change, loadTodos, todosApi, useTodos } from "@/todos/data"
import type { Todo, TodoState } from "@/todos/model"
import type { TodoOrigin } from "@/gen"
import { StatusDot, go } from "@/ui"

function childDotStatus(phase: string, outcome: string | null): "run" | "done" | "fail" | "drop" {
  if (phase !== "closed") return "run"
  if (outcome === "failed") return "fail"
  if (outcome === "cancelled") return "drop"
  return "done"
}

export function inferredTodoBadgeLabel(
  t: ReturnType<typeof useT>,
  kind?: InferredTodoKind | null,
  origin?: TodoOrigin | null,
): string {
  if (kind) return t(`todos:inferred.${kind}`)
  if (origin?.kind === "requested" && origin.by === "agent") return t("todos:origin.agent")
  if (origin?.kind === "derived") return t("todos:origin.derived")
  return t("todos:origin.steve")
}

async function removeInferredTodo(
  t: ReturnType<typeof useT>,
  todoId: string,
  headline: string,
  onDone?: (todoId: string) => void,
) {
  const ok = await change(todosApi.state(todoId, "dropped"), t("todos:toast.dropped", { text: headline }))
  if (ok) {
    await loadTodos()
    onDone?.(todoId)
  }
}

function InputConvs({ inputs, compact }: { inputs: readonly DigestInputConv[]; compact?: boolean }) {
  const t = useT()
  if (!inputs.length) return null
  return (
    <div className="flex flex-col gap-1.5" data-digest-inputs>
      <div className="type-label text-tertiary">{t("views:digest.inputsTitle")}</div>
      <div className="flex flex-wrap gap-1.5">
        {inputs.map((conv) => (
          <a
            key={conv.conv}
            href={conv.href || "#/channels"}
            className="inline-flex max-w-full items-center gap-1 rounded-md border border-border/70 bg-background/80 px-2 py-0.5 type-footnote text-foreground/85 transition-colors hover:bg-accent"
          >
            <span className="truncate">{conv.name}</span>
            <span className="shrink-0 tabular-nums text-muted-foreground">
              {t("views:digest.packetCount", { count: conv.packets })}
            </span>
          </a>
        ))}
      </div>
      {!compact && null}
    </div>
  )
}

function WorkspaceTodosReader({ onTodos }: { onTodos: (todos: Todo[] | null) => void }) {
  const shared = useTodos()
  useEffect(() => {
    onTodos(shared.todos)
  }, [shared.todos, shared.ver, onTodos])
  return null
}

function NeedsOwnerList({
  items,
  liveStateById,
  onDropTodo,
}: {
  items: readonly DigestRollupNeedsOwner[]
  liveStateById?: ReadonlyMap<string, TodoState>
  onDropTodo?: (todoId: string) => void
}) {
  const t = useT()
  const stateOf = (item: DigestRollupNeedsOwner): string | null =>
    (item.todo_id ? liveStateById?.get(item.todo_id) : undefined) ?? item.todo_state ?? null
  const active = items.filter((item) => {
    const state = stateOf(item)
    return state !== "dropped" && state !== "deleted"
  })
  if (!active.length) return null
  return (
    <div className="flex flex-col gap-1.5" data-digest-needs>
      <div className="type-label text-tertiary">
        {t("views:digest.needsOwnerTitle", { count: active.length })}
      </div>
      <div className="flex flex-col gap-1.5">
        {active.map((item) => {
          const todoState = stateOf(item)
          return (
          <div
            key={item.output_id}
            className="flex items-start justify-between gap-2 rounded-lg border border-border/70 bg-background/80 px-3 py-2"
            data-digest-need={item.output_id}
          >
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge
                  tone={item.inferred_kind === "approval_waiting" || item.ask_kind === "decide" ? "warning" : "info"}
                  size="sm"
                  icon={<SparklesIcon className="size-3" aria-hidden />}
                  className="shrink-0"
                >
                  {inferredTodoBadgeLabel(t, item.inferred_kind)}
                </Badge>
                {item.todo_id ? (
                  <a
                    href={`#/todos/${item.todo_id}`}
                    className="min-w-0 flex-1 truncate type-callout font-medium text-foreground hover:underline"
                  >
                    {item.headline}
                  </a>
                ) : (
                  <span className="min-w-0 flex-1 truncate type-callout font-medium text-foreground">
                    {item.headline}
                  </span>
                )}
              </div>
              <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 type-footnote text-muted-foreground">
                {item.source_href ? (
                  <a
                    href={item.source_href}
                    className="inline-flex items-center gap-1 hover:text-foreground hover:underline"
                    data-digest-need-source
                  >
                    <span>{item.source_label || t("views:digest.sourceFallback")}</span>
                    <ExternalLinkIcon className="size-3" aria-hidden />
                  </a>
                ) : item.source_label ? (
                  <span>{item.source_label}</span>
                ) : null}
                {item.due_quote && <span>· “{item.due_quote}”</span>}
              </div>
            </div>
            {item.todo_id && todoState === "open" && (
              <Button
                type="button"
                size="icon-sm"
                variant="ghost"
                className="size-7 shrink-0 text-muted-foreground hover:text-destructive"
                aria-label={t("todos:action.removeInferred")}
                title={t("todos:action.removeInferred")}
                data-todo-remove={item.todo_id}
                onClick={() => void removeInferredTodo(t, item.todo_id!, item.headline, onDropTodo)}
              >
                <XIcon className="size-3.5" />
              </Button>
            )}
          </div>
          )
        })}
      </div>
    </div>
  )
}

function LiveTodosSync({ active, onTodos }: { active: boolean; onTodos: (todos: Todo[] | null) => void }) {
  const wsId = useShellSelector(() => st.workspace?.id ?? null)
  if (!wsId || !active) return null
  return <WorkspaceTodosReader onTodos={onTodos} />
}

export function DigestRollupCard({
  rollup,
  compact = false,
  onDropTodo,
}: {
  rollup: DigestRollup
  compact?: boolean
  onDropTodo?: (todoId: string) => void
}) {
  const t = useT()
  const [batchesOpen, setBatchesOpen] = useState(!compact && rollup.children.length <= 6)
  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const liveStateById = useMemo(
    () => (wsTodos?.length ? new Map(wsTodos.map((todo) => [todo.id, todo.state])) : undefined),
    [wsTodos],
  )
  const totalSegments = Math.max(rollup.progress.total_segments, rollup.progress.packets_done)

  return (
    <section
      className={cn(
        "flex flex-col gap-3 rounded-xl border border-border/75 bg-muted/35 p-3.5 dark:bg-card/65",
        compact && "p-3",
      )}
      data-digest-rollup={rollup.parent_item_id}
    >
      <LiveTodosSync active={rollup.needs_owner.length > 0} onTodos={setWsTodos} />
      {/* 1. Security exposures always pinned at the top */}
      {rollup.exposures.length > 0 && (
        <div
          className="flex flex-col gap-1.5 rounded-lg border border-destructive/35 bg-destructive/8 px-3 py-2.5"
          data-digest-exposures
        >
          <div className="flex items-center gap-1.5 type-callout font-medium text-destructive">
            <ShieldAlertIcon className="size-4 shrink-0" aria-hidden />
            <span>{t("views:digest.securityTitle", { count: rollup.exposures.length })}</span>
          </div>
          {rollup.exposures.map((ex) => (
            <div key={ex.output_id} className="flex flex-wrap items-baseline justify-between gap-2 type-footnote">
              <span className="font-medium text-foreground">{ex.headline}</span>
              <span className="flex items-center gap-2 text-muted-foreground">
                {ex.source_href && (
                  <a href={ex.source_href} className="hover:text-foreground hover:underline">
                    {ex.source_label || t("views:digest.sourceFallback")}
                  </a>
                )}
                {ex.child_item_id && (
                  <a href={`#/items/${ex.child_item_id}`} className="font-mono hover:text-foreground hover:underline">
                    {ex.child_item_id}
                  </a>
                )}
              </span>
            </div>
          ))}
        </div>
      )}

      {/* 2. Human-readable progress */}
      <div className="flex flex-wrap items-center justify-between gap-2" data-digest-progress>
        <div className="flex items-center gap-2 type-callout font-medium text-foreground">
          {rollup.progress.running_batches === 0 && rollup.progress.packets_waiting === 0 ? (
            <CheckCircle2Icon className="size-4 shrink-0 text-success" aria-hidden />
          ) : (
            <StatusDot s="run" />
          )}
          <span>
            {t("views:digest.progressLine", {
              done: rollup.progress.packets_done,
              total: totalSegments,
              batches: rollup.progress.batch_count,
            })}
          </span>
        </div>
        {rollup.progress.packets_failed > 0 && (
          <span className="inline-flex items-center gap-1 type-footnote text-destructive">
            <AlertTriangleIcon className="size-3.5" aria-hidden />
            {t("views:digest.failedPackets", { count: rollup.progress.packets_failed })}
          </span>
        )}
      </div>

      {/* 3. Needs owner action (todos / approvals) */}
      <NeedsOwnerList items={rollup.needs_owner} liveStateById={liveStateById} onDropTodo={onDropTodo} />

      {/* 4. Recorded items */}
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 type-footnote text-muted-foreground" data-digest-recorded>
        <span className="type-label text-tertiary">{t("views:digest.recordedTitle")}</span>
        <span>{t("views:digest.recordedTodos", { count: rollup.recorded.todos_count })}</span>
        <span>·</span>
        <span>{t("views:digest.recordedMemories", { count: rollup.recorded.memories_count })}</span>
        <span>·</span>
        <span>{t("views:digest.recordedSummaries", { count: rollup.recorded.summaries_count })}</span>
        <span>·</span>
        <span>{t("views:digest.recordedSegments", { count: rollup.recorded.segments_count })}</span>
      </div>

      {/* 5. Input conversations */}
      <InputConvs inputs={rollup.inputs} compact={compact} />

      {/* 6. Child batch list */}
      {rollup.children.length > 0 && (
        <Collapsible open={batchesOpen} onOpenChange={setBatchesOpen} data-digest-children>
          <CollapsibleTrigger className="flex items-center gap-1 type-footnote font-medium text-muted-foreground hover:text-foreground">
            <ChevronDownIcon className={cn("size-3.5 transition-transform", !batchesOpen && "-rotate-90")} />
            <span>{t("views:digest.batchesToggle", { count: rollup.children.length })}</span>
          </CollapsibleTrigger>
          <CollapsibleContent className="mt-2 flex flex-col gap-1">
            {rollup.children.map((ch) => (
              <button
                key={ch.item_id}
                type="button"
                onClick={() => go(`#/items/${ch.item_id}`)}
                className="flex w-full items-center justify-between gap-2 rounded-lg border border-border/60 bg-background/70 px-2.5 py-1.5 text-left transition-colors hover:bg-accent"
                data-digest-batch-row={ch.item_id}
              >
                <span className="flex min-w-0 items-center gap-2">
                  <StatusDot s={childDotStatus(ch.phase, ch.outcome)} />
                  <span className="font-mono type-footnote text-muted-foreground">{ch.item_id}</span>
                  <span className="truncate type-callout text-foreground">
                    {t("views:digest.batchTitle", { n: ch.batch_no })}
                  </span>
                </span>
                <span className="shrink-0 type-footnote tabular-nums text-muted-foreground">
                  {t("views:digest.batchStats", {
                    done: ch.packets_done,
                    leased: ch.packets_leased,
                    todos: ch.todos_count,
                  })}
                </span>
              </button>
            ))}
          </CollapsibleContent>
        </Collapsible>
      )}

      {/* 7. Collapsed technical audit IDs */}
      {!compact && rollup.audit_changes.length > 0 && (
        <details className="type-footnote text-muted-foreground" data-digest-audit>
          <summary className="cursor-pointer select-none text-tertiary hover:text-foreground">
            {t("views:digest.auditToggle", { count: rollup.audit_changes.length })}
          </summary>
          <div className="mt-1.5 flex max-h-48 flex-col gap-0.5 overflow-auto border-l border-border/70 pl-2 font-mono text-[11px]">
            {rollup.audit_changes.map((c) => (
              <div key={c.id} className="truncate">
                {c.op} {c.target} · {c.child_item_id}
                {c.packet_id ? ` (${c.packet_id})` : ""}
              </div>
            ))}
          </div>
        </details>
      )}
    </section>
  )
}

export function DigestBatchCard({
  batch,
  compact = false,
  onDropTodo,
}: {
  batch: DigestBatchSummary
  compact?: boolean
  onDropTodo?: (todoId: string) => void
}) {
  const t = useT()
  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const liveStateById = useMemo(
    () => (wsTodos?.length ? new Map(wsTodos.map((todo) => [todo.id, todo.state])) : undefined),
    [wsTodos],
  )
  return (
    <section
      className={cn(
        "flex flex-col gap-2.5 rounded-xl border border-border/75 bg-muted/35 p-3.5 dark:bg-card/65",
        compact && "p-3",
      )}
      data-digest-batch={batch.child_item_id}
    >
      <LiveTodosSync active={batch.needs_owner.length > 0} onTodos={setWsTodos} />
      <div className="flex flex-wrap items-center justify-between gap-2">
        <a
          href={`#/items/${batch.parent_item_id}`}
          className="inline-flex items-center gap-1.5 type-callout font-medium text-foreground hover:underline"
          data-digest-back-parent
        >
          <ArrowLeftIcon className="size-3.5" aria-hidden />
          <span>{batch.parent_title}</span>
        </a>
        <span className="type-footnote tabular-nums text-muted-foreground">
          {t("views:digest.batchSummaryMeta", {
            n: batch.batch_no,
            done: batch.packets_done,
            leased: batch.packets_leased,
            backlog: batch.backlog_at_start,
          })}
        </span>
      </div>
      {batch.exposures.length > 0 && (
        <div className="flex flex-col gap-1 rounded-lg border border-destructive/35 bg-destructive/8 px-3 py-2">
          <div className="type-callout font-medium text-destructive">
            {t("views:digest.securityTitle", { count: batch.exposures.length })}
          </div>
          {batch.exposures.map((ex) => (
            <div key={ex.output_id} className="type-footnote text-foreground">
              {ex.headline}
            </div>
          ))}
        </div>
      )}
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 type-footnote text-muted-foreground" data-digest-batch-outputs>
        <span className="type-label text-tertiary">{t("views:digest.recordedTitle")}</span>
        <span>{t("views:digest.recordedTodos", { count: batch.todos_count })}</span>
        <span>·</span>
        <span>{t("views:digest.recordedChanges", { count: batch.changes_count })}</span>
      </div>
      <NeedsOwnerList items={batch.needs_owner} liveStateById={liveStateById} onDropTodo={onDropTodo} />
      <InputConvs inputs={batch.inputs} compact={compact} />
      {!compact && batch.audit_changes.length > 0 && (
        <details className="type-footnote text-muted-foreground" data-digest-audit>
          <summary className="cursor-pointer select-none text-tertiary hover:text-foreground">
            {t("views:digest.auditToggle", { count: batch.audit_changes.length })}
          </summary>
          <div className="mt-1.5 flex max-h-40 flex-col gap-0.5 overflow-auto border-l border-border/70 pl-2 font-mono text-[11px]">
            {batch.audit_changes.map((c) => (
              <div key={c.id} className="truncate">
                {c.op} {c.target}
                {c.packet_id ? ` (${c.packet_id})` : ""}
              </div>
            ))}
          </div>
        </details>
      )}
    </section>
  )
}
