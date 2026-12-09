import assert from "node:assert/strict"
import { test } from "node:test"
import { classifyCardHref, displayChars, needsCardBodyFold, optionEffectRows, previewFoldedBody } from "../src/card-format.ts"
import { CARD_BODY_FOLD_CHARS, CARD_BODY_FOLD_LINES } from "../src/gen/card-constants.ts"

test("needsCardBodyFold triggers only when chars or lines exceed generated constants", () => {
  const exactChars = "测".repeat(CARD_BODY_FOLD_CHARS)
  assert.equal(needsCardBodyFold(exactChars), false)
  assert.equal(needsCardBodyFold(exactChars + "字"), true)

  const exactLines = Array.from({ length: CARD_BODY_FOLD_LINES }, (_, idx) => `${idx + 1}. step`).join("\n")
  assert.equal(needsCardBodyFold(exactLines), false)
  assert.equal(needsCardBodyFold(`${exactLines}\n${CARD_BODY_FOLD_LINES + 1}. extra`), true)
})

test("previewFoldedBody truncates to generated fold limits with ellipsis", () => {
  const manyLines = Array.from({ length: CARD_BODY_FOLD_LINES + 4 }, (_, idx) => `- item ${idx + 1}`).join("\n")
  const foldedLines = previewFoldedBody(manyLines)
  assert.ok(foldedLines.endsWith("…"))
  assert.equal(foldedLines.split("\n").length, CARD_BODY_FOLD_LINES + 1)

  const longSingleLine = "字".repeat(CARD_BODY_FOLD_CHARS + 30)
  const foldedChars = previewFoldedBody(longSingleLine)
  assert.ok(foldedChars.endsWith("…"))
  assert.ok(displayChars(foldedChars.slice(0, -1)) <= CARD_BODY_FOLD_CHARS)
})

test("optionEffectRows filters empty consequences and optional optionIds", () => {
  const options = [
    { id: "yes", label: "存成技能", effect: "写入工作区技能目录", recommended: true },
    { id: "no", label: "不用", effect: "跳过本次写入建议", recommended: false },
    { id: "empty", label: "空白", effect: "   ", recommended: false },
  ]
  assert.deepEqual(
    optionEffectRows(options).map((o) => o.id),
    ["yes", "no"],
  )
  assert.deepEqual(
    optionEffectRows(options, ["no"]).map((o) => o.id),
    ["no"],
  )
  assert.deepEqual(optionEffectRows(options, false), [])
})

test("classifyCardHref permits only http(s) and in-app hash routes without control/space chars", () => {
  assert.deepEqual(classifyCardHref("https://example.com/pr/1"), { kind: "external", href: "https://example.com/pr/1" })
  assert.deepEqual(classifyCardHref("HTTPS://EXAMPLE.COM/PR/2"), { kind: "external", href: "HTTPS://EXAMPLE.COM/PR/2" })
  assert.deepEqual(classifyCardHref("http://localhost:8080/x"), { kind: "external", href: "http://localhost:8080/x" })
  assert.deepEqual(classifyCardHref("  https://example.com/trimmed  "), { kind: "external", href: "https://example.com/trimmed" })
  assert.deepEqual(classifyCardHref("#/items/ST-1"), { kind: "internal", href: "#/items/ST-1" })
  assert.deepEqual(classifyCardHref("#/"), { kind: "internal", href: "#/" })

  for (const bad of [
    null,
    undefined,
    "",
    "   ",
    "javascript:alert(1)",
    "JavaScript:alert(1)",
    "  javascript:alert(1)",
    "java\tscript:alert(1)",
    "data:text/html,<script>alert(1)</script>",
    "vbscript:msgbox(1)",
    "//evil.com/phish",
    "/relative/path",
    "http://",
    "https://",
    "https://example.com/a b",
    "https://example.com/\nfoo",
    "\thttps://example.com",
    "https://example.com\u0007",
  ]) {
    assert.equal(classifyCardHref(bad), null, `expected rejected href: ${JSON.stringify(bad)}`)
  }
})

test("previewFoldedBody closes unclosed fenced code blocks on line and char truncation", () => {
  const manyCodeLines = [
    "```ts",
    ...Array.from({ length: CARD_BODY_FOLD_LINES + 4 }, (_, idx) => `const x${idx} = ${idx}`),
    "```",
  ].join("\n")
  const foldedLines = previewFoldedBody(manyCodeLines)
  const lineFences = foldedLines.split("\n").filter((l) => l.trimStart().startsWith("```")).length
  assert.equal(lineFences % 2, 0)
  assert.ok(foldedLines.endsWith("…"))

  const longCodeLine = `\`\`\`text\n${"a".repeat(CARD_BODY_FOLD_CHARS * 2 + 80)}\n\`\`\``
  const foldedChars = previewFoldedBody(longCodeLine)
  const charFences = foldedChars.split("\n").filter((l) => l.trimStart().startsWith("```")).length
  assert.equal(charFences % 2, 0)
  assert.ok(foldedChars.endsWith("…"))
})
