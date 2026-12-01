import type { Item } from "@/store"

/** Counts distinct relationships attached to `item` across all four partitions (`blocks`, `dependents`, `relates`, `from`). */
export function totalItemRelations(item?: Item | null, dependents: Pick<Item, "id">[] = []): number {
  if (!item) return dependents.length
  if (!item.detail) {
    return Math.max(item.deps?.length ?? 0, item.relationsCount ?? 0) + dependents.length
  }
  const upIds = new Set([
    ...(item.deps ?? []),
    ...(item.relations ?? []).filter((r) => r.kind === "blocks").map((r) => r.item_id),
  ])
  const otherCount = (item.relations ?? []).filter((r) => r.kind !== "blocks").length
  return upIds.size + dependents.length + otherCount
}
