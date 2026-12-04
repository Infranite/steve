/** Pure build-version formatting helpers shared by the sidebar footer, Settings · 关于, and node --test. */

export const BUILD_COMMIT_SHORT_LEN = 8
export const PRE_ONLINE_CHANNEL = "pre-online"

export type BuildMeta = {
  channel?: string | null
  commit?: string | null
}

/** Release builds are named `YYYYMMDD-HHMMSS-<commit>`; anything else (dev, SemVer, or hand-set STEVE_VERSION) is shown as is. */
export function readableVersion(v: string): { when?: string; commit?: string; raw: string } {
  const m = /^(\d{4})(\d{2})(\d{2})-(\d{2})(\d{2})\d{2}-([0-9a-f]{6,40})(.*)$/i.exec(v)
  return m ? { when: `${m[1]}-${m[2]}-${m[3]} ${m[4]}:${m[5]}`, commit: m[6].slice(0, 8) + m[7], raw: v } : { raw: v }
}

/** A version short enough for one line (the sidebar, ST-21): a legacy timestamp build by its commit, anything else as is. */
export function shortVersion(v: string): string {
  return readableVersion(v).commit ?? v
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
  const webShort = shortVersion(loadedWeb)
  if (!hubVersion) {
    return {
      stacked: false,
      text: copy.combined(webShort, copy.unknown),
      title: copy.combined(loadedWeb, copy.fetching),
    }
  }
  const hubShortBase = shortVersion(hubVersion)
  if (isPreOnlineBuild(meta)) {
    return {
      stacked: true,
      frontend: copy.frontend(webShort),
      backend: copy.backend(formatBuildVersion(hubShortBase, meta)),
      title: copy.combined(loadedWeb, formatBuildVersionTitle(hubVersion, meta)),
    }
  }
  return {
    stacked: false,
    text: copy.combined(webShort, hubShortBase),
    title: copy.combined(loadedWeb, hubVersion),
  }
}
