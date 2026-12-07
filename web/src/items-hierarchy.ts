import type { Item } from "@/store"

/**
 * Maximum visual indentation depth for nested child items in the list view.
 * Keeps deeply chained sub-items legible on 390px mobile screens without squeezing titles.
 */
export const MAX_ITEM_HIERARCHY_DEPTH = 3

/** Whether an item was spawned as a workflow subtask (current `script` or historical `workflow` code) rather than a manually forked item. */
export function isWorkflowChildItem(item: Pick<Item, "src">): boolean {
  return item.src[1] === "script" || item.src[1] === "workflow"
}

/**
 * Returns the parent item ID that an ItemRow should subscribe to reactively
 * via `useItemView`, or `null` when the parent link is not rendered (closed row,
 * already nested directly under its parent, or no parent item).
 */
export function parentSubscriptionId(
  parentItemId: string | null | undefined,
  opts: { closed: boolean; nestedUnderParent: boolean },
): string | null {
  if (!parentItemId || opts.closed || opts.nestedUnderParent) return null
  return parentItemId
}

export type ItemHierarchyRow = {
  id: string
  item: Item
  depth: number
  childCount: number
  descendantCount: number
  collapsed: boolean
  nestedUnderParent: boolean
  parentId: string | null
}

/**
 * Deterministically arranges visible items into a parent-child forest while preserving
 * relative sort order, breaking any parent cycles without dropping rows, and hiding
 * descendants of collapsed parent items. Compatible with VirtualList (`{ id: string }`).
 */
export function buildItemHierarchy(
  items: readonly Item[],
  collapsedIds: ReadonlySet<string>,
): ItemHierarchyRow[] {
  const indexById = new Map<string, number>()
  const uniqueItems: Item[] = []
  for (const item of items) {
    if (indexById.has(item.id)) continue
    indexById.set(item.id, uniqueItems.length)
    uniqueItems.push(item)
  }

  const effectiveParent = new Map<string, string | null>()
  for (const item of uniqueItems) {
    const pid = item.parent?.item
    effectiveParent.set(item.id, pid && pid !== item.id && indexById.has(pid) ? pid : null)
  }

  // Deterministic cycle breaking: walk each ancestor chain; if a cycle is encountered,
  // detach the cycle member with the smallest index in `uniqueItems` into a root.
  const state = new Map<string, 0 | 1 | 2>()
  for (const item of uniqueItems) {
    if (state.get(item.id) === 2) continue
    const path: string[] = []
    const posInPath = new Map<string, number>()
    let cur: string | null = item.id
    while (cur !== null && state.get(cur) !== 2) {
      const hit = posInPath.get(cur)
      if (hit !== undefined) {
        let breakId = path[hit]
        let minIdx = indexById.get(breakId) ?? Number.MAX_SAFE_INTEGER
        for (let k = hit + 1; k < path.length; k++) {
          const idx = indexById.get(path[k]) ?? Number.MAX_SAFE_INTEGER
          if (idx < minIdx) {
            minIdx = idx
            breakId = path[k]
          }
        }
        effectiveParent.set(breakId, null)
        break
      }
      posInPath.set(cur, path.length)
      path.push(cur)
      state.set(cur, 1)
      cur = effectiveParent.get(cur) ?? null
    }
    for (const id of path) {
      state.set(id, 2)
    }
  }

  const roots: Item[] = []
  const childrenByParent = new Map<string, Item[]>()
  for (const item of uniqueItems) {
    const pid = effectiveParent.get(item.id) ?? null
    if (pid === null) {
      roots.push(item)
    } else {
      let bucket = childrenByParent.get(pid)
      if (!bucket) {
        bucket = []
        childrenByParent.set(pid, bucket)
      }
      bucket.push(item)
    }
  }

  const descendantCounts = new Map<string, number>()
  const countDescendants = (id: string, visiting: Set<string>): number => {
    const cached = descendantCounts.get(id)
    if (cached !== undefined) return cached
    if (visiting.has(id)) return 0
    visiting.add(id)
    let total = 0
    for (const child of childrenByParent.get(id) ?? []) {
      total += 1 + countDescendants(child.id, visiting)
    }
    visiting.delete(id)
    descendantCounts.set(id, total)
    return total
  }
  const countVisiting = new Set<string>()
  for (const item of uniqueItems) {
    countDescendants(item.id, countVisiting)
  }

  const rows: ItemHierarchyRow[] = []
  const emitted = new Set<string>()
  const visit = (item: Item, rawDepth: number) => {
    if (emitted.has(item.id)) return
    emitted.add(item.id)
    const children = childrenByParent.get(item.id) ?? []
    const descendantCount = descendantCounts.get(item.id) ?? 0
    const collapsed = descendantCount > 0 && collapsedIds.has(item.id)
    rows.push({
      id: item.id,
      item,
      depth: Math.min(rawDepth, MAX_ITEM_HIERARCHY_DEPTH),
      childCount: children.length,
      descendantCount,
      collapsed,
      nestedUnderParent: rawDepth > 0,
      parentId: effectiveParent.get(item.id) ?? null,
    })
    if (!collapsed) {
      for (const child of children) {
        visit(child, rawDepth + 1)
      }
    }
  }

  for (const root of roots) {
    visit(root, 0)
  }
  return rows
}
