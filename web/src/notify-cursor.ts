export type NoticeCursorScope = {
  userId: string | null
  workspaceId: string | null
}

export function scopeOfShell(
  me?: { user_id?: string | null } | null,
  workspace?: { id?: string | null } | null,
): NoticeCursorScope {
  return {
    userId: me?.user_id ?? null,
    workspaceId: workspace?.id ?? null,
  }
}

export function sameNoticeScope(a: NoticeCursorScope, b: NoticeCursorScope): boolean {
  return a.userId === b.userId && a.workspaceId === b.workspaceId
}

export function nextNoticeSeen(
  prevSeen: number,
  prevScope: NoticeCursorScope,
  incomingSeen: number,
  nextScope: NoticeCursorScope,
): number {
  return sameNoticeScope(prevScope, nextScope) ? Math.max(prevSeen, incomingSeen) : incomingSeen
}

export function reconcileReadNotificationsAck(
  currentSeen: number,
  currentScope: NoticeCursorScope,
  requestScope: NoticeCursorScope,
  ackSeen: number,
): number {
  return sameNoticeScope(currentScope, requestScope) && ackSeen > currentSeen
    ? ackSeen
    : currentSeen
}
