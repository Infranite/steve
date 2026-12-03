import assert from "node:assert/strict"
import { test } from "node:test"
import i18n, { t } from "../src/i18n/index.ts"
import { formatDispatchTimelineEvent } from "../src/dispatch-timeline.ts"

const NODES = [
  { id: "local", name: "Hub" },
  { id: "nod_mbp_1", name: "Studio-Mac" },
  { id: "nod_unnamed", name: "   " },
]

const botLabel = (id) => ({ dev: "Dev Bot", review: "Review Bot" }[id] ?? id)

test("dispatch timeline displays friendly remote Node names, localized local label, and node_mismatch reason", async () => {
  await i18n.changeLanguage("zh-CN")
  try {
    const selectedRemote = formatDispatchTimelineEvent(
      JSON.stringify({ code: "selected", bot: "dev", node: "nod_mbp_1", why: "空闲" }),
      t,
      botLabel,
      NODES,
    )
    assert.ok(selectedRemote.includes("Studio-Mac"), selectedRemote)
    assert.ok(!selectedRemote.includes("nod_mbp_1"), selectedRemote)

    const selectedLocal = formatDispatchTimelineEvent(
      JSON.stringify({ code: "selected", bot: "dev", node: "local", why: null }),
      t,
      botLabel,
      NODES,
    )
    assert.ok(selectedLocal.includes(t("manage:dispatch.local")), selectedLocal)

    const fallbackId = formatDispatchTimelineEvent(
      JSON.stringify({ code: "selected", bot: "dev", node: "nod_unnamed", why: null }),
      t,
      botLabel,
      NODES,
    )
    assert.ok(fallbackId.includes("nod_unnamed"), fallbackId)

    const invalidMismatch = formatDispatchTimelineEvent(
      JSON.stringify({ code: "invalid_choice", bot: "review", node: "nod_mbp_1", reason: "node_mismatch" }),
      t,
      botLabel,
      NODES,
    )
    assert.ok(invalidMismatch.includes("Studio-Mac"), invalidMismatch)
    assert.ok(!invalidMismatch.includes("nod_mbp_1"), invalidMismatch)
    assert.ok(invalidMismatch.includes("冲突"), invalidMismatch)

    await i18n.changeLanguage("en")
    const invalidMismatchEn = formatDispatchTimelineEvent(
      JSON.stringify({ code: "invalid_choice", bot: "review", node: "nod_mbp_1", reason: "node_mismatch" }),
      t,
      botLabel,
      NODES,
    )
    assert.ok(invalidMismatchEn.includes("Studio-Mac"), invalidMismatchEn)
    assert.ok(invalidMismatchEn.includes("pinned"), invalidMismatchEn)
  } finally {
    await i18n.changeLanguage("zh-CN")
  }
})
