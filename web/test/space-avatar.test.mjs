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

const actorMod = loadTs("../src/actor.ts", {
  "@/api": { fileUrl: (id) => `/api/files/${encodeURIComponent(id)}` },
})

const spaceAvatarMod = loadTs("../src/channels/space-avatar.ts", {
  "@/actor": actorMod,
})

const { safeSpaceAvatarUrl, safePartyAvatarUrl, sameOriginPartyAvatar, resolveSpaceAvatar } = spaceAvatarMod

const affectAvatarMod = loadTs("../src/components/affect/avatar-clean.tsx", {
  react: React,
  "react/jsx-runtime": jsxRuntime,
})

const uiAvatarMod = loadTs("../src/components/ui/avatar.tsx", {
  react: React,
  "react/jsx-runtime": jsxRuntime,
  "@/i18n": { useT: () => (k) => k },
  "@/components/affect/avatar-clean": affectAvatarMod,
})

const stub = (name) => (props) => React.createElement("span", { "data-stub": name, ...props })

const spaceBitsMod = loadTs("../src/channels/space-bits.tsx", {
  react: React,
  "react/jsx-runtime": jsxRuntime,
  cn: { cn: (...xs) => xs.filter(Boolean).join(" ") },
  "lucide-react": {
    BanIcon: stub("ban"),
    BellOffIcon: stub("bell-off"),
    BotIcon: stub("bot"),
    CheckIcon: stub("check"),
    EllipsisIcon: stub("ellipsis"),
    InfoIcon: stub("info"),
    TriangleAlertIcon: stub("alert"),
  },
  "@/components/ui/dropdown-menu": {
    DropdownMenu: stub("menu"),
    DropdownMenuContent: stub("menu-content"),
    DropdownMenuGroup: stub("menu-group"),
    DropdownMenuItem: stub("menu-item"),
    DropdownMenuLabel: stub("menu-label"),
    DropdownMenuSeparator: stub("menu-sep"),
    DropdownMenuTrigger: stub("menu-trigger"),
  },
  "@/components/ui/avatar": uiAvatarMod,
  "@/actor": actorMod,
  "@/components/actor-avatar": {
    ActorAvatar: ({ actor, actorId, size }) =>
      React.createElement("span", {
        "data-actor-stub": actorId ?? actor?.id ?? actor?.name ?? "actor",
        "data-actor-src": actor ? actorMod.avatarSrc(actor.avatar) ?? "" : "",
        "data-size": size,
      }),
  },
  "@/api/channels": {
    ATTENTION: {},
    SPACE_KIND: {},
    attentionOf: () => "realtime",
    isDm: (s) => s.kind === "dm" || s.kind === "self_dm",
    spaceTitle: (s) => s.title || s.name,
  },
  "@/channels/space-avatar": spaceAvatarMod,
  "@/store": {
    st: {
      me: {
        user_id: "usr_me",
        party_id: "p_me",
        name: "Me User",
        avatar: { file: "f_me_1", seed: "seed_me" },
      },
    },
  },
  "@/i18n": { t: (k) => k, useT: () => (k) => k },
})

const { SpaceAvatar, ConversationAvatar } = spaceBitsMod

test("safeSpaceAvatarUrl enforces strict same-origin Hub proxy allowlist and rejects all external URLs", () => {
  assert.equal(safeSpaceAvatarUrl("/api/spaces/spc_123/avatar"), "/api/spaces/spc_123/avatar")
  assert.equal(safeSpaceAvatarUrl("/api/spaces/spc.1_a/avatar"), "/api/spaces/spc.1_a/avatar")
  assert.equal(safeSpaceAvatarUrl("https://evil.example/pixel.png"), undefined)
  assert.equal(safeSpaceAvatarUrl("https://metadata.google.internal/computeMetadata/v1"), undefined)
  assert.equal(safeSpaceAvatarUrl("https://127.0.0.1.nip.io/a.png"), undefined)
  assert.equal(safeSpaceAvatarUrl("https://s1-imfile.feishucdn.com:8443/static-resource/v1/k"), undefined)
  assert.equal(safeSpaceAvatarUrl("https://s1-imfile.feishucdn.com/static-resource/v1/k"), undefined)
  assert.equal(safeSpaceAvatarUrl("http://cdn.example.com/chat.png"), undefined)
  assert.equal(safeSpaceAvatarUrl("javascript:alert(1)"), undefined)
  assert.equal(safeSpaceAvatarUrl("data:image/svg+xml,<svg/>"), undefined)
  assert.equal(safeSpaceAvatarUrl("/api/spaces/../avatar"), undefined)
  assert.equal(safeSpaceAvatarUrl("/api/spaces/./avatar"), undefined)
  assert.equal(safeSpaceAvatarUrl("/api/spaces/../other/avatar"), undefined)
  assert.equal(safeSpaceAvatarUrl("/api/files/f_1"), undefined)

  // B6: same-origin party avatar allowlist & IM contact avatar sanitization
  assert.equal(safePartyAvatarUrl("/api/parties/ct_123/avatar"), "/api/parties/ct_123/avatar")
  assert.equal(safePartyAvatarUrl("/api/parties/../avatar"), undefined)
  assert.equal(safePartyAvatarUrl("/api/parties/./avatar"), undefined)
  assert.equal(safePartyAvatarUrl("//evil.example/a.png"), undefined)
  assert.equal(safePartyAvatarUrl("https://evil.example/a.png"), undefined)
  assert.deepEqual(
    { ...sameOriginPartyAvatar({ url: "/api/parties/ct_1/avatar", seed: "s1" }) },
    { url: "/api/parties/ct_1/avatar", seed: "s1" },
  )
  assert.deepEqual(
    { ...sameOriginPartyAvatar({ url: "https://evil.example/tracker.png", seed: "s1" }) },
    { seed: "s1" },
  )
  assert.deepEqual(
    { ...sameOriginPartyAvatar({ file: "f_up", url: "https://evil.example/ignored.png", seed: "s1" }) },
    { file: "f_up", seed: "s1" },
  )
})

test("resolveSpaceAvatar enforces self_chat, same-origin DM precedence, and proxied group URLs", () => {
  const selfRes = resolveSpaceAvatar({ id: "s_self", kind: "self_dm", self_chat: true, name: "你自己" })
  assert.deepEqual({ ...selfRes }, { kind: "me", name: "你自己", seed: "me" })

  const dmUploaded = resolveSpaceAvatar({
    space_id: "s_dm1",
    kind: "dm",
    dm: true,
    name: "王小丽",
    avatar_url: "/api/spaces/s_dm1/avatar",
    counterpart: {
      party_id: "p_alice",
      name: "王小丽",
      is_bot: false,
      avatar: { file: "f_custom", url: "https://evil.example/ignored.png", seed: "seed_a" },
    },
  })
  assert.equal(dmUploaded.kind, "dm")
  assert.equal(dmUploaded.src, "/api/files/f_custom")
  assert.equal(dmUploaded.seed, "seed_a")

  // Untrusted external counterpart.avatar.url is ignored; same-origin Hub proxy is used instead.
  const dmProxy = resolveSpaceAvatar({
    space_id: "s_dm2",
    kind: "dm",
    dm: true,
    name: "张伟",
    avatar_url: "/api/spaces/s_dm2/avatar",
    counterpart: {
      party_id: "p_bob",
      name: "张伟",
      is_bot: false,
      avatar: { url: "https://evil.example/tracker.png" },
    },
  })
  assert.equal(dmProxy.kind, "dm")
  assert.equal(dmProxy.src, "/api/spaces/s_dm2/avatar")
  assert.equal(dmProxy.seed, "p_bob")

  // Without uploaded file or Hub proxy, falls back to initials (src undefined) rather than external URL.
  const dmExternalOnly = resolveSpaceAvatar({
    space_id: "s_dm3",
    kind: "dm",
    dm: true,
    name: "李四",
    avatar_url: "https://evil.example/tracker.png",
    counterpart: {
      party_id: "p_li",
      name: "李四",
      is_bot: false,
      avatar: { url: "https://evil.example/tracker.png" },
    },
  })
  assert.equal(dmExternalOnly.src, undefined)

  const groupProxy = resolveSpaceAvatar({
    space_id: "s_grp",
    kind: "group",
    dm: false,
    name: "工程群",
    avatar_url: "/api/spaces/s_grp/avatar",
  })
  assert.deepEqual(
    { ...groupProxy },
    {
      kind: "group",
      name: "工程群",
      src: "/api/spaces/s_grp/avatar",
      seed: "s_grp",
    },
  )
})

test("ConversationAvatar renders same-origin image with initials fallback and keeps aria-hidden for row buttons", () => {
  const groupHtml = renderToStaticMarkup(
    React.createElement(ConversationAvatar, {
      b: {
        space: "chan:s_grp",
        space_id: "s_grp",
        name: "工程群",
        kind: "group",
        dm: false,
        avatar_url: "/api/spaces/s_grp/avatar",
      },
      size: 36,
    }),
  )
  assert.match(groupHtml, /data-conversation-avatar=""/)
  assert.match(groupHtml, /data-shape="square"/)
  assert.match(groupHtml, /aria-hidden="true"/)
  assert.match(groupHtml, /src="\/api\/spaces\/s_grp\/avatar"/)
  assert.match(groupHtml, /ui-avtc__initials/)

  const noPicHtml = renderToStaticMarkup(
    React.createElement(ConversationAvatar, {
      b: {
        space: "chan:s_none",
        space_id: "s_none",
        name: "运维值班",
        kind: "group",
        dm: false,
        avatar_url: "https://evil.example/blocked.png",
      },
      size: 28,
      head: true,
    }),
  )
  assert.match(noPicHtml, /data-im-head-avatar=""/)
  assert.doesNotMatch(noPicHtml, /<img /)
  assert.match(noPicHtml, /ui-avtc__initials/)

  const dmHtml = renderToStaticMarkup(
    React.createElement(ConversationAvatar, {
      b: {
        space: "chan:s_dm",
        space_id: "s_dm",
        name: "王小丽",
        kind: "dm",
        dm: true,
        avatar_url: "/api/spaces/s_dm/avatar",
        counterpart: {
          party_id: "p_alice",
          name: "王小丽",
          is_bot: false,
          avatar: {},
        },
      },
      size: 36,
    }),
  )
  assert.match(dmHtml, /data-shape="circle"/)
  assert.match(dmHtml, /src="\/api\/spaces\/s_dm\/avatar"/)
  assert.match(dmHtml, /aria-hidden="true"/)
})

test("SpaceAvatar renders proxied group photo or initials fallback and same-origin DM avatar", () => {
  const html = renderToStaticMarkup(
    React.createElement(SpaceAvatar, {
      s: {
        id: "s_grp_1",
        kind: "group",
        name: "核心群",
        title: "核心群",
        self_chat: false,
        counterpart: null,
        avatar_url: "/api/spaces/s_grp_1/avatar",
      },
      size: 40,
    }),
  )
  assert.match(html, /data-shape="square"/)
  assert.match(html, /src="\/api\/spaces\/s_grp_1\/avatar"/)
})
