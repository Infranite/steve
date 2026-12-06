/** Pure build-version formatting helpers shared by the sidebar footer, Settings · 关于, and node --test. */

export const BUILD_COMMIT_SHORT_LEN = 8
export const PRE_ONLINE_CHANNEL = "pre-online"

export type BuildMeta = {
  channel?: string | null
  commit?: string | null
}

/** Whether the running Hub binary was built for the `pre-online` trial channel. */
export function isPreOnlineBuild(meta?: BuildMeta | null): boolean {
  return meta?.channel?.trim() === PRE_ONLINE_CHANNEL
}

function normalizedCommit(commit: string | null | undefined, maxLen?: number): string | undefined {
  const clean = commit?.trim().toLowerCase()
  if (!clean) return undefined
  return maxLen === undefined ? clean : clean.slice(0, maxLen)
}

function formatWithBuildChannel(v: string, meta: BuildMeta | null | undefined, commitLen?: number): string {
  if (!v || !isPreOnlineBuild(meta)) return v
  const commit = normalizedCommit(meta?.commit, commitLen)
  return commit ? `${v} (${PRE_ONLINE_CHANNEL} @ ${commit})` : `${v} (${PRE_ONLINE_CHANNEL})`
}

/** Format a version label for display: appends `(pre-online @ <short-sha>)` only for pre-online builds. */
export function formatBuildVersion(v: string, meta?: BuildMeta | null): string {
  return formatWithBuildChannel(v, meta, BUILD_COMMIT_SHORT_LEN)
}

/** Format a full hover/tooltip version label: preserves the complete commit SHA on pre-online builds. */
export function formatBuildVersionTitle(v: string, meta?: BuildMeta | null): string {
  return formatWithBuildChannel(v, meta)
}

export type SidebarVersionLabels =
  | { stacked: false; text: string; title: string }
  | { stacked: true; frontend: string; backend: string; title: string }

export type SidebarVersionCopy = {
  combined: (web: string, hub: string) => string
  frontend: (web: string) => string
  backend: (hub: string) => string
  unknown: string
  fetching: string
}

/** Format the sidebar footer version display: stacked on pre-online builds so `@ <sha>` is never truncated,
 *  and identical to the single-line release layout otherwise. */
export function formatSidebarVersionLines(
  loadedWeb: string,
  hubVersion: string,
  meta: BuildMeta | null | undefined,
  copy: SidebarVersionCopy,
): SidebarVersionLabels {
  if (!hubVersion) {
    return {
      stacked: false,
      text: copy.combined(loadedWeb, copy.unknown),
      title: copy.combined(loadedWeb, copy.fetching),
    }
  }
  if (isPreOnlineBuild(meta)) {
    return {
      stacked: true,
      frontend: copy.frontend(loadedWeb),
      backend: copy.backend(formatBuildVersion(hubVersion, meta)),
      title: copy.combined(loadedWeb, formatBuildVersionTitle(hubVersion, meta)),
    }
  }
  return {
    stacked: false,
    text: copy.combined(loadedWeb, hubVersion),
    title: copy.combined(loadedWeb, hubVersion),
  }
}
