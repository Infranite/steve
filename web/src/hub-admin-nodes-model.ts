import type { AdminNodeAction } from "./gen/AdminNodeAction.ts"
import type { AdminNodeLifecycle } from "./gen/AdminNodeLifecycle.ts"
import type { AdminNodeOwnerKind } from "./gen/AdminNodeOwnerKind.ts"

export type AdminNodeStatus = "online" | "offline" | "paused" | "pending" | "revoked"
export type { AdminNodeAction, AdminNodeLifecycle, AdminNodeOwnerKind }

export function adminNodeStatus(node: { state: AdminNodeLifecycle; linked: boolean }): AdminNodeStatus {
  if (node.state === "revoked") return "revoked"
  if (node.state === "paused") return "paused"
  if (node.state === "pending") return "pending"
  return node.linked ? "online" : "offline"
}

export function adminNodeActions(node: { local: boolean; state: AdminNodeLifecycle }): AdminNodeAction[] {
  // Built-in local Node pause/resume uses devices.status on the Hub machine card, never admin nodes actions.
  if (node.local) return []
  if (node.state === "revoked") return []
  if (node.state === "pending") return ["revoke"]
  if (node.state === "paused") return ["resume", "revoke"]
  return ["pause", "revoke"]
}

export function adminNodeOwnerLabel(
  node: { owner_kind: AdminNodeOwnerKind; owner_name: string | null },
  labels: { systemOwner: string; unnamed: string },
): string {
  if (node.owner_kind === "hub") return labels.systemOwner
  const named = node.owner_name?.trim()
  if (named) return named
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
