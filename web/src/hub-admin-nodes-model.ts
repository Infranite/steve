export type AdminNodeStatus = "online" | "offline" | "paused" | "pending" | "revoked"
export type AdminNodeAction = "pause" | "resume" | "revoke"
export type AdminNodeLifecycle = "pending" | "active" | "paused" | "revoked"

export function adminNodeStatus(node: { state: AdminNodeLifecycle; linked: boolean }): AdminNodeStatus {
  if (node.state === "revoked") return "revoked"
  if (node.state === "paused") return "paused"
  if (node.state === "pending") return "pending"
  return node.linked ? "online" : "offline"
}

export function adminNodeActions(node: { local: boolean; state: AdminNodeLifecycle }): AdminNodeAction[] {
  if (node.state === "revoked") return []
  if (node.state === "pending") return node.local ? [] : ["revoke"]
  if (node.state === "paused") return node.local ? ["resume"] : ["resume", "revoke"]
  return node.local ? ["pause"] : ["pause", "revoke"]
}

export function adminNodeOwnerLabel(
  node: { local: boolean; owner: string; owner_name: string | null; is_mine: boolean },
  labels: { systemOwner: string; unnamed: string },
): string {
  if (node.local && node.owner === "system") return labels.systemOwner
  const named = node.owner_name?.trim()
  if (named) return named
  const raw = node.owner?.trim()
  if (raw) return raw
  return labels.unnamed
}

export function sortAdminNodes<
  T extends { node_id: string; local: boolean; state: AdminNodeLifecycle | string; created: number },
>(nodes: readonly T[]): T[] {
  return [...nodes].sort((a, b) => {
    if (a.local !== b.local) return a.local ? -1 : 1
    const aRevoked = a.state === "revoked"
    const bRevoked = b.state === "revoked"
    if (aRevoked !== bRevoked) return aRevoked ? 1 : -1
    if (a.created !== b.created) return a.created - b.created
    return a.node_id.localeCompare(b.node_id)
  })
}
