import assert from "node:assert/strict"
import { test } from "node:test"
import { displayChars, needsCardBodyFold, optionEffectRows, previewFoldedBody } from "../src/card-format.ts"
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
