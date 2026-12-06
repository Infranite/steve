/* Pure structural predicates for channel send-recovery cards.
 * Kept free of React, DOM, and Vite `@/` aliases so Node unit tests exercise exact production logic. */

export function inactiveRecord(
  m: { out?: { decision?: string | null } | null },
  decision: string,
): boolean {
  return m.out?.decision !== decision
}
