import assert from "node:assert/strict"
import { test } from "node:test"
import { inactiveRecord } from "../src/channels/send-recovery-model.ts"
import { canUndoDecisionAnswer } from "../src/decision-options.ts"

test("inactiveRecord relies strictly on structured out.decision identity rather than status strings", () => {
  assert.equal(inactiveRecord({ out: { decision: "dec_f" } }, "dec_f"), false)
  assert.equal(inactiveRecord({ out: { decision: null } }, "dec_f"), true)
  assert.equal(inactiveRecord({ out: { decision: "dec_other" } }, "dec_f"), true)
  assert.equal(inactiveRecord({ out: undefined }, "dec_f"), true)
  assert.equal(inactiveRecord({}, "dec_f"), true)
})

test("canUndoDecisionAnswer checks Hub undo contract and never offers undo without undo metadata", () => {
  const now = 1_700_000_000_000
  assert.equal(canUndoDecisionAnswer({ undo: { operation: "domain" } }, null, now), true)
  assert.equal(canUndoDecisionAnswer({ undo: null, undo_until: null }, null, now), false)
  assert.equal(canUndoDecisionAnswer({}, null, now), false)
  assert.equal(canUndoDecisionAnswer({ undo: null, undo_until: now + 60_000 }, null, now), true)
  assert.equal(canUndoDecisionAnswer({ undo: { operation: "domain" }, undo_until: now - 1 }, null, now), false)
  assert.equal(canUndoDecisionAnswer({ undo: { operation: "domain" } }, { undo_until: null }, now), false)
  assert.equal(canUndoDecisionAnswer({ undo: null }, { undo_until: now + 60_000 }, now), true)
  assert.equal(canUndoDecisionAnswer({ undo: null }, { undo_until: now }, now), false)
})
