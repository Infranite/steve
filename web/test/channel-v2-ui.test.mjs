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

const channelRecordMod = loadTs("../src/thread/channel-record.ts", {
  "../i18n/index.ts": { t: (k, p) => (p ? `${k}:${JSON.stringify(p)}` : k) },
})

const contentBlocksMod = loadTs("../src/channels/content-blocks.tsx", {
  react: React,
  "react/jsx-runtime": jsxRuntime,
  "lucide-react": {
    ChevronDownIcon: iconStub("chevron-down"),
    ExternalLinkIcon: iconStub("ext"),
    FileIcon: iconStub("file"),
    ForwardIcon: iconStub("forward"),
    ImageIcon: iconStub("image"),
    Share2Icon: iconStub("share"),
  },
  "@/channels/card-link": cardLinkMod,
  "@/thread/channel-record": channelRecordMod,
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
    isRenderedMedia: (a) => !!a && (a.type === "image" || a.type === "file"),
  },
  "@/channels/message-resource": {
    MessageResource: ({ url, name, image, unavailable }) =>
      React.createElement("div", {
        "data-message-resource": image ? "image" : "file",
        "data-res-url": url ?? "",
        "data-res-unavailable": unavailable ?? "",
      }, name),
    downloadChannelResource: () => {},
    readChannelImageUrl: async () => null,
  },
  "@/channels/open-in-app": {
    providerAppName: (provider) => {
      if (!provider) return ""
      if (provider === "feishu") return "Feishu"
      return provider
    },
  },
  "@/channels/rich-text": { formatRichText: (s) => s, isRichText: () => false },
  "@/components/image-viewer": { ImageViewer: () => null },
  "@/thread/channel-record": channelRecordMod,
  "@/i18n": { useT: () => (k, p) => (p ? `${k}:${JSON.stringify(p)}` : k) },
  "@/ui": { Disclosure: ({ children }) => React.createElement("div", null, children) },
})

const { isChannelLiveSpace, routeSpaceLiveEvent, EMPTY_SPACE_LIVE } = liveStateMod
const { ContentBlocks, emojiLabel } = contentBlocksMod
const { ChannelMessageBody, isStandaloneCardMessage } = messageBodyMod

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

test("ReactionPills renders structured EmojiRef and strips custom: prefix without exposing storage keys (B2)", () => {
  const html = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_rx",
        text: "Shipped!",
        status: "sent",
        purged: null,
        reactions: [
          {
            actor: { name: "Alice", party_id: "p_a" },
            emoji: "custom:THUMBSUP",
            emoji_ref: { kind: "custom", key: "THUMBSUP", shortcode: "thumbsup" },
            origin: "manual",
            at: 100,
          },
          {
            actor: { name: "Bob", party_id: "p_b" },
            emoji: "custom:THUMBSUP",
            emoji_ref: { kind: "custom", key: "THUMBSUP", shortcode: "thumbsup" },
            origin: "manual",
            at: 101,
          },
          {
            actor: { name: "Carol", party_id: "p_c" },
            emoji: "🎉",
            emoji_ref: { kind: "unicode", glyph: "🎉" },
            origin: "manual",
            at: 102,
          },
          {
            actor: { name: "Dave", party_id: "p_d" },
            emoji: "custom:WAVE",
            origin: "manual",
            at: 103,
          },
        ],
      },
    }),
  )
  assert.match(html, /data-message-reactions/)
  assert.match(html, /data-reaction-label=":thumbsup:"/)
  assert.match(html, />2</)
  assert.match(html, /data-reaction-label="🎉"/)
  assert.match(html, /data-reaction-label=":WAVE:"/)
  assert.doesNotMatch(html, /custom:THUMBSUP/)
  assert.doesNotMatch(html, /custom:WAVE/)
})

test("ChannelMessageBody renders v2 attachments once inline in document order with proxy URLs (B3)", () => {
  const html = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_att",
        text: "Look at these",
        status: "received",
        purged: null,
        content_v2: {
          blocks: [
            { type: "paragraph", inlines: [{ type: "text", text: "First image:" }] },
            {
              type: "attachment",
              attachment: { asset_id: "a.1", kind: "image", downloadable: true, name: "arch.png", is_voice_note: false, caption: "Architecture" },
            },
            { type: "paragraph", inlines: [{ type: "text", text: "Voice note:" }] },
            {
              type: "attachment",
              attachment: { asset_id: "a.2", kind: "audio", downloadable: true, name: "note.ogg", is_voice_note: true, transcript: "Deploy at 3pm" },
            },
            {
              type: "attachment",
              attachment: { asset_id: "a.3", kind: "sticker", downloadable: false, name: "pack.webp", is_voice_note: false },
            },
          ],
          plain_fallback: "Look at these",
          provenance: { fidelity: { kind: "full" } },
        },
        attachments: [
          { type: "image", name: "arch.png", url: "/api/chan-messages/cm_att/resources/0" },
          { type: "file", kind: "audio", name: "note.ogg", url: "/api/chan-messages/cm_att/resources/1" },
          { type: "file", kind: "sticker", name: "pack.webp", unavailable: "sticker" },
        ],
      },
    }),
  )
  // Exactly 3 MessageResource nodes (zero duplicate bottom attachments, zero static AttachmentCard placeholders).
  assert.equal((html.match(/data-message-resource=/g) ?? []).length, 3)
  assert.equal((html.match(/data-v2-attachment=/g) ?? []).length, 0)
  assert.match(html, /data-res-url="\/api\/chan-messages\/cm_att\/resources\/0"/)
  assert.match(html, /data-res-url="\/api\/chan-messages\/cm_att\/resources\/1"/)
  assert.match(html, /data-res-unavailable="channels:unavailable\.sticker:/)
  assert.match(html, /Architecture/)
  assert.match(html, /Deploy at 3pm/)
  // Document order preserved: First image -> arch.png -> Voice note -> note.ogg
  assert.ok(html.indexOf("First image:") < html.indexOf("arch.png"))
  assert.ok(html.indexOf("arch.png") < html.indexOf("Voice note:"))
  assert.ok(html.indexOf("Voice note:") < html.indexOf("note.ogg"))
})

test("ChannelMessageBody uses generic sourceApp fallback and prioritizes content_v2 over legacy card (S4)", () => {
  const html = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_s4",
        text: "Build Card",
        status: "received",
        purged: null,
        content_v2: {
          blocks: [
            {
              type: "card",
              card: {
                header: { title: "V2 Build Card", tone: "info" },
                actions: [{ kind: "link", label: "Open Build", url: "https://ci.example/1" }],
              },
            },
            {
              type: "unsupported",
              unsupported: { platform_type: "encrypted", category: "encrypted", title: "Encrypted message" },
            },
          ],
          plain_fallback: "V2 Build Card",
          provenance: { fidelity: { kind: "full" } },
        },
        attachments: [
          {
            type: "card",
            title: "Legacy Card Should Not Win",
            blocks: [{ t: "buttons", items: [{ text: "Open Build", url: "https://ci.example/1", disabled: false, callback: false }] }],
          },
        ],
      },
    }),
  )
  assert.match(html, /data-v2-card/)
  assert.match(html, /V2 Build Card/)
  assert.doesNotMatch(html, /data-message-card/)
  assert.doesNotMatch(html, /Legacy Card Should Not Win/)
  assert.match(html, /channels:word\.sourceApp/)
  assert.doesNotMatch(html, /channels:word\.feishu/)

  const untitledSysNotice = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_sys_unsup",
        text: "[feishu_system_99] Feishu system notice (type 99)",
        status: "received",
        purged: null,
        kind: "system_notice",
        content_v2: {
          blocks: [
            {
              type: "unsupported",
              unsupported: {
                platform_type: "feishu_system_99",
                category: "system",
                summary: "Feishu system notice (type 99)",
              },
            },
          ],
          plain_fallback: "[feishu_system_99] Feishu system notice (type 99)",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      },
    }),
  )
  assert.match(untitledSysNotice, /data-message-system-notice/)
  assert.match(untitledSysNotice, /channels:body\.unsupportedCategory\.system/)
  assert.doesNotMatch(untitledSysNotice, /Feishu system notice/)
  assert.doesNotMatch(untitledSysNotice, /data-v2-unsupported/)

  const legacySysMsg = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_msg_sys_unsup",
        text: "[system] Feishu system message",
        status: "received",
        purged: null,
        kind: "message",
        content_v2: {
          blocks: [
            {
              type: "unsupported",
              unsupported: {
                platform_type: "system",
                category: "system",
                summary: "Feishu system message",
              },
            },
          ],
          plain_fallback: "[system] Feishu system message",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      },
    }),
  )
  assert.match(legacySysMsg, /data-message-system-notice/)
  assert.match(legacySysMsg, /channels:body\.unsupportedCategory\.system/)
  assert.doesNotMatch(legacySysMsg, /Feishu system message/)
  assert.doesNotMatch(legacySysMsg, /data-v2-unsupported/)

  const titledSysMsg = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_msg_sys_titled",
        text: "[system] Group Rule",
        status: "received",
        purged: null,
        kind: "message",
        content_v2: {
          blocks: [
            {
              type: "unsupported",
              unsupported: {
                platform_type: "system",
                category: "system",
                title: "Group Rule",
                summary: "Updated group rules",
              },
            },
          ],
          plain_fallback: "[system] Group Rule",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      },
    }),
  )
  assert.match(titledSysMsg, /data-v2-unsupported="system"/)
  assert.match(titledSysMsg, /Group Rule/)
  assert.doesNotMatch(titledSysMsg, /data-message-system-notice/)

  const finMsg = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_msg_fin",
        text: "[hongbao]",
        status: "received",
        purged: null,
        kind: "message",
        content_v2: {
          blocks: [{ type: "unsupported", unsupported: { platform_type: "hongbao", category: "financial" } }],
          plain_fallback: "[hongbao]",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      },
    }),
  )
  assert.match(finMsg, /data-v2-unsupported="hongbao"/)
  assert.doesNotMatch(finMsg, /data-message-system-notice/)

  const recalledLegacySys = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_msg_sys_recalled",
        text: "[system] Feishu system message",
        status: "recalled",
        purged: null,
        kind: "message",
        content_v2: {
          blocks: [{ type: "unsupported", unsupported: { platform_type: "system", category: "system" } }],
          plain_fallback: "[system] Feishu system message",
          provenance: { fidelity: { kind: "summary_only" } },
        },
      },
    }),
  )
  assert.match(recalledLegacySys, /data-message-recalled/)
  assert.doesNotMatch(recalledLegacySys, /data-message-system-notice/)
})

test("ReactionPills counts unnamed reactors separately and deduplicates duplicate entries per actor", () => {
  const html = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_rx_unnamed",
        text: "Ack",
        status: "received",
        purged: null,
        reactions: [
          {
            actor: { name: "Alice", party_id: "p_a", account_id: "acc_a" },
            emoji: "👌",
            emoji_ref: { kind: "unicode", glyph: "👌" },
            origin: "manual",
            at: 100,
          },
          {
            actor: { name: "", party_id: null, account_id: "acc_b" },
            emoji: "👌",
            emoji_ref: { kind: "unicode", glyph: "👌" },
            origin: "unknown",
            at: 101,
          },
          {
            actor: { name: "", party_id: null, account_id: "acc_b" },
            emoji: "👌",
            emoji_ref: { kind: "unicode", glyph: "👌" },
            origin: "unknown",
            at: 102,
          },
        ],
      },
    }),
  )
  assert.match(html, /data-reaction-label="👌"/)
  assert.match(html, />2</)
  assert.doesNotMatch(html, />3</)
})

test("isStandaloneCardMessage detects single-card messages across v2 and legacy shapes", () => {
  const v2Card = {
    type: "card",
    card: { header: { title: "Alert", tone: "danger" }, body: [] },
  }
  assert.equal(
    isStandaloneCardMessage({
      text: "Alert",
      status: "received",
      purged: null,
      content_v2: { blocks: [v2Card], plain_fallback: "Alert", provenance: { fidelity: { kind: "full" } } },
    }),
    true,
  )
  // Standalone v2 card whose inline image is bound to a rendered media attachment + synthetic legacy card entry.
  assert.equal(
    isStandaloneCardMessage({
      text: "Alert",
      status: "received",
      purged: null,
      content_v2: {
        blocks: [
          {
            type: "card",
            card: {
              header: { title: "Chart Alert", tone: "info" },
              body: [
                {
                  type: "attachment",
                  attachment: { asset_id: "img_1", kind: "image", downloadable: true, is_voice_note: false },
                },
              ],
            },
          },
        ],
        plain_fallback: "Chart Alert",
        provenance: { fidelity: { kind: "full" } },
      },
      attachments: [
        { type: "image", name: "chart.png", url: "/api/chan-messages/m1/resources/0" },
        { type: "card", actions: [] },
      ],
    }),
    true,
  )
  // Extra unbound media renders outside the card -> must keep outer bubble frame.
  assert.equal(
    isStandaloneCardMessage({
      text: "Alert",
      status: "received",
      purged: null,
      content_v2: { blocks: [v2Card], plain_fallback: "Alert", provenance: { fidelity: { kind: "full" } } },
      attachments: [{ type: "image", name: "extra.png", url: "/api/chan-messages/m2/resources/0" }],
    }),
    false,
  )
  // Multi-block content_v2 is not a standalone card.
  assert.equal(
    isStandaloneCardMessage({
      text: "Alert",
      status: "received",
      purged: null,
      content_v2: {
        blocks: [v2Card, { type: "paragraph", inlines: [{ type: "text", text: "Trailing note" }] }],
        plain_fallback: "Alert",
        provenance: { fidelity: { kind: "full" } },
      },
    }),
    false,
  )
  // Recalled, purged, or system notice are never standalone card frames.
  assert.equal(
    isStandaloneCardMessage({
      text: "Alert",
      status: "recalled",
      purged: null,
      content_v2: { blocks: [v2Card], plain_fallback: "Alert", provenance: { fidelity: { kind: "full" } } },
    }),
    false,
  )
  assert.equal(
    isStandaloneCardMessage({
      text: null,
      status: "received",
      purged: 1000,
      content_v2: { blocks: [v2Card], plain_fallback: "Alert", provenance: { fidelity: { kind: "full" } } },
    }),
    false,
  )
  assert.equal(
    isStandaloneCardMessage({
      text: "Alert",
      status: "received",
      purged: null,
      kind: "system_notice",
      content_v2: { blocks: [v2Card], plain_fallback: "Alert", provenance: { fidelity: { kind: "full" } } },
    }),
    false,
  )
  // Legacy card without extra rendered media vs with rendered media vs plain text.
  assert.equal(
    isStandaloneCardMessage({
      text: "Legacy Card",
      status: "received",
      purged: null,
      attachments: [{ type: "card", title: "Legacy" }],
    }),
    true,
  )
  assert.equal(
    isStandaloneCardMessage({
      text: "Legacy Card",
      status: "received",
      purged: null,
      attachments: [
        { type: "card", title: "Legacy" },
        { type: "file", kind: "file", name: "doc.pdf" },
      ],
    }),
    false,
  )
  assert.equal(
    isStandaloneCardMessage({
      text: "Plain message",
      status: "received",
      purged: null,
    }),
    false,
  )
})

test("SemanticCardView renders structured tones, fields, actions, footer, and clean SummaryOnly state", () => {
  const richHtml = renderToStaticMarkup(
    React.createElement(ContentBlocks, {
      app: "Feishu",
      content: {
        blocks: [
          {
            type: "card",
            card: {
              header: { title: "Prod Alert", subtitle: "us-east-1 · P1", tone: "danger" },
              body: [
                {
                  type: "paragraph",
                  inlines: [
                    { type: "text", text: "Owner: " },
                    {
                      type: "mention",
                      target: {
                        kind: "user",
                        principal: { id: "u_1", kind: "human", display_name: "Alice", is_external: false, cross_app_keys: [] },
                        is_self: false,
                      },
                    },
                  ],
                },
                { type: "divider" },
                { type: "list", ordered: false, start: 1, items: [[{ type: "paragraph", inlines: [{ type: "text", text: "Latency > 2s" }] }]] },
                { type: "block_quote", blocks: [{ type: "paragraph", inlines: [{ type: "text", text: "Auto failover active" }] }] },
                { type: "code_block", language: "bash", code: "kubectl get pods" },
              ],
              fields: [
                { label: "Service", value: "api-gw", short: true },
                { label: "Region", value: "us-east-1", short: false },
              ],
              actions: [
                { kind: "link", label: "Runbook", url: "https://ops.example.invalid/rb" },
                { kind: "button", action_id: "ack", label: "Acknowledge", style: "primary", disabled: false },
                { kind: "button", action_id: "mute", label: "Mute", style: "danger", disabled: true },
                { kind: "select", action_id: "pick", placeholder: "Assign to", options: [{ value: "a", label: "Alice" }] },
              ],
              footer: [{ type: "text", text: "Updated 22:40" }],
            },
          },
        ],
        plain_fallback: "Prod Alert",
        provenance: { fidelity: { kind: "full" } },
      },
    }),
  )
  assert.match(richHtml, /data-v2-card-tone="danger"/)
  assert.match(richHtml, /Prod Alert/)
  assert.match(richHtml, /us-east-1 · P1/)
  assert.match(richHtml, /@Alice/)
  assert.match(richHtml, /<hr/)
  assert.match(richHtml, /kubectl get pods/)
  assert.match(richHtml, /data-v2-card-fields/)
  assert.match(richHtml, /border-b border-border\/60 pb-3/)
  assert.ok(richHtml.indexOf("data-v2-card-fields") < richHtml.indexOf("Owner:"), "fields must render before card body")
  assert.match(richHtml, /sm:col-span-2/)
  assert.match(richHtml, /data-v2-action-style="primary"/)
  assert.match(richHtml, /data-v2-action-style="danger"/)
  assert.match(richHtml, /data-icon="chevron-down"/)
  assert.match(richHtml, /data-v2-card-footer/)
  assert.match(richHtml, /Updated 22:40/)
  assert.doesNotMatch(richHtml, /data-v2-card-summary-only/)

  const summaryHtml = renderToStaticMarkup(
    React.createElement(ContentBlocks, {
      app: "Feishu",
      content: {
        blocks: [{ type: "card", card: { header: { title: "SpaceX 告警事件降级提醒", tone: "neutral" } } }],
        plain_fallback: "SpaceX 告警事件降级提醒",
        provenance: { fidelity: { kind: "summary_only" }, native_url: "https://applink.example.invalid/msg/1" },
      },
    }),
  )
  assert.match(summaryHtml, /SpaceX 告警事件降级提醒/)
  assert.match(summaryHtml, /data-v2-card-summary-only/)
  assert.match(summaryHtml, /channels:card\.noContent/)
  assert.match(summaryHtml, /href="https:\/\/applink\.example\.invalid\/msg\/1"/)
  assert.doesNotMatch(summaryHtml, /请升级/)

  const headerOnlyFullHtml = renderToStaticMarkup(
    React.createElement(ContentBlocks, {
      app: "Feishu",
      content: {
        blocks: [{ type: "card", card: { header: { title: "Compact Header Card", tone: "info" } } }],
        plain_fallback: "Compact Header Card",
        provenance: { fidelity: { kind: "full" } },
      },
    }),
  )
  assert.match(headerOnlyFullHtml, /Compact Header Card/)
  assert.doesNotMatch(headerOnlyFullHtml, /data-v2-card-summary-only/)
})

test("ImRow uses single card frame without outer bubble chrome for standalone cards", () => {
  const imSrc = readFileSync(new URL("../src/channels/im.tsx", import.meta.url), "utf8")
  assert.match(imSrc, /isStandaloneCardMessage\(r\)/)
  assert.match(imSrc, /data-im-card-frame/)
  assert.match(imSrc, /cardFrame\s*\?\s*"w-full max-w-\[520px\]"\s*:\s*cn\("rounded-2xl px-3\.5 py-2"/)
})

test("ReactionPills displays actor names visibly and summarizes overflow and unnamed reactors", () => {
  const mk = (id, name, emoji = "👍") => ({
    actor: { name, party_id: `p_${id}`, account_id: `acc_${id}` },
    emoji,
    emoji_ref: { kind: "unicode", glyph: emoji },
    origin: "manual",
    at: 100,
  })

  // 1 named -> name visible, no >1< count
  const oneHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: { id: "rx_1", text: "One", status: "received", purged: null, reactions: [mk("a", "Alice")] },
    }),
  )
  assert.match(oneHtml, /data-reaction-actors[^>]*>Alice</)
  assert.doesNotMatch(oneHtml, />1</)

  // 3 named -> all 3 visible + count 3
  const threeHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "rx_3",
        text: "Three",
        status: "received",
        purged: null,
        reactions: [mk("a", "Alice"), mk("b", "Bob"), mk("c", "Carol")],
      },
    }),
  )
  assert.match(threeHtml, /data-reaction-actors[^>]*>Alicechannels:reactions\.nameSeparatorBobchannels:reactions\.nameSeparatorCarol</)
  assert.match(threeHtml, />3</)

  // 5 named -> capped to 3 visible + andMore count 2 + full title + total count 5
  const fiveHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "rx_5",
        text: "Five",
        status: "received",
        purged: null,
        reactions: [mk("a", "Alice"), mk("b", "Bob"), mk("c", "Carol"), mk("d", "Dave"), mk("e", "Eve")],
      },
    }),
  )
  assert.match(fiveHtml, /title="Alice, Bob, Carol, Dave, Eve"/)
  assert.match(fiveHtml, /channels:reactions\.andMore:\{&quot;names&quot;:&quot;Alicechannels:reactions\.nameSeparatorBobchannels:reactions\.nameSeparatorCarol&quot;,&quot;count&quot;:2\}/)
  assert.match(fiveHtml, />5</)

  // 2 named + 2 unnamed -> 2 named + andMore count 2 + total count 4
  const mixedHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "rx_mix",
        text: "Mix",
        status: "received",
        purged: null,
        reactions: [mk("a", "Alice"), mk("b", "Bob"), mk("u1", ""), mk("u2", "")],
      },
    }),
  )
  assert.match(mixedHtml, /channels:reactions\.andMore:\{&quot;names&quot;:&quot;Alicechannels:reactions\.nameSeparatorBob&quot;,&quot;count&quot;:2\}/)
  assert.match(mixedHtml, />4</)

  // All unnamed -> no data-reaction-actors, count preserved
  const unnamedHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: { id: "rx_none", text: "None", status: "received", purged: null, reactions: [mk("u1", ""), mk("u2", "")] },
    }),
  )
  assert.doesNotMatch(unnamedHtml, /data-reaction-actors/)
  assert.match(unnamedHtml, />2</)
})

test("Inline card links wrap naturally and heading/note/blockquote hierarchy stays distinct", () => {
  const { ContentBlocks } = contentBlocksMod
  const html = renderToStaticMarkup(
    React.createElement(ContentBlocks, {
      app: "Feishu",
      content: {
        blocks: [
          {
            type: "card",
            card: {
              header: { title: "Metric Alert", subtitle: "edge-cluster · P1", tone: "danger" },
              body: [
                { type: "heading", level: 1, inlines: [{ type: "text", text: "Overview" }] },
                { type: "heading", level: 3, inlines: [{ type: "text", text: "Metric Image" }] },
                { type: "heading", level: 4, inlines: [{ type: "text", text: "Collapsed Section" }] },
                {
                  type: "paragraph",
                  inlines: [
                    { type: "text", text: "Policy: " },
                    {
                      type: "link",
                      url: "https://ops.example.invalid/runbooks/1",
                      label: [{ type: "text", text: "[P1][RS] Long Alert Policy Link Label Spanning Lines" }],
                    },
                  ],
                },
                {
                  type: "block_quote",
                  blocks: [{ type: "paragraph", inlines: [{ type: "text", text: "Panel detail" }] }],
                },
                { type: "footer", inlines: [{ type: "text", text: "Inline note caption" }] },
              ],
            },
          },
        ],
        plain_fallback: "Metric Alert",
        provenance: { fidelity: { kind: "full" } },
      },
    }),
  )
  assert.match(html, /class="[^"]*\binline break-words\b/)
  assert.doesNotMatch(html, /href="https:\/\/ops\.example\.invalid\/runbooks\/1"[^>]*inline-flex/)
  assert.match(html, />\[P1\]\[RS\] Long Alert Policy Link Label Spanning Lines<\/a>/)
  assert.doesNotMatch(html, /\]\(https:\/\//)
  assert.match(html, /type-title/)
  assert.match(html, /type-callout/)
  assert.match(html, /bg-muted\/30/)
  assert.match(html, /data-v2-note/)
})

test("routeSpaceLiveEvent tracks steve.thinking mid/phase without bleeding into main and shell locales cover all phases", () => {
  const { zh, en } = (() => {
    const zhShell = loadTs("../src/i18n/locales/zh-CN/shell.ts", {}).default
    const enShell = loadTs("../src/i18n/locales/en/shell.ts", {}).default
    return { zh: zhShell, en: enShell }
  })()
  const phases = ["start", "route", "research", "answer", "supplement", "config", "item"]
  for (const k of phases) {
    assert.equal(typeof zh.chat.phase[k], "string", `zh-CN shell.chat.phase.${k} missing`)
    assert.ok(zh.chat.phase[k].length > 0, `zh-CN shell.chat.phase.${k} empty`)
    assert.equal(typeof en.chat.phase[k], "string", `en shell.chat.phase.${k} missing`)
    assert.ok(en.chat.phase[k].length > 0, `en shell.chat.phase.${k} empty`)
  }

  let map = new Map()
  const t0 = 1_700_000_000_000
  const r1 = routeSpaceLiveEvent(
    map,
    { type: "steve.thinking", on: true, ws: "default", space: "chan:sp1", mid: "m1", phase: "route", started_at: t0, at: t0 + 10 },
    t0 + 10,
  )
  assert.equal(r1.target, "chan:sp1")
  map = r1.next
  assert.equal(map.get("chan:sp1")?.thinking, true)
  assert.equal(map.get("chan:sp1")?.phase, "route")
  assert.equal(map.get("chan:sp1")?.thinkingStartedAt, t0)

  const r2 = routeSpaceLiveEvent(
    map,
    { type: "steve.thinking", on: true, ws: "default", space: "chan:sp1", mid: "m1", phase: "research", at: t0 + 50 },
    t0 + 50,
  )
  assert.equal(r2.next.get("chan:sp1")?.phase, "research")
  assert.equal(r2.next.get("chan:sp1")?.thinkingStartedAt, t0)

  const mainEv = routeSpaceLiveEvent(
    r2.next,
    { type: "steve.thinking", on: true, ws: "default", phase: "route", started_at: t0 + 99 },
    t0 + 99,
  )
  assert.equal(mainEv.target, "main")
  assert.equal(mainEv.next.get("chan:sp1")?.phase, "research")
})

test("emojiLabel wraps lowercase ASCII slugs and renders human-readable shortcodes without colons", () => {
  assert.equal(emojiLabel({ kind: "unicode", glyph: "🎉" }), "🎉")

  for (const [shortcode, expected] of [
    ["thumbsup", ":thumbsup:"],
    [":thumbsup:", ":thumbsup:"],
    ["party_parrot", ":party_parrot:"],
    ["custom-1", ":custom-1:"],
    ["jiayi", ":jiayi:"],
    ["a+b", ":a+b:"],
    ["18x", ":18x:"],
    ["+1", "+1"],
    [":+1:", "+1"],
    ["-1", "-1"],
    ["2022", "2022"],
    ["抠鼻", "抠鼻"],
    [":抠鼻:", "抠鼻"],
    ["打call", "打call"],
    ["稍等", "稍等"],
    ["LGTM", "LGTM"],
    ["GET", "GET"],
    ["OKR", "OKR"],
    ["good job", "good job"],
  ]) {
    assert.equal(emojiLabel({ kind: "custom", key: "KEY", shortcode }), expected, `shortcode=${shortcode}`)
  }

  assert.equal(emojiLabel({ kind: "custom", key: "JIAYI", shortcode: "" }), ":JIAYI:")
  assert.equal(emojiLabel({ kind: "custom", key: "NOSEPICK", shortcode: ":::" }), ":NOSEPICK:")
  assert.equal(emojiLabel({ kind: "custom", key: "SLAP", shortcode: "   " }), ":SLAP:")
})

test("ContentBlocks and ReactionPills omit colons on readable custom emoji labels while keeping slug colons", () => {
  const inlineHtml = renderToStaticMarkup(
    React.createElement(ContentBlocks, {
      app: "Feishu",
      content: {
        blocks: [
          {
            type: "paragraph",
            inlines: [
              { type: "emoji", emoji: { kind: "custom", key: "JIAYI", shortcode: "+1" } },
              { type: "text", text: " " },
              { type: "emoji", emoji: { kind: "custom", key: "NOSEPICK", shortcode: "抠鼻" } },
              { type: "text", text: " " },
              { type: "emoji", emoji: { kind: "custom", key: "RoarForYou", shortcode: "打call" } },
              { type: "text", text: " " },
              { type: "emoji", emoji: { kind: "custom", key: "THUMBSUP", shortcode: "thumbsup" } },
            ],
          },
        ],
        plain_fallback: "",
        provenance: { fidelity: { kind: "full" } },
      },
    }),
  )
  assert.match(inlineHtml, /<span data-v2-emoji[^>]*>\+1<\/span>/)
  assert.match(inlineHtml, /<span data-v2-emoji[^>]*>抠鼻<\/span>/)
  assert.match(inlineHtml, /<span data-v2-emoji[^>]*>打call<\/span>/)
  assert.match(inlineHtml, /<span data-v2-emoji[^>]*>:thumbsup:<\/span>/)
  assert.doesNotMatch(inlineHtml, /:\+1:|:抠鼻:|:打call:/)

  const reactionHtml = renderToStaticMarkup(
    React.createElement(ChannelMessageBody, {
      message: {
        id: "cm_rx_readable",
        text: "Nice",
        status: "received",
        purged: null,
        reactions: [
          {
            actor: { name: "Alice", party_id: "p_a" },
            emoji: "custom:JIAYI",
            emoji_ref: { kind: "custom", key: "JIAYI", shortcode: "+1" },
            origin: "manual",
            at: 100,
          },
          {
            actor: { name: "Bob", party_id: "p_b" },
            emoji: "custom:JIAYI",
            emoji_ref: { kind: "custom", key: "JIAYI", shortcode: "+1" },
            origin: "manual",
            at: 101,
          },
          {
            actor: { name: "Carol", party_id: "p_c" },
            emoji: "custom:NOSEPICK",
            emoji_ref: { kind: "custom", key: "NOSEPICK", shortcode: "抠鼻" },
            origin: "manual",
            at: 102,
          },
          {
            actor: { name: "Dave", party_id: "p_d" },
            emoji: "custom:RoarForYou",
            emoji_ref: { kind: "custom", key: "RoarForYou", shortcode: "打call" },
            origin: "manual",
            at: 103,
          },
          {
            actor: { name: "Eve", party_id: "p_e" },
            emoji: "custom:LGTM",
            emoji_ref: { kind: "custom", key: "LGTM", shortcode: "LGTM" },
            origin: "manual",
            at: 104,
          },
          {
            actor: { name: "Frank", party_id: "p_f" },
            emoji: "custom:2022",
            emoji_ref: { kind: "custom", key: "2022", shortcode: "2022" },
            origin: "manual",
            at: 105,
          },
        ],
      },
    }),
  )
  assert.match(reactionHtml, /data-reaction-label="\+1"/)
  assert.match(reactionHtml, /title="Alice, Bob" data-reaction-label="\+1"/)
  assert.match(reactionHtml, />2</)
  assert.match(reactionHtml, /data-reaction-label="抠鼻"/)
  assert.match(reactionHtml, /data-reaction-label="打call"/)
  assert.match(reactionHtml, /data-reaction-label="LGTM"/)
  assert.match(reactionHtml, /data-reaction-label="2022"/)
  assert.doesNotMatch(reactionHtml, /:\+1:|:抠鼻:|:打call:|:LGTM:|:2022:|custom:JIAYI/)
})
