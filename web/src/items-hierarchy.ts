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

/** Whether an item is a container-only daily digest parent item. */
export function isDigestParentItem(item: { src: readonly [string, string] }): boolean {
  return item.src[1] === "digest_parent"
}

/** Whether an item is a per-batch child item under a daily digest parent. */
export function isDigestBatchItem(item: { src: readonly [string, string] }): boolean {
  return item.src[1] === "digest_batch"
}

type FoldableItemLike = {
  id: string
  src: readonly [string, string]
  parent?: { item?: string | null } | null
}

/** True when `item` is a batch child that should stay folded under its daily parent rather than counted flat. */
export function isFoldedDigestChild<T extends FoldableItemLike>(
  item: T,
  byId?: ReadonlyMap<string, Pick<T, "id" | "src">>,
): boolean {
  if (isDigestBatchItem(item)) return true
  const pid = item.parent?.item
  if (!pid || pid === item.id || !byId) return false
  const p = byId.get(pid)
  return !!p && isDigestParentItem(p)
}

/** Exclude folded digest batch children from flat counts and summary strips. */
export function excludeFoldedDigestChildren<T extends FoldableItemLike>(items: readonly T[]): T[] {
  const byId = new Map<string, T>()
  for (const item of items) byId.set(item.id, item)
  return items.filter((item) => !isFoldedDigestChild(item, byId))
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
  expandedIds?: ReadonlySet<string>,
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
    const collapsed =
      descendantCount > 0 &&
      (collapsedIds.has(item.id) || (isDigestParentItem(item) && !expandedIds?.has(item.id)))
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

export type GroupedHierarchyBucket<G extends string> = {
  key: G
  rootCount: number
  trees: ItemHierarchyRow[][]
}

/**
 * Fold parent-child subtrees across ALL item statuses before grouping by root status and capping closed groups.
 * Returns buckets with `rootCount` (number of top-level parent/standalone items, excluding folded children)
 * and sliceable `trees` so expanding a parent shows its cross-status children in place.
 */
export function groupHierarchyByStatus<G extends string>(
  items: readonly Item[],
  collapsedIds: ReadonlySet<string>,
  expandedIds: ReadonlySet<string> | undefined,
  groupOf: (root: Item) => G,
): Map<G, ItemHierarchyRow[][]> {
  const byId = new Map<string, Item>()
  for (const item of items) {
    if (!byId.has(item.id)) byId.set(item.id, item)
  }
  const resolveDigestRoot = (item: Item): Item => {
    let cur = item
    const visited = new Set<string>([cur.id])
    while (isFoldedDigestChild(cur, byId)) {
      const pid = cur.parent?.item
      if (!pid || visited.has(pid)) break
      const parent = byId.get(pid)
      if (!parent) break
      visited.add(pid)
      cur = parent
    }
    return cur
  }

  const pools = new Map<G, Item[]>()
  for (const item of items) {
    const bucketOwner = isFoldedDigestChild(item, byId) ? resolveDigestRoot(item) : item
    const groupKey = groupOf(bucketOwner)
    let pool = pools.get(groupKey)
    if (!pool) {
      pool = []
      pools.set(groupKey, pool)
    }
    pool.push(item)
  }

  const buckets = new Map<G, ItemHierarchyRow[][]>()
  for (const [groupKey, pool] of pools) {
    const rows = buildItemHierarchy(pool, collapsedIds, expandedIds)
    const trees: ItemHierarchyRow[][] = []
    let currentTree: ItemHierarchyRow[] | null = null
    for (const row of rows) {
      if (row.depth === 0) {
        if (currentTree) trees.push(currentTree)
        currentTree = [row]
      } else if (currentTree) {
        currentTree.push(row)
      }
    }
    if (currentTree) trees.push(currentTree)
    if (trees.length > 0) buckets.set(groupKey, trees)
  }
  return buckets
}
