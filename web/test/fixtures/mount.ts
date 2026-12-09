import type { ReactNode } from "react"
import { createRoot, type Root } from "react-dom/client"
import i18n, { languageReady, type Lang } from "../../src/i18n/index.ts"

export interface MountFixtureOptions {
  /** Override the initial locale before mounting and await its lazy catalog (without writing `localStorage`). */
  lang?: Lang
}

/**
 * Mounts a standalone browser-test fixture into `#root` after the active locale catalog finishes loading,
 * matching `web/src/main.tsx` so the first frame never flashes the `zh-CN` fallback during English runs.
 *
 * Waits to render instead of blocking module evaluation because the locale chunk can share code with the entry.
 */
export async function mountFixture(node: ReactNode, options?: MountFixtureOptions): Promise<Root> {
  await languageReady
  if (options?.lang && i18n.language !== options.lang) {
    await i18n.changeLanguage(options.lang)
  }
  const rootEl = document.getElementById("root")
  if (!rootEl) {
    throw new Error("mountFixture: missing #root element")
  }
  const root = createRoot(rootEl)
  root.render(node)
  return root
}
