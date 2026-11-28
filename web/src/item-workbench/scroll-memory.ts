/* Bounded scroll position memory for seamless Item <-> Session round-trips. */

const MAX_REMEMBERED_ITEMS = 64
const itemScrollPositions = new Map<string, number>()

export function rememberItemScroll(itemId: string, scrollTop: number): void {
  if (!itemId) return
  itemScrollPositions.delete(itemId)
  itemScrollPositions.set(itemId, Math.max(0, scrollTop))
  if (itemScrollPositions.size > MAX_REMEMBERED_ITEMS) {
    const oldest = itemScrollPositions.keys().next().value
    if (oldest !== undefined) itemScrollPositions.delete(oldest)
  }
}

export function recallItemScroll(itemId: string): number | null {
  const saved = itemScrollPositions.get(itemId)
  return saved === undefined ? null : saved
}
