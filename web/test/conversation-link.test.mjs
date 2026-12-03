import assert from "node:assert/strict"
import test from "node:test"
import {
  activeFocusFallback,
  conversationMessageHref,
  isOwnedDraftAnchor,
  isOwnedDraftRecord,
  ORIGINAL_MESSAGE_COLLAPSED_MAX_HEIGHT_PX,
  parseImRouteSegment,
  targetConversationMessage,
} from "../src/channels/conversation-link.ts"

test("conversationMessageHref builds canonical Steve IM hash routes", () => {
  assert.equal(conversationMessageHref("sp_ops", "cm_42"), "#/c/chan%3Asp_ops?m=cm_42")
  assert.equal(conversationMessageHref("chan:sp_ops", "cm_42"), "#/c/chan%3Asp_ops?m=cm_42")
  assert.equal(conversationMessageHref("sp_ops"), "#/c/chan%3Asp_ops")
  assert.equal(conversationMessageHref("sp_ops", "  "), "#/c/chan%3Asp_ops")
  assert.equal(conversationMessageHref("sp/1", "cm:a&b=1"), "#/c/chan%3Asp%2F1?m=cm%3Aa%26b%3D1")
})

test("parseImRouteSegment splits encoded space and optional message anchor cleanly", () => {
  assert.deepEqual(parseImRouteSegment("chan%3Asp_ops?m=cm_42"), {
    space: "chan:sp_ops",
    messageId: "cm_42",
  })
  assert.deepEqual(parseImRouteSegment("chan%3Asp_ops"), {
    space: "chan:sp_ops",
    messageId: undefined,
  })
  assert.deepEqual(parseImRouteSegment("chan%3Asp_ops?m=%20%20"), {
    space: "chan:sp_ops",
    messageId: undefined,
  })
  assert.deepEqual(parseImRouteSegment("chan%3Asp_ops?foo=1&m=cm%3A99"), {
    space: "chan:sp_ops",
    messageId: "cm:99",
  })
  // Malformed URI encoding falls back gracefully instead of throwing during route render.
  assert.deepEqual(parseImRouteSegment("chan:%ZZ?m=cm_1"), {
    space: "chan:%ZZ",
    messageId: "cm_1",
  })
})

test("targetConversationMessage prefers reply_to.id over subjectId", () => {
  assert.equal(targetConversationMessage({ reply_to: { id: "cm_in" } }, "cm_out"), "cm_in")
  assert.equal(targetConversationMessage({ reply_to: null }, "cm_out"), "cm_out")
  assert.equal(targetConversationMessage(undefined, "cm_in"), "cm_in")
  assert.equal(targetConversationMessage(null, ""), undefined)
  assert.ok(ORIGINAL_MESSAGE_COLLAPSED_MAX_HEIGHT_PX > 0)
})

test("isOwnedDraftRecord and isOwnedDraftAnchor share one predicate including decision-only drafts without subject_id", () => {
  const ownedBySubject = { decisions: new Set(["dc_1"]), subjects: new Set(["cm_draft_1"]) }
  const ownedByDecisionOnly = { decisions: new Set(["dc_nosub"]), subjects: new Set() }
  const draftWithDecision = { id: "cm_draft_nosub", direction: "out", out: { status: "draft", decision: "dc_nosub" } }
  const sentWithDecision = { id: "cm_sent", direction: "out", out: { status: "sent", decision: "dc_nosub" } }
  const inboundMsg = { id: "cm_in", direction: "in", out: undefined }

  assert.equal(isOwnedDraftRecord(draftWithDecision, ownedByDecisionOnly), true)
  assert.equal(isOwnedDraftRecord(sentWithDecision, ownedByDecisionOnly), false)
  assert.equal(isOwnedDraftRecord(inboundMsg, ownedByDecisionOnly), false)

  // Direct subject_id match works even when records do not include the draft row.
  assert.equal(isOwnedDraftAnchor("cm_draft_1", [], ownedBySubject), true)
  // Decision-only match (no subject_id on the open decision) still recognizes the filtered draft record.
  assert.equal(isOwnedDraftAnchor("cm_draft_nosub", [inboundMsg, draftWithDecision], ownedByDecisionOnly), true)
  assert.equal(isOwnedDraftAnchor("cm_sent", [sentWithDecision], ownedByDecisionOnly), false)
  assert.equal(isOwnedDraftAnchor("cm_other", [draftWithDecision], ownedByDecisionOnly), false)
})

test("activeFocusFallback ignores stale server or client fallback from a previous anchor", () => {
  assert.equal(activeFocusFallback("cm_missing", "cm_missing", "missing", null), "missing")
  assert.equal(activeFocusFallback("cm_purged", "cm_purged", "purged", null), "purged")
  // Same-space transition from `?m=cm_missing` to `?m=cm_target` while previous data is still mounted:
  assert.equal(activeFocusFallback("cm_target", "cm_missing", "missing", null), null)
  // Clearing `?m=` back to latest while previous data is still mounted:
  assert.equal(activeFocusFallback(undefined, "cm_missing", "missing", null), null)
  // Client-side unresolved fallback also only applies to the exact active focus id:
  assert.equal(activeFocusFallback("cm_purged_inline", "cm_purged_inline", null, { focus: "cm_purged_inline", reason: "purged" }), "purged")
  assert.equal(activeFocusFallback("cm_target", "cm_purged_inline", null, { focus: "cm_purged_inline", reason: "purged" }), null)
})
