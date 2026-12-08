/* Workspace Digest Bot binding and typed operational status (`/api/digest/bot`). */
import { modReq } from "@/api"
import type { DigestState } from "@/gen"

export type DigestBotStatus = {
  schedule_id: string | null
  digest_state?: DigestState
}

export const digestBotApi = {
  get: (signal?: AbortSignal) => modReq<DigestBotStatus>("GET", "/digest/bot", undefined, signal),
}
