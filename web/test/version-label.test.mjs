import assert from "node:assert/strict"
import { test } from "node:test"
import {
  formatBuildVersion,
  formatBuildVersionTitle,
  formatSidebarVersionLines,
  isPreOnlineBuild,
  readableVersion,
  shortVersion,
} from "../src/version-label.ts"
import i18n from "../src/i18n/index.ts"

const FULL_COMMIT = "afdc761960000000000000000000000000000000"

test("formatBuildVersion formats pre-online builds with 8-char commit and full title", () => {
  const meta = { channel: "pre-online", commit: FULL_COMMIT }
  assert.equal(isPreOnlineBuild(meta), true)
  assert.equal(formatBuildVersion("0.24.2", meta), "0.24.2 (pre-online @ afdc7619)")
  assert.equal(formatBuildVersionTitle("0.24.2", meta), `0.24.2 (pre-online @ ${FULL_COMMIT})`)
  assert.equal(formatBuildVersion("0.24.2", { channel: "pre-online", commit: "AFDC76196ABCD" }), "0.24.2 (pre-online @ afdc7619)")
  assert.equal(formatBuildVersion("0.24.2", { channel: "pre-online", commit: "abc12" }), "0.24.2 (pre-online @ abc12)")
  for (const commit of [null, undefined, "", "   "]) {
    assert.equal(formatBuildVersion("0.24.2", { channel: "pre-online", commit }), "0.24.2 (pre-online)")
    assert.equal(formatBuildVersionTitle("0.24.2", { channel: "pre-online", commit }), "0.24.2 (pre-online)")
  }
})

test("release builds, unknown channels, dev builds, and empty versions render unchanged", () => {
  for (const channel of [null, undefined, ""]) {
    const releaseMeta = { channel, commit: FULL_COMMIT }
    assert.equal(isPreOnlineBuild(releaseMeta), false)
    assert.equal(formatBuildVersion("0.24.2", releaseMeta), "0.24.2")
    assert.equal(formatBuildVersionTitle("0.24.2", releaseMeta), "0.24.2")
  }
  assert.equal(formatBuildVersion("0.24.2", { channel: "canary", commit: FULL_COMMIT }), "0.24.2")
  assert.equal(formatBuildVersion("dev", null), "dev")
  assert.equal(formatBuildVersion("", { channel: "pre-online", commit: FULL_COMMIT }), "")
  assert.equal(formatBuildVersionTitle("", { channel: "pre-online", commit: FULL_COMMIT }), "")
  assert.deepEqual(readableVersion("20261105-120301-4d419d6a1234"), {
    when: "2026-11-05 12:03",
    commit: "4d419d6a",
    raw: "20261105-120301-4d419d6a1234",
  })
  assert.equal(shortVersion("20261105-120301-4d419d6a1234"), "4d419d6a")
  assert.equal(shortVersion("0.24.2"), "0.24.2")
})

test("formatSidebarVersionLines renders zh-CN and en labels for pre-online and unchanged release builds", async () => {
  const copy = () => ({
    combined: (web, hub) => i18n.t("core:sidebar.versions", { web, hub }),
    frontend: (web) => i18n.t("core:sidebar.versionFrontend", { web }),
    backend: (hub) => i18n.t("core:sidebar.versionBackend", { hub }),
    unknown: i18n.t("core:sidebar.versionUnknown"),
    fetching: i18n.t("pages:version.fetching"),
  })

  try {
    await i18n.changeLanguage("zh-CN")
    assert.deepEqual(
      formatSidebarVersionLines("0.24.2", "0.24.2", { channel: null, commit: FULL_COMMIT }, copy()),
      {
        stacked: false,
        text: "客户端 0.24.2 · 服务端 0.24.2",
        title: "客户端 0.24.2 · 服务端 0.24.2",
      },
    )
    assert.deepEqual(
      formatSidebarVersionLines("0.24.2", "0.24.2", { channel: "pre-online", commit: FULL_COMMIT }, copy()),
      {
        stacked: true,
        frontend: "客户端 0.24.2",
        backend: "服务端 0.24.2 (pre-online @ afdc7619)",
        title: `客户端 0.24.2 · 服务端 0.24.2 (pre-online @ ${FULL_COMMIT})`,
      },
    )
    assert.deepEqual(
      formatSidebarVersionLines("20261105-120301-4d419d6a", "", { channel: "pre-online", commit: FULL_COMMIT }, copy()),
      {
        stacked: false,
        text: "客户端 4d419d6a · 服务端 …",
        title: "客户端 20261105-120301-4d419d6a · 服务端 正在获取…",
      },
    )

    await i18n.changeLanguage("en")
    assert.deepEqual(
      formatSidebarVersionLines("0.24.2", "0.24.2", { channel: null, commit: FULL_COMMIT }, copy()),
      {
        stacked: false,
        text: "Frontend 0.24.2 · Backend 0.24.2",
        title: "Frontend 0.24.2 · Backend 0.24.2",
      },
    )
    assert.deepEqual(
      formatSidebarVersionLines("0.24.2", "0.24.2", { channel: "pre-online", commit: FULL_COMMIT }, copy()),
      {
        stacked: true,
        frontend: "Frontend 0.24.2",
        backend: "Backend 0.24.2 (pre-online @ afdc7619)",
        title: `Frontend 0.24.2 · Backend 0.24.2 (pre-online @ ${FULL_COMMIT})`,
      },
    )
  } finally {
    await i18n.changeLanguage("zh-CN")
  }
})
