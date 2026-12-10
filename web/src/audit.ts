/* The audit trail as the settings read it (`GET /api/audit`): one entry is who did what to what, with the detail
 * its writer kept. Generic entries format by shape (an id by what it is called, a `before`/`after` pair as what
 * changed) so newly added actions still read, while `onboard.*` and `plugin.*` format their typed payloads. */
import { t as tr } from "./i18n/index.ts"

export type AuditEntry = { id: number; ts: number; actor: string; action: string; target: string; detail: Record<string, unknown> | null }
export type AuditPage = { entries: AuditEntry[]; /** what the ids of the entries are called now */ names: Record<string, string>; more: boolean }
export type AuditWords = { names: Record<string, string>; purposes: Record<string, string>; workspaceId?: string | null }
type Names = Record<string, string>

/** `settings.models.migrate` → `settings_models_migrate`: an action's key among the labels */
export const actionKey = (action: string) => action.replaceAll(".", "_")

/** the keys an entry's action may have words under, the most telling first: an action on something of a `type`
 *  (`party.create` of an `org`) for that type, then for itself */
export function actionKeys(e: AuditEntry): string[] {
  const key = actionKey(e.action), type = e.detail?.type
  if (e.action === "preauthorized.public_repo_push" && e.detail?.action === "push_branch_pr_open_failed") {
    return ["preauthorized_public_repo_push_pr_failed", key]
  }
  return typeof type === "string" && /^[a-z_]+$/.test(type) ? [`${key}_${type}`, key] : [key]
}

const isObj = (v: unknown): v is Record<string, unknown> => !!v && typeof v === "object" && !Array.isArray(v)
const same = (a: unknown, b: unknown) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null)

/** one value of a detail in words: an id by its name, a model choice as "harness · models · effort", a list joined */
export function shown(v: unknown, names: Names = {}): string {
  if (v == null) return "—"
  if (typeof v === "string") return names[v] ?? v
  if (typeof v !== "object") return String(v)
  if (Array.isArray(v)) return v.map((x) => shown(x, names)).join(", ")
  const o = v as Record<string, unknown>
  if (typeof o.harness === "string" && Array.isArray(o.models)) return [o.harness, o.models.join(", "), o.effort].filter(Boolean).join(" · ")
  return JSON.stringify(v)
}

/** the keys whose value an entry changed (its `before` and `after` differ), in the order they were written */
export function changed(e: AuditEntry): string[] {
  const b = e.detail?.before, a = e.detail?.after
  if (!isObj(b) || !isObj(a)) return []
  return [...new Set([...Object.keys(b), ...Object.keys(a)])].filter((k) => !same(b[k], a[k]))
}

/** an entry's detail as lines of `[key, text]`: a `before`/`after` pair is one "old → new" line per changed key,
 *  every other key is one line; empty lists say nothing */
export function detailLines(e: AuditEntry, names: Names = {}): [string, string][] {
  const d = e.detail ?? {}, keys = changed(e), pair = isObj(d.before) && isObj(d.after)
  const b = (d.before ?? {}) as Record<string, unknown>, a = (d.after ?? {}) as Record<string, unknown>
  const out: [string, string][] = keys.map((k) => [k, `${shown(b[k], names)} → ${shown(a[k], names)}`])
  for (const [k, v] of Object.entries(d)) {
    if (pair && (k === "before" || k === "after")) continue
    if (Array.isArray(v) && !v.length) continue
    out.push([k, shown(v, names)])
  }
  return out
}

/** `models.route` → `route`: the purpose a stored model setting is of; "" for a key that is not a purpose's
 *  (the marker a migration leaves, say) */
export const purposeOf = (key: string) => key === "models.seeded" ? "" : /^models\.([a-z_]+)$/.exec(key)?.[1] ?? ""

/** the readable target shown in the row title: plugin/library payload first for `plugin.*`, else Hub entity name */
export function auditTarget(e: AuditEntry, w: AuditWords): string {
  if (e.action.startsWith("plugin.")) {
    const d = e.detail ?? {}
    if (typeof d.plugin === "string" && d.plugin) return d.plugin
    if (typeof d.store === "string" && d.store) return d.store
    return e.target || ""
  }
  if (w.workspaceId && e.target === w.workspaceId) return ""
  if (w.names[e.target]) return w.names[e.target]
  return ""
}

/** fallback secondary label for a collapsed step when `auditSummary` is empty */
export function auditStepTask(e: AuditEntry, w: AuditWords): string | undefined {
  if (e.action.startsWith("plugin.")) {
    const target = auditTarget(e, w)
    return target || undefined
  }
  return e.target && e.target !== w.workspaceId ? (w.names[e.target] ?? e.target) : undefined
}

/** localized row title (action + readable target when present) */
export function auditTitle(e: AuditEntry, w: AuditWords): string {
  const action = tr(actionKeys(e).map((k) => `manage:audit.action.${k}`), { defaultValue: e.action })
  const target = auditTarget(e, w)
  return target ? tr("manage:audit.withTarget", { action, target }) : action
}

const KIB = 1024, MIB = KIB * 1024, GIB = MIB * 1024, TIB = GIB * 1024
function fmtAuditBytes(bytes: number): string {
  if (bytes >= TIB) return (bytes / TIB).toFixed(1).replace(/\.0$/, "") + " TB"
  if (bytes >= GIB) return (bytes / GIB).toFixed(1).replace(/\.0$/, "") + " GB"
  if (bytes >= MIB) return (bytes / MIB).toFixed(1).replace(/\.0$/, "") + " MB"
  if (bytes >= KIB) return (bytes / KIB).toFixed(1).replace(/\.0$/, "") + " KB"
  return `${Math.round(bytes)} B`
}

/** concise secondary summary shown beside the row title */
export function auditSummary(e: AuditEntry, w: AuditWords): string {
  const d = e.detail ?? {}, sep = tr("shell:list.sep")
  const list = (v: unknown) => (Array.isArray(v) ? v.map(String) : [])
  const purpose = (k: string) => w.purposes[k] ?? k
  const fields = list(d.fields).map((f) => tr(`manage:audit.field.${f}`, { defaultValue: f }))
  const parts: string[] = []
  if (fields.length) parts.push(fields.join(sep))
  if (typeof d.memories === "number" && d.memories > 0) parts.push(tr("manage:audit.memories", { count: d.memories }))
  if (typeof d.person === "string") parts.push(tr("manage:audit.person", { name: w.names[d.person] ?? d.person }))
  if (e.action.startsWith("onboard.")) {
    parts.push(...list(d.purposes).map(purpose), ...list(d.created))
    if (typeof d.how === "string") parts.push(tr(`manage:audit.how.${d.how}`, { defaultValue: d.how }))
  }
  if (e.action.startsWith("disk.")) {
    if (typeof d.trigger === "string") parts.push(tr(`manage:audit.diskTrigger.${d.trigger}`, { defaultValue: d.trigger }))
    if (typeof d.freed_bytes === "number" && d.freed_bytes > 0) parts.push(tr("manage:audit.diskFreed", { bytes: fmtAuditBytes(d.freed_bytes) }))
    const items = Array.isArray(d.items) ? d.items.length : 0
    if (items > 0) parts.push(tr("manage:audit.diskItems", { count: items }))
    const removed = Array.isArray(d.removed) ? d.removed.length : 0
    if (removed > 0) parts.push(tr("manage:audit.diskRemoved", { count: removed }))
  }
  if (e.action.startsWith("plugin.")) {
    if (typeof d.from === "string" && typeof d.to === "string") {
      parts.push(`${d.from} → ${d.to}`)
    } else if (typeof d.version === "string" && d.version) {
      parts.push(d.version)
    }
    if (d.auto_rollback === true) parts.push(tr("manage:audit.pluginAutoRollback"))
    if (d.reinstalled === true) parts.push(tr("manage:audit.pluginReinstalled"))
    if (e.action === "plugin.store.refresh" && d.ok === false) {
      parts.push(tr("manage:audit.pluginRefreshFailed"))
    } else if (typeof d.plugins === "number" && (e.action === "plugin.store.add" || e.action === "plugin.store.refresh")) {
      parts.push(tr("manage:audit.pluginPlugins", { count: d.plugins }))
    }
    if ((e.action === "plugin.instance.stop" || e.action === "plugin.companion.stop") && typeof d.reason === "string") {
      parts.push(tr(`manage:audit.pluginStopReason.${d.reason}`, { defaultValue: d.reason }))
    }
    if ((e.action === "plugin.instance.crash" || e.action === "plugin.companion.crash") && typeof d.consecutive_failures === "number") {
      parts.push(tr("manage:audit.pluginCrashFailures", { count: d.consecutive_failures }))
    }
  }
  parts.push(...changed(e).map(purposeOf).filter(Boolean).map(purpose))
  return parts.join(sep)
}

const PLUGIN_ENTITY_KEYS = new Set(["connection"])

/** detail rows rendered under an expanded entry, translating model purposes and plugin detail keys */
export function auditDetailRows(e: AuditEntry, w: AuditWords): { label: string; value: string }[] {
  const isPlugin = e.action.startsWith("plugin.")
  return detailLines(e, isPlugin ? {} : w.names).map(([k, v]) => {
    const purpose = w.purposes[purposeOf(k)]
    const label = purpose ?? (isPlugin ? tr(`manage:audit.detailKey.${k}`, { defaultValue: k }) : k)
    const resolved = isPlugin && PLUGIN_ENTITY_KEYS.has(k) ? (w.names[v] ?? v) : v
    const value = (e.action === "plugin.instance.stop" || e.action === "plugin.companion.stop") && k === "reason"
      ? tr(`manage:audit.pluginStopReason.${resolved}`, { defaultValue: resolved })
      : resolved
    return { label, value }
  })
}
