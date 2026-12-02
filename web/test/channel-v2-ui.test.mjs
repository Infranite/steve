import assert from "node:assert/strict"
import test from "node:test"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import ts from "typescript"
import React from "react"
import * as jsxRuntime from "react/jsx-runtime"
import { renderToStaticMarkup } from "react-dom/server"

function loadTs(relPath, mocks) {
  const source = readFileSync(new URL(relPath, import.meta.url), "utf8")
  const code = ts.transpileModule(source, {
    fileName: relPath,
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2023,
      jsx: ts.JsxEmit.ReactJSX,
    },
  }).outputText
  const mod = { exports: {} }
  const req = (spec) => {
    if (spec in mocks) return mocks[spec]
    throw new Error(`Unexpected import in test harness: ${spec}`)
  }
  runInNewContext(code, { module: mod, exports: mod.exports, require: req, console, URL, encodeURIComponent })
  return mod.exports
}

const chatProgressMod = loadTs("../src/thread/chat-progress.ts", {})
const liveStateMod = loadTs("../src/channels/live-state.ts", {
  "@/thread/chat-progress": chatProgressMod,
})
const cardLinkMod = loadTs("../src/channels/card-link.ts", {})

const iconStub = (name) => () => React.createElement("span", { "data-icon": name })

const contentBlocksMod = loadTs("../src/channels/content-blocks.tsx", {
  react: React,
  "react/jsx-runtime": jsxRuntime,
  "lucide-react": {
    ExternalLinkIcon: iconStub("ext"),
    FileIcon: iconStub("file"),
    ForwardIcon: iconStub("forward"),
    ImageIcon: iconStub("image"),
    Share2Icon: iconStub("share"),
  },
  "@/channels/card-link": cardLinkMod,
  "@/i18n": { useT: () => (k, p) => (p ? `${k}:${JSON.stringify(p)}` : k) },
  "@/ui": {
    Disclosure: ({ label, children }) =>
      React.createElement("div", { "data-disclosure": label }, children),
  },
})

const messageBodyMod = loadTs("../src/channels/message-body.tsx", {
  react: React,
  "react/jsx-runtime": jsxRuntime,
  "lucide-react": {
    ChartNoAxesColumnIcon: iconStub("chart"),
    ExternalLinkIcon: iconStub("ext"),
    ImageIcon: iconStub("image"),
    SquarePenIcon: iconStub("pen"),
  },
  "@/channels/card-link": cardLinkMod,
  "@/channels/content-blocks": contentBlocksMod,
  "@/channels/attachment-placeholder": {
    isAttachmentPlaceholder: () => false,
    isRenderedMedia: () => false,
  },
  "@/channels/message-resource": {
    MessageResource: () => null,
    downloadChannelResource: () => {},
    readChannelImageUrl: async () => null,
  },
  "@/channels/open-in-app": { providerAppName: () => "Feishu" },
  "@/channels/rich-text": { formatRichText: (s) => s, isRichText: () => false },
  "@/components/image-viewer": { ImageViewer: () => null },
  "@/i18n": { useT: () => (k) => k },
  "@/ui": { Disclosure: ({ children }) => React.createElement("div", null, children) },
})

const { isChannelLiveSpace, routeSpaceLiveEvent, EMPTY_SPACE_LIVE } = liveStateMod
const { ContentBlocks } = contentBlocksMod
const { ChannelMessageBody } = messageBodyMod

test("space live event router isolates channel spaces from main chat and from each other", () => {
  assert.equal(isChannelLiveSpace(undefined), false)
  assert.equal(isChannelLiveSpace("steve"), false)
  assert.equal(isChannelLiveSpace("main"), false)
  assert.equal(isChannelLiveSpace("chan:"), false)
  assert.equal(isChannelLiveSpace("chan:spc_1"), true)

  let map = new Map()

  // Main chat event never touches channel spaces
  const mainRes = routeSpaceLiveEvent(
    map,
    { type: "steve.thinking", ws: "ws_1", on: true, phase: "research" },
    1000,
  )
  assert.equal(mainRes.target, "main")
  assert.equal(mainRes.next.size, 0)

  // Space 1 thinking + tool + draft stay scoped strictly to chan:spc_1
  let res = routeSpaceLiveEvent(
    map,
    { type: "steve.thinking", ws: "ws_1", space: "chan:spc_1", on: true, phase: "research", started_at: 1000, at: 1000 },
    1000,
  )
  assert.equal(res.target, "chan:spc_1")
  map = res.next
  assert.equal(map.get("chan:spc_1")?.thinking, true)
  assert.equal(map.get("chan:spc_2"), undefined)

  res = routeSpaceLiveEvent(
    map,
    {
      type: "steve.tool",
      ws: "ws_1",
      space: "chan:spc_1",
      mid: "m_1",
      run: "r_1",
      call: 1,
      name: "Read",
      brief: "Inspect log",
      kind: "read",
      ok: true,
      running: true,
      started_at: 1000,
      at: 1100,
    },
    1100,
  )
  map = res.next
  assert.equal(map.get("chan:spc_1")?.live?.now?.name, "Read")

  res = routeSpaceLiveEvent(
    map,
    { type: "steve.draft", ws: "ws_1", space: "chan:spc_1", mid: "m_1", thought: "Analyzing", text: "Answer draft" },
    1200,
  )
  map = res.next
  assert.equal(map.get("chan:spc_1")?.draft?.text, "Answer draft")
  assert.equal(map.get("chan:spc_2"), undefined)
  assert.equal(EMPTY_SPACE_LIVE.thinking, false)
})

test("ContentBlocks renders all channel.v2 block kinds and blocks unsafe javascript/credential links", () => {
  const content = {
    blocks: [
      { type: "heading", level: 2, inlines: [{ type: "text", text: "Deploy Summary" }] },
      {
        type: "paragraph",
        inlines: [
          { type: "styled", flags: { bold: true, italic: false, strike: false, underline: false, code: false, spoiler: false }, children: [{ type: "text", text: "Hello " }] },
          { type: "mention", target: { kind: "user", principal: { id: "u_1", kind: "human", display_name: "Alice", is_external: false, cross_app_keys: [] }, is_self: true } },
          { type: "emoji", emoji: { kind: "unicode", glyph: "🚀" } },
          { type: "link", url: "https://example.com/docs", label: [{ type: "text", text: "Safe Docs" }] },
          { type: "link", url: "javascript:alert(1)", label: [{ type: "text", text: "Bad Link" }] },
          { type: "line_break" },
        ],
      },
      { type: "list", ordered: true, start: 1, items: [[{ type: "paragraph", inlines: [{ type: "text", text: "Step one" }] }]] },
      { type: "block_quote", blocks: [{ type: "paragraph", inlines: [{ type: "text", text: "Quoted text" }] }] },
      { type: "code_block", language: "rust", code: "fn main() {}" },
      { type: "divider" },
      { type: "attachment", attachment: { asset_id: "a.1", kind: "file", downloadable: true, name: "report.pdf", is_voice_note: false } },
      {
        type: "card",
        card: {
          header: { title: "Build Card", subtitle: "CI", tone: "success" },
          fields: [{ label: "Status", value: "Passed", short: true }],
          actions: [
            { kind: "link", label: "Open Build", url: "https://ci.example/1" },
            { kind: "link", label: "Evil Action", url: "https://user:pass@evil.example/steal" },
          ],
        },
      },
      {
        type: "forwarded_bundle",
        bundle: {
          title: "Chat History",
          item_count: 1,
          items: [{ sender: { id: "u_2", kind: "human", display_name: "Bob", is_external: false, cross_app_keys: [] }, created_at: 1, content: { blocks: [], plain_fallback: "Inner note", provenance: { fidelity: { kind: "full" } } } }],
        },
      },
      { type: "shared_object", object: { kind: "document", title: "Spec Doc", summary: "v2", url: "https://docs.example/spec" } },
      { type: "footer", inlines: [{ type: "text", text: "Footer text" }] },
      { type: "unsupported", unsupported: { platform_type: "hongbao", category: "financial", title: "Red Packet" } },
    ],
    plain_fallback: "Deploy Summary",
    provenance: { fidelity: { kind: "full" } },
  }

  const html = renderToStaticMarkup(React.createElement(ContentBlocks, { content, app: "Feishu" }))
  assert.match(html, /data-v2-content/)
  assert.match(html, /Deploy Summary/)
  assert.match(html, /@Alice/)
  assert.match(html, /🚀/)
  assert.match(html, /href="https:\/\/example\.com\/docs"/)
  assert.doesNotMatch(html, /javascript:alert/)
  assert.match(html, /Bad Link/)
  assert.match(html, /fn main\(\) \{\}/)
  assert.match(html, /report\.pdf/)
  assert.match(html, /Build Card/)
  assert.match(html, /href="https:\/\/ci\.example\/1"/)
  assert.doesNotMatch(html, /user:pass@evil/)
  assert.match(html, /Chat History/)
  assert.match(html, /Spec Doc/)
  assert.match(html, /Footer text/)
  assert.match(html, /Red Packet/)
})

test("ChannelMessageBody handles system_notice, edited_at, deleted_at, and legacy fallback", () => {
  const sysHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: { id: "cm_1", text: "Alice joined", status: "received", purged: null, kind: "system_notice" },
    }),
  )
  assert.match(sysHtml, /data-message-system-notice/)
  assert.match(sysHtml, /Alice joined/)

  const editedHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: { id: "cm_2", text: "Updated text", status: "received", purged: null, edited_at: 123456 },
    }),
  )
  assert.match(editedHtml, /data-message-edited/)
  assert.match(editedHtml, /Updated text/)

  const deletedHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: { id: "cm_3", text: "Gone", status: "received", purged: null, deleted_at: 123456 },
    }),
  )
  assert.match(deletedHtml, /data-message-recalled/)
  assert.doesNotMatch(deletedHtml, /Gone/)
})
