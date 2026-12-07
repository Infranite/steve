import assert from "node:assert/strict"
import { test } from "node:test"
import { INBOX_FOCUS_PARAM, inboxDecisionHref, parseInboxFocus } from "../src/inbox-link.ts"
import { navItemOf } from "../src/nav.ts"

test("inboxDecisionHref builds canonical encoded hash deep links", () => {
  assert.equal(INBOX_FOCUS_PARAM, "focus")
  assert.equal(inboxDecisionHref("dc_123"), "#/inbox?focus=dc_123")
  assert.equal(inboxDecisionHref("dc:a/b?c"), "#/inbox?focus=dc%3Aa%2Fb%3Fc")
  assert.equal(inboxDecisionHref("  dc_trim  "), "#/inbox?focus=dc_trim")
  assert.equal(inboxDecisionHref("   "), "#/inbox")
  assert.equal(inboxDecisionHref(""), "#/inbox")
})

test("parseInboxFocus extracts trimmed decision ids from inbox query strings", () => {
  assert.equal(parseInboxFocus("focus=dc_123"), "dc_123")
  assert.equal(parseInboxFocus("?tab=pending&focus=dc%3A1"), "dc:1")
  assert.equal(parseInboxFocus(""), null)
  assert.equal(parseInboxFocus(undefined), null)
  assert.equal(parseInboxFocus("focus=   "), null)
  assert.equal(navItemOf("#/inbox?focus=dc_123"), "inbox")
})
