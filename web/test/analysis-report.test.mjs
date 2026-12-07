import assert from "node:assert/strict"
import test from "node:test"
import {
  ANALYSIS_REPORT_UNREADABLE_KEY,
  analysisReportTone,
  analysisReportLabelKey,
  analysisReportShortKey,
  closedAnalysisReportDisplay,
  isClosedAnalysisReport,
} from "../src/analysis-report.ts"
import zhViews from "../src/i18n/locales/zh-CN/views.ts"
import enViews from "../src/i18n/locales/en/views.ts"

const KINDS = ["pr_review", "issue_triage"]
const STATES = [
  "available",
  "approval",
  "pending",
  "running",
  "done",
  "failed",
  "unknown",
  "declined",
  "closed",
  "stale",
]

function resolveKey(bundle, key) {
  const clean = key.replace(/^views:/, "")
  let cur = bundle
  for (const part of clean.split(".")) {
    cur = cur?.[part]
  }
  return cur
}

test("every analysis report kind and publish state has distinct non-misleading labels", () => {
  for (const state of STATES) {
    const tone = analysisReportTone(state)
    assert.ok(["done", "fail", "wait", "run", "neutral"].includes(tone), `unexpected tone ${tone} for ${state}`)
    if (state !== "done") {
      assert.notEqual(tone, "done", `state ${state} must not use done tone`)
    }
    for (const kind of KINDS) {
      const report = { kind, state }
      const fullKey = analysisReportLabelKey(report)
      const shortKey = analysisReportShortKey(state)
      const zhFull = resolveKey(zhViews, fullKey)
      const enFull = resolveKey(enViews, fullKey)
      const zhShort = resolveKey(zhViews, shortKey)
      const enShort = resolveKey(enViews, shortKey)
      assert.equal(typeof zhFull, "string", `missing zh-CN key ${fullKey}`)
      assert.equal(typeof enFull, "string", `missing en key ${fullKey}`)
      assert.equal(typeof zhShort, "string", `missing zh-CN key ${shortKey}`)
      assert.equal(typeof enShort, "string", `missing en key ${shortKey}`)
      assert.equal(enFull.length > 0 && zhFull.length > 0 && zhShort.length > 0 && enShort.length > 0, true)
      assert.equal(zhFull.includes("办完"), false, `${fullKey} must not say 办完`)
      assert.equal(zhFull.includes("已完成"), false, `${fullKey} must not say 已完成`)
      assert.equal(zhShort.includes("办完"), false, `${shortKey} must not say 办完`)
      assert.equal(zhShort.includes("已完成"), false, `${shortKey} must not say 已完成`)
      assert.notEqual(enFull, "Done", `${fullKey} must not say Done`)
      assert.notEqual(enShort, "Done", `${shortKey} must not say Done`)
    }
  }

  const sample = { kind: "pr_review", state: "available" }
  assert.equal(isClosedAnalysisReport("done", true), true)
  assert.equal(isClosedAnalysisReport("done", false), false)
  assert.equal(isClosedAnalysisReport("working", true), false)
  assert.equal(isClosedAnalysisReport("failed", true), false)
  assert.equal(isClosedAnalysisReport("dropped", true), false)
  assert.deepEqual(closedAnalysisReportDisplay("done", true, undefined), { kind: "unreadable" })
  assert.equal(closedAnalysisReportDisplay("done", false, sample), undefined)
  assert.equal(closedAnalysisReportDisplay("working", true, undefined), undefined)
  assert.deepEqual(closedAnalysisReportDisplay("done", true, sample), { kind: "report", report: sample })

  const zhUnreadable = resolveKey(zhViews, ANALYSIS_REPORT_UNREADABLE_KEY)
  const enUnreadable = resolveKey(enViews, ANALYSIS_REPORT_UNREADABLE_KEY)
  assert.equal(zhUnreadable, "报告信息不可读")
  assert.equal(enUnreadable, "Report unreadable")
})
