import assert from "node:assert/strict"
import { test } from "node:test"

const m = await import("../src/integrations/disconnect-upstream.ts")
const i18n = await import("../src/i18n/index.ts")

test("summarizeDisconnectToast stays quiet on unsupported/failed/skipped and confirms full revocation", async () => {
  // Omitted upstream_revoke -> standard quiet toast
  assert.equal(m.summarizeDisconnectToast([{ id: "c1", label: "A" }], false), "已断开")
  assert.equal(m.summarizeDisconnectToast([{ id: "c1", label: "A" }], true), "已断开，并清理了记录")

  // Skipped (user unchecked revoke upstream) -> standard quiet toast
  assert.equal(
    m.summarizeDisconnectToast(
      [{ id: "c1", label: "Plugin", upstreamRevoke: { status: "skipped" } }],
      false,
    ),
    "已断开",
  )

  // Unsupported and failed -> quiet standard toast (never disturbs user; recorded in audit/metrics)
  assert.equal(
    m.summarizeDisconnectToast(
      [{ id: "c2", label: "Example Plugin", upstreamRevoke: { status: "unsupported", manual_hint: "example-gateway cred revoke <id>" } }],
      false,
    ),
    "已断开",
  )
  assert.equal(
    m.summarizeDisconnectToast(
      [{ id: "c3", label: "Gateway", upstreamRevoke: { status: "failed", error: "connection refused" } }],
      true,
    ),
    "已断开，并清理了记录",
  )
  assert.equal(
    m.summarizeDisconnectToast(
      [
        { id: "c1", label: "OAuth", upstreamRevoke: { status: "revoked" } },
        { id: "c3", label: "Gateway", upstreamRevoke: { status: "failed", error: "upstream 503" } },
      ],
      false,
    ),
    "已断开",
  )

  // Revoked -> concise confirmation toast in zh-CN and en
  assert.equal(
    m.summarizeDisconnectToast(
      [{ id: "c1", label: "OAuth", upstreamRevoke: { status: "revoked" } }],
      false,
    ),
    "已断开，上游凭据已撤销",
  )
  assert.equal(
    m.summarizeDisconnectToast(
      [{ id: "c1", label: "OAuth", upstreamRevoke: { status: "revoked" } }],
      true,
    ),
    "已断开，上游凭据已撤销并清理了记录",
  )

  await i18n.default.changeLanguage("en")
  try {
    assert.equal(
      m.summarizeDisconnectToast(
        [{ id: "c1", label: "OAuth", upstreamRevoke: { status: "revoked" } }],
        false,
      ),
      "Disconnected; upstream credentials revoked",
    )
    assert.equal(
      m.summarizeDisconnectToast(
        [{ id: "c3", label: "Gateway", upstreamRevoke: { status: "failed", error: "upstream 503" } }],
        false,
      ),
      "Disconnected",
    )
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
})

test("executeDisconnectBatch skips already-disconnected ids on retry", async () => {
  const leaving = [
    { id: "alpha", label: "Bot" },
    { id: "beta", label: "Self" },
  ]
  const progress = m.createDisconnectProgress()
  const cleanupCalls = []
  const disconnectCalls = []
  let failAlphaOnce = true

  await assert.rejects(
    m.executeDisconnectBatch(leaving, progress, {
      runCleanup: async (id) => {
        cleanupCalls.push(id)
      },
      disconnect: async (id) => {
        disconnectCalls.push(id)
        if (id === "beta") {
          return { upstream_revoke: { status: "unsupported" } }
        }
        if (id === "alpha" && failAlphaOnce) {
          failAlphaOnce = false
          throw new Error("temporary 503")
        }
        return { upstream_revoke: { status: "failed", error: "upstream timeout" } }
      },
    }),
    /temporary 503/,
  )

  assert.deepEqual(cleanupCalls, ["alpha", "beta"])
  assert.deepEqual(disconnectCalls, ["beta", "alpha"])
  assert.equal(m.completedOutcomes(leaving, progress).length, 1)

  // Retrying must NOT re-run cleanup or re-DELETE beta (which would 404).
  const outcomes = await m.executeDisconnectBatch(leaving, progress, {
    runCleanup: async (id) => {
      cleanupCalls.push(id)
    },
    disconnect: async (id) => {
      disconnectCalls.push(id)
      return { upstream_revoke: { status: "failed", error: "upstream timeout" } }
    },
  })

  assert.deepEqual(cleanupCalls, ["alpha", "beta"], "completed cleanups must not re-run on retry")
  assert.deepEqual(disconnectCalls, ["beta", "alpha", "alpha"], "already-disconnected beta must not be deleted twice")
  assert.deepEqual(
    outcomes.map((o) => [o.id, o.upstreamRevoke?.status]),
    [
      ["beta", "unsupported"],
      ["alpha", "failed"],
    ],
  )
})
