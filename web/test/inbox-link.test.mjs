import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import ts from "typescript"
import {
  FOCUS_HIGHLIGHT_DURATION_MS,
  FOCUSED_CARD_RING_CLS,
  INBOX_FOCUS_PARAM,
  inboxDecisionHref,
  parseInboxFocus,
} from "../src/inbox-link.ts"
import { navItemOf } from "../src/nav.ts"
import { buildChatTodoRows } from "../src/thread/chat-todos-model.ts"
import { decisionView } from "./fixtures/wire-views.ts"

test("inboxDecisionHref builds canonical encoded hash deep links", () => {
  assert.equal(INBOX_FOCUS_PARAM, "focus")
  assert.ok(FOCUSED_CARD_RING_CLS.includes("ring-2"))
  assert.ok(FOCUS_HIGHLIGHT_DURATION_MS > 0)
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

test("buildChatTodoRows deep-links standalone decisions to #/inbox?focus=<id>", () => {
  const built = buildChatTodoRows({
    decisions: [
      decisionView({
        id: "dc_solo",
        kind: "ask",
        subject_type: "chan_message",
        question: { kind: "raw", text: "Need decision" },
        created: 1000,
      }),
    ],
    items: [],
    sessions: [],
    todos: [],
    projects: [],
    bots: [],
    now: 1_700_000_000_000,
  })
  assert.equal(built.decide.length, 1)
  assert.equal(built.decide[0].href, "#/inbox?focus=dc_solo")
})

test("visibleAttentionTargets handles #/inbox?focus= routes", () => {
  const exports = {}
  const source = ts.transpileModule(
    readFileSync(new URL("../src/native-attention-visible.ts", import.meta.url), "utf8"),
    { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } },
  ).outputText
  const fakeEl = {
    dataset: { decisionId: "dc_123" },
    parentElement: null,
    getBoundingClientRect: () => ({ top: 20, bottom: 120, left: 20, right: 320, width: 300, height: 100 }),
  }
  runInNewContext(source, {
    exports,
    window: { innerWidth: 1200, innerHeight: 900 },
    document: {
      querySelectorAll: (sel) => (sel === "[data-decision-id]" ? [fakeEl] : []),
      addEventListener: () => {},
      removeEventListener: () => {},
    },
    getComputedStyle: () => ({ display: "block", visibility: "visible", opacity: "1", overflowX: "visible", overflowY: "visible" }),
    MutationObserver: class { observe() {} disconnect() {} },
    setTimeout,
    clearTimeout,
  })
  assert.deepEqual(
    JSON.parse(JSON.stringify(exports.visibleAttentionTargets("#/inbox?focus=dc_123"))),
    [{ destination: "pending", entityID: "dc_123" }],
  )
})
