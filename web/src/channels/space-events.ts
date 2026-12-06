import type { HubEvent } from "@/api"
import type { ModuleEvent } from "@/store"

/** Narrows `SpaceView` SSE refreshes to the viewed space id for `space` and `chan_message` events. */
export function matchesSpaceViewEvent(e: HubEvent | ModuleEvent, spaceId: string): boolean {
  if (e.type === "space") return e.id === spaceId
  if (e.type === "chan_message") return e.space_id === spaceId
  return true
}
