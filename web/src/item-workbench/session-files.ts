import { getTranscript } from "@/data/transcript"
import { toolFilePatches } from "@/data/transcript-model"
import type { ItemGitDiffFile } from "@/gen"
import { filesOf } from "@/session/data"

/**
 * Aggregate edited files across one or more sessions from loaded transcripts as an
 * offline / no-branch fallback (kept separate from `git-pane.tsx` so lightweight views
 * like the summary rail do not statically pull in diff/commit diagram chunks).
 */
export function aggregateSessionFiles(sessionIds: string[]): ItemGitDiffFile[] {
  const byPath = new Map<string, [number, number]>()
  for (const sid of sessionIds) {
    const tr = getTranscript(sid)
    if (!tr) continue
    const files = filesOf(tr.turns.flatMap((turn) => turn.ev))
    for (const [path, added, removed] of files) {
      const prev = byPath.get(path) ?? [0, 0]
      prev[0] += added
      prev[1] += removed
      byPath.set(path, prev)
    }
  }
  return [...byPath.entries()]
    .sort((a, b) => b[1][0] + b[1][1] - (a[1][0] + a[1][1]))
    .map(([path, [added, removed]]) => ({
      path,
      status: "modified",
      added,
      removed,
      binary: false,
    }))
}

/** Collect recorded per-file diff snippets across loaded transcripts for fallback previewing. */
export function getSessionFilePatch(sessionIds: string[], path: string): string {
  const chunks: string[] = []
  for (const sid of sessionIds) {
    const tr = getTranscript(sid)
    if (!tr) continue
    for (const turn of tr.turns) {
      for (const ev of turn.ev) {
        const chunk = toolFilePatches(ev)[path]
        if (chunk) chunks.push(chunk)
      }
    }
  }
  return chunks.join("\n⋯\n")
}
