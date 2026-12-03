import assert from "node:assert/strict"
import test from "node:test"
import {
  conversationMessageHref,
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
