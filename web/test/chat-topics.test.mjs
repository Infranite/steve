import assert from "node:assert/strict"
import { test } from "node:test"

const entries = new Map()
Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
  getItem: (k) => entries.get(k) ?? null,
  setItem: (k, v) => entries.set(k, v),
  removeItem: (k) => entries.delete(k),
} })
const { topicsOf, snippet, readPos, savePos, TOPIC_GAP, resolveQuote, QUOTE_CLIP_LEN } = await import("../src/thread/topics.ts")
const i18n = await import("../src/i18n/index.ts")
const at = (h, m = 0) => new Date(2026, 10, 4, h, m).getTime()

test("a pause or a new day starts a topic, named by the first thing you said", () => {
  const ts = topicsOf([
    { id: "a", k: "steve", t: "早上好", created: at(9) },
    { id: "b", k: "me", t: "帮我看下 **ST-12** 的发布", created: at(9, 1) },
    { id: "c", k: "steve", t: "好的", created: at(9, 2), item: "ST-12" },
    { id: "n", k: "steve", t: "发布失败", created: at(9, 3), notice: { kind: "release", level: "fail" } },
    { id: "d", k: "me", t: "历史怎么找？", created: at(9, 2) + TOPIC_GAP + 1 },
    { k: "thinking" },
    { id: "e", k: "me", t: "（附件）", created: new Date(2026, 10, 5, 0, 5).getTime() },
  ])
  assert.deepEqual(ts.map((t) => [t.id, t.title, t.count, t.items]), [
    ["e", "（附件）", 1, []],
    ["d", "历史怎么找？", 1, []],
    ["a", "帮我看下 ST-12 的发布", 3, ["ST-12"]],
  ])
})

test("a topic where only Steve spoke is named by the item his card is about", () => {
  const titles = { "ST-2": "机密过滤不再误拦链接" }
  const ts = topicsOf([
    { id: "a", k: "steve", t: "ST-2", created: at(9), card: { item: "ST-2", state: "done" }, cardOnly: true },
    { id: "b", k: "steve", t: "结论：已修复", created: at(9, 1) },
    { id: "c", k: "steve", t: "早上好", created: at(11) },
    { id: "d", k: "steve", t: "还有一件", created: at(11, 1) },
  ], (id) => titles[id])
  assert.deepEqual(ts.map((t) => t.title), ["早上好", "ST-2 机密过滤不再误拦链接"])
})

test("a snippet keeps the match in view and marks it", () => {
  const long = "前面有很多很多很多很多很多很多很多很多很多很多很多很多很多很多很多的话，这里讨论定位目标的细节，后面也还有不少内容要说一说说一说说一说"
  const s = snippet(long, "定位目标", 30)
  assert.equal(s.text.slice(s.at, s.at + s.len), "定位目标")
  assert.ok(s.text.startsWith("…") && s.text.endsWith("…"))
  assert.equal(snippet("ABC def", "abc").at, 0)
  assert.equal(snippet("没有", "定位").at, -1)
})

test("the reading position survives as written and rejects anything else", () => {
  assert.equal(readPos("ws"), null)
  savePos("ws", { bottom: false, id: "m1", created: 5, offset: -12 })
  assert.deepEqual(readPos("ws"), { bottom: false, id: "m1", created: 5, offset: -12 })
  savePos("ws", { bottom: true })
  assert.deepEqual(readPos("ws"), { bottom: true })
  entries.set("steve:read:v1:ws", "{broken")
  assert.equal(readPos("ws"), null)
  entries.set("steve:read:v1:ws", JSON.stringify({ id: 3 }))
  assert.equal(readPos("ws"), null)
})

test("resolveQuote prefers the matching offer title on Steve messages and formats both locales", async () => {
  const offerMsg = {
    k: "steve",
    t: "你好，有什么可以帮你的？这是一条很长的通用回复文本",
    offers: [
      { id: "o1", title: "检查**线上告警**状态", item: "ST-90" },
      { id: "o2", title: "非常非常长的批处理推荐标题一二三四五六七八九十甲乙", item: "ST-91" },
    ],
  }
  const first = resolveQuote(offerMsg, "ST-90")
  assert.deepEqual(first, { key: "thread:quote.offer", text: "检查线上告警状态" })
  const second = resolveQuote(offerMsg, "ST-91")
  assert.equal(second.key, "thread:quote.offer")
  assert.equal(second.text.length, QUOTE_CLIP_LEN + 1)
  assert.ok(second.text.endsWith("…"))

  // Missing/unmatched itemId or blank offer title falls back to steve quote text.
  assert.equal(resolveQuote(offerMsg).key, "thread:quote.steve")
  assert.equal(resolveQuote(offerMsg, "ST-999").key, "thread:quote.steve")
  assert.equal(
    resolveQuote({ k: "steve", t: "普通回复内容", offers: [{ id: "o3", title: "   ", item: "ST-92" }] }, "ST-92").key,
    "thread:quote.steve",
  )

  // Me messages ignore itemId and use quote.me.
  assert.deepEqual(
    resolveQuote({ k: "me", t: "直接修一下登录", offers: [{ id: "o4", title: "假推荐", item: "ST-90" }] }, "ST-90"),
    { key: "thread:quote.me", text: "直接修一下登录" },
  )

  assert.equal(
    i18n.t("thread:quote.offer", { time: "23:37", text: "检查线上告警" }),
    "Steve 23:37 推荐的「检查线上告警」",
  )
  await i18n.default.changeLanguage("en")
  try {
    assert.equal(
      i18n.t("thread:quote.offer", { time: "23:37", text: "Check prod alert" }),
      "Steve recommended “Check prod alert” at 23:37",
    )
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
})
