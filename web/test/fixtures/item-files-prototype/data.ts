import {
  api,
  type RDevice,
  type REvent,
  type RItemDetail,
  type ROutPreview,
  type RRuntime,
  type Shell,
} from "../../../src/api"
import { approvalApi } from "../../../src/api/approval"
import { calendarApi } from "../../../src/api/calendar"
import { stats, type ItemDetail, type ItemFacts, type Usage } from "../../../src/api/stats"
import { appendTranscript, resetTranscripts } from "../../../src/data/transcript"
import { applyPatch, qc, resetViews, scopeKey } from "../../../src/data/sync"
import type { DecisionView, ItemGitFileDiffResponse, ItemGitResponse, ItemView as WireItemView, SessionPermissionView, SessionView } from "../../../src/gen"
import { refresh, setRuntimes } from "../../../src/store"
import { todosApi } from "../../../src/todos/data"
import { fixtureCoverage, fixtureDecisionAnswer, fixtureItemDetail, fixtureRawBot, fixtureRuntime, fixtureShell, fixtureWorkspace } from "../view-data"
import { decisionView, itemView, sessionView as wireSessionView } from "../wire-views"

export type ScenarioId = "git" | "deliverables"

export type FileKind =
  | "code"
  | "markdown"
  | "image"
  | "html"
  | "pdf"
  | "sheet"
  | "word"
  | "ppt"
  | "binary"

export type GitFileChange = "M" | "A" | "D"
export type DeliverableFileChange = "新" | "改" | "删" | "交付" | "交付·新" | "交付·改"

export interface ProtoFile {
  path: string
  kind: FileKind
  changed: boolean
  changeLabel?: GitFileChange | DeliverableFileChange
  added?: number
  removed?: number
  sessionId?: string
  sizeLabel: string
  updatedLabel: string
  mime?: string
  lang?: string
  code?: string
  diffLines?: string[]
  updatedByAgent?: {
    sessionId: string
    added: number
    removed: number
    updatedDiffLines?: string[]
    updatedCode?: string
  }
  markdown?: string
  imageDataUri?: string
  imageMeta?: string
  htmlDoc?: string
  pdfFooter?: string
  pdfPages?: { page: number; title: string; subtitle: string; body: string[]; callout?: string }[]
  sheets?: {
    name: string
    columns: string[]
    rows: { cells: { value: string; formula?: string; align?: "left" | "right" }[] }[]
  }[]
  wordSections?: {
    heading: string
    anchor: string
    paragraphs: string[]
    bullets?: string[]
    table?: { headers: string[]; rows: string[][] }
  }[]
  pptSlides?: {
    page: number
    title: string
    subtitle: string
    bullets: string[]
    metric?: { label: string; value: string; delta: string }
    notes: string
  }[]
  binaryNote?: string
}

export interface ScenarioData {
  id: ScenarioId
  itemId: string
  scopeOptions: { id: string; label: string }[]
  branch?: string
  summaryStats: string
  sessions: SessionView[]
  files: ProtoFile[]
  defaultOpenFilePath: string
  editingTargetPath: string
  initialQuoteLabel: string
  liveStepActive: string
  liveStepNormal: string
}

// Fixed deterministic timestamps for prototype fixtures (2026-01-15T10:00:00Z).
const BASE_TIME = Date.UTC(2026, 0, 15, 10, 0, 0)
const mins = (m: number) => BASE_TIME - m * 60_000
let syntheticTick = 0
const nextTs = () => BASE_TIME + ++syntheticTick * 1_000

const LIMITER_SVG_URI =
  "data:image/svg+xml;utf8," +
  encodeURIComponent(
    `<svg xmlns="http://www.w3.org/2000/svg" width="760" height="360" viewBox="0 0 760 360">
      <rect width="760" height="360" rx="16" fill="#f6f6f8"/>
      <rect x="24" y="24" width="712" height="312" rx="12" fill="#ffffff" stroke="#e6e7eb"/>
      <text x="48" y="64" font-family="system-ui, -apple-system, sans-serif" font-size="16" font-weight="600" fill="#1c2024">acme/demo-app 滑动窗口限流流程（示例图）</text>
      <text x="48" y="86" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">所有数据均为原型合成示例</text>
      <rect x="56" y="132" width="160" height="64" rx="10" fill="#f0f0f3" stroke="#d9d9e0"/>
      <text x="136" y="160" text-anchor="middle" font-family="system-ui, sans-serif" font-size="13" font-weight="600" fill="#1c2024">入站请求</text>
      <text x="136" y="180" text-anchor="middle" font-family="monospace" font-size="11" fill="#60646c">key: tenant_demo</text>
      <path d="M216 164 H284" stroke="#80838d" stroke-width="1.5"/>
      <rect x="288" y="132" width="188" height="64" rx="10" fill="#eef3fd" stroke="#3b66c4"/>
      <text x="382" y="160" text-anchor="middle" font-family="system-ui, sans-serif" font-size="13" font-weight="600" fill="#1c2024">SlidingWindow</text>
      <text x="382" y="180" text-anchor="middle" font-family="monospace" font-size="11" fill="#3b66c4">window_sec = cfg</text>
      <path d="M476 164 H544" stroke="#80838d" stroke-width="1.5"/>
      <rect x="548" y="132" width="156" height="64" rx="10" fill="#edf8f2" stroke="#2b9a66"/>
      <text x="626" y="160" text-anchor="middle" font-family="system-ui, sans-serif" font-size="13" font-weight="600" fill="#1c2024">放行 / 429</text>
      <text x="626" y="180" text-anchor="middle" font-family="monospace" font-size="11" fill="#2b9a66">remaining header</text>
      <rect x="56" y="236" width="648" height="72" rx="10" fill="#fbfbfc" stroke="#e6e7eb"/>
      <text x="76" y="264" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">1. 超过 cfg.max_requests 返回 LimitError::Throttled。</text>
      <text x="76" y="288" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">2. 并发计数由 WindowStore 原子累加，避免竞态穿透。</text>
    </svg>`,
  )

const DEMO_CHART_SVG_URI =
  "data:image/svg+xml;utf8," +
  encodeURIComponent(
    `<svg xmlns="http://www.w3.org/2000/svg" width="760" height="380" viewBox="0 0 760 380">
      <rect width="760" height="380" rx="16" fill="#f6f6f8"/>
      <text x="44" y="48" font-family="system-ui, -apple-system, sans-serif" font-size="16" font-weight="600" fill="#1c2024">Acme Demo 套餐结构示意图（Mock 数据）</text>
      <text x="44" y="70" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">用于文件视图图片预览交互验证</text>
      <rect x="44" y="96" width="208" height="240" rx="12" fill="#ffffff" stroke="#e6e7eb"/>
      <text x="64" y="132" font-family="system-ui, sans-serif" font-size="14" font-weight="600" fill="#1c2024">Starter</text>
      <text x="64" y="172" font-family="system-ui, sans-serif" font-size="26" font-weight="700" fill="#1c2024">$10</text>
      <text x="64" y="216" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">示例配额：100 req/min</text>
      <text x="64" y="244" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">支持 1 个演示空间</text>
      <rect x="276" y="96" width="208" height="240" rx="12" fill="#ffffff" stroke="#1c2024" stroke-width="1.5"/>
      <text x="296" y="132" font-family="system-ui, sans-serif" font-size="14" font-weight="600" fill="#1c2024">Pro（示例主推）</text>
      <text x="296" y="172" font-family="system-ui, sans-serif" font-size="26" font-weight="700" fill="#1c2024">$30</text>
      <text x="296" y="216" font-family="system-ui, sans-serif" font-size="12" fill="#1c2024">示例配额：1,000 req/min</text>
      <text x="296" y="244" font-family="system-ui, sans-serif" font-size="12" fill="#2b9a66">年付 8 折示例方案</text>
      <rect x="508" y="96" width="208" height="240" rx="12" fill="#ffffff" stroke="#e6e7eb"/>
      <text x="528" y="132" font-family="system-ui, sans-serif" font-size="14" font-weight="600" fill="#1c2024">Team</text>
      <text x="528" y="172" font-family="system-ui, sans-serif" font-size="26" font-weight="700" fill="#1c2024">$80</text>
      <text x="528" y="216" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">示例配额：5,000 req/min</text>
      <text x="528" y="244" font-family="system-ui, sans-serif" font-size="12" fill="#60646c">包含团队权限与导出</text>
    </svg>`,
  )

const DEMO_HTML_PROTO = `<!doctype html>
<html lang="zh">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<style>
  :root { --bg: #fbfbfc; --card: #fff; --ink: #1c2024; --muted: #60646c; --line: #e6e7eb; --accent: #1c2024; --on-accent: #fff; --soft: #f0f0f3; --green: #2b9a66; }
  html.dark { --bg: #111113; --card: #18191b; --ink: #edeef0; --muted: #a6aab2; --line: #25272b; --accent: #edeef0; --on-accent: #111113; --soft: #212225; --green: #3dbe82; }
  * { box-sizing: border-box; font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", sans-serif; }
  body { margin: 0; padding: 20px; background: var(--bg); color: var(--ink); }
  .head { display: flex; justify-content: space-between; align-items: center; gap: 12px; margin-bottom: 16px; flex-wrap: wrap; }
  h1 { font-size: 16px; margin: 0; }
  .seg { display: inline-flex; background: var(--soft); padding: 3px; border-radius: 10px; gap: 2px; }
  .seg button { border: 0; background: transparent; padding: 5px 12px; border-radius: 7px; font-size: 12px; cursor: pointer; color: var(--muted); }
  .seg button.on { background: var(--card); color: var(--ink); font-weight: 600; box-shadow: 0 1px 2px rgba(0,0,0,.08); }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(160px, 1fr)); gap: 12px; }
  .tier { background: var(--card); border: 1px solid var(--line); border-radius: 12px; padding: 14px; }
  .tier.rec { border-color: var(--accent); border-width: 1.5px; }
  .price { font-size: 22px; font-weight: 700; margin: 6px 0; font-variant-numeric: tabular-nums; }
  .sub { font-size: 12px; color: var(--muted); }
  .calc { margin-top: 16px; background: var(--card); border: 1px solid var(--line); border-radius: 12px; padding: 14px; display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; }
  input[type=range] { width: 150px; accent-color: var(--accent); }
  .kpi { font-size: 13px; color: var(--green); font-weight: 600; }
</style>
</head>
<body>
  <div class="head">
    <h1>Acme Demo 交互试算原型</h1>
    <div class="seg" role="tablist">
      <button type="button" class="on" id="b-year" onclick="setMode('year')">年付（示例）</button>
      <button type="button" id="b-month" onclick="setMode('month')">月付（示例）</button>
    </div>
  </div>
  <div class="grid">
    <div class="tier"><div class="sub">Starter</div><div class="price" id="p-starter">$8</div><div class="sub">基础演示档位</div></div>
    <div class="tier rec"><div class="sub">Pro</div><div class="price" id="p-pro">$24</div><div class="sub">标准演示档位</div></div>
    <div class="tier"><div class="sub">Team</div><div class="price" id="p-team">$64</div><div class="sub">团队演示档位</div></div>
  </div>
  <div class="calc">
    <div>
      <div style="font-size:13px;font-weight:600">演示席位：<span id="seats-v">10</span></div>
      <div class="sub">拖动滑块验证沙箱脚本交互</div>
    </div>
    <input type="range" min="5" max="50" value="10" oninput="setSeats(this.value)" />
    <div class="kpi" id="total-v">Pro 年费示例：$2,880</div>
  </div>
  <script>
    var mode = 'year', seats = 10;
    function render() {
      var k = mode === 'year' ? [8, 24, 64] : [10, 30, 80];
      document.getElementById('p-starter').textContent = '$' + k[0];
      document.getElementById('p-pro').textContent = '$' + k[1];
      document.getElementById('p-team').textContent = '$' + k[2];
      document.getElementById('seats-v').textContent = seats;
      var total = k[1] * seats * 12;
      document.getElementById('total-v').textContent = 'Pro 年费示例：$' + total.toLocaleString('en-US');
    }
    function setMode(m) {
      mode = m;
      document.getElementById('b-year').className = m === 'year' ? 'on' : '';
      document.getElementById('b-month').className = m === 'month' ? 'on' : '';
      render();
    }
    function setSeats(v) { seats = Number(v); render(); }
  </script>
</body>
</html>`

const WINDOW_RS_SOURCE = `use crate::limiter::{LimitConfig, LimitDecision, LimitError};
use crate::store::WindowStore;

pub async fn check_request(
    store: &WindowStore,
    cfg: &LimitConfig,
    key: &str,
) -> Result<LimitDecision, LimitError> {
    let window = cfg.window_sec;
    let now = store.now_unix();
    let count = store.increment_atomic(key, now, window).await?;
    if count > cfg.max_requests {
        return Err(LimitError::Throttled);
    }
    Ok(LimitDecision::allow(cfg.max_requests - count))
}`

const WINDOW_RS_SOURCE_UPDATED = `use crate::limiter::{LimitConfig, LimitDecision, LimitError};
use crate::store::WindowStore;

pub async fn check_request(
    store: &WindowStore,
    cfg: &LimitConfig,
    key: &str,
) -> Result<LimitDecision, LimitError> {
    let window = cfg.window_sec;
    let now = store.now_unix();
    let count = store.increment_atomic(key, now, window).await?;
    if count > cfg.max_requests {
        store.record_throttled(key, now).await;
        return Err(LimitError::Throttled);
    }
    Ok(LimitDecision::allow(cfg.max_requests - count))
}`

const WINDOW_RS_DIFF = [
  "@@ -35,8 +35,11 @@ pub async fn check_request(",
  "     let key = key.trim();",
  "-    let window = 10;",
  "-    let count = store.increment(key).await?;",
  "-    if count > 100 {",
  "-        return Err(LimitError::Rejected);",
  "+    let window = cfg.window_sec;",
  "+    let now = store.now_unix();",
  "+    let count = store.increment_atomic(key, now, window).await?;",
  "+    if count > cfg.max_requests {",
  "+        return Err(LimitError::Throttled);",
  "     }",
  "+    Ok(LimitDecision::allow(cfg.max_requests - count))",
  " }",
]

const WINDOW_RS_DIFF_UPDATED = [
  "@@ -35,9 +35,12 @@ pub async fn check_request(",
  "     let key = key.trim();",
  "-    let window = 10;",
  "-    let count = store.increment(key).await?;",
  "-    if count > 100 {",
  "-        return Err(LimitError::Rejected);",
  "+    let window = cfg.window_sec;",
  "+    let now = store.now_unix();",
  "+    let count = store.increment_atomic(key, now, window).await?;",
  "+    if count > cfg.max_requests {",
  "+        store.record_throttled(key, now).await;",
  "+        return Err(LimitError::Throttled);",
  "     }",
  "+    Ok(LimitDecision::allow(cfg.max_requests - count))",
  " }",
]

const STORE_RS_SOURCE = `use std::collections::HashMap;
use tokio::sync::Mutex;

pub struct WindowStore {
    buckets: Mutex<HashMap<String, Vec<u64>>>,
}

impl WindowStore {
    pub async fn increment_atomic(&self, key: &str, now: u64, window_sec: u64) -> Result<usize, LimitError> {
        let mut guard = self.buckets.lock().await;
        let entry = guard.entry(key.to_owned()).or_default();
        entry.retain(|&ts| now.saturating_sub(ts) < window_sec);
        entry.push(now);
        Ok(entry.len())
    }
}`

const STORE_RS_DIFF = [
  "@@ -8,4 +8,11 @@ impl WindowStore {",
  "+    pub async fn increment_atomic(&self, key: &str, now: u64, window_sec: u64) -> Result<usize, LimitError> {",
  "+        let mut guard = self.buckets.lock().await;",
  "+        let entry = guard.entry(key.to_owned()).or_default();",
  "+        entry.retain(|&ts| now.saturating_sub(ts) < window_sec);",
  "+        entry.push(now);",
  "+        Ok(entry.len())",
  "+    }",
  " }",
]

const WINDOW_TEST_SOURCE = `#[tokio::test]
async fn sliding_window_throttles_after_limit() {
    let store = WindowStore::in_memory();
    let cfg = LimitConfig { window_sec: 60, max_requests: 2 };
    assert!(check_request(&store, &cfg, "alice").await.is_ok());
    assert!(check_request(&store, &cfg, "alice").await.is_ok());
    assert!(check_request(&store, &cfg, "alice").await.is_err());
}`

const WINDOW_TEST_DIFF = [
  "@@ -0,0 +1,8 @@",
  "+#[tokio::test]",
  "+async fn sliding_window_throttles_after_limit() {",
  "+    let store = WindowStore::in_memory();",
  "+    let cfg = LimitConfig { window_sec: 60, max_requests: 2 };",
  "+    assert!(check_request(&store, &cfg, \"alice\").await.is_ok());",
  "+    assert!(check_request(&store, &cfg, \"alice\").await.is_ok());",
  "+    assert!(check_request(&store, &cfg, \"alice\").await.is_err());",
  "+}",
]

const LEGACY_COUNTER_SOURCE = `// Removed: replaced by sliding window store in src/limiter/store.rs`

const LEGACY_COUNTER_DIFF = [
  "@@ -1,6 +0,0 @@",
  "-pub struct LegacyCounter { count: u64 }",
  "-impl LegacyCounter {",
  "-    pub fn bump(&mut self) -> u64 {",
  "-        self.count += 1;",
  "-        self.count",
  "-    }",
  "-}",
]

const LIMITER_SPEC_MD = `# acme/demo-app 限流模块示例说明

## 1. 背景

旧版固定计数器在窗口边界容易出现双倍突发，需要改为可配置的滑动窗口实现。

## 2. 配置项

- \`window_sec\`：窗口时长，默认 60 秒
- \`max_requests\`：窗口内允许的最大请求数

## 3.2 原子计数与降级

同一键在 \`WindowStore::increment_atomic\` 内完成过期清理与递增，超限时返回 \`Throttled\`。`

const LIMITER_SPEC_DIFF = [
  "@@ -9,3 +9,5 @@",
  "- 使用全局静态计数器。",
  "+## 3.2 原子计数与降级",
  "+",
  "+同一键在 `WindowStore::increment_atomic` 内完成过期清理与递增，超限时返回 `Throttled`。",
]

const DEMO_REPORT_MD = `# Acme Demo 方案演示报告

## 1. 摘要

本文件为 \`MOCK-2\` 的合成示例 Markdown，用于验证预览、源码和锚点引用。

## 2. 示例对比表

| 档位 | 月付（示例） | 年付（示例） | 演示配额 |
| --- | --- | --- | --- |
| Starter | $10 | $96 | 100 req/min |
| Pro | **$30** | **$288** | 1,000 req/min |
| Team | $80 | $768 | 5,000 req/min |

## 3.2 演练步骤

1. Alice 复核示例表格与需求稿。
2. Bob 确认演示网页原型与幻灯片备注。`

const LEGACY_DRAFT_MD = `# 已删除的旧草稿

该示例文件用于展示「已删除」状态标签。`

const LEGACY_DRAFT_DIFF = [
  "@@ -1,4 +0,0 @@",
  "-# 已删除的旧草稿",
  "-",
  "-旧版占位内容已迁移至 outputs/demo-report.md。",
  "-由 Alice 确认清理。",
]

const CALC_PY = `def calc_demo_total(seats: int, unit_price: float, discount: float = 0.80) -> dict:
    """Synthetic demo helper for prototype preview."""
    annual = seats * unit_price * 12 * discount
    return {"seats": seats, "annual": round(annual, 2)}`

export const SCENARIOS: Record<ScenarioId, ScenarioData> = {
  git: {
    id: "git",
    itemId: "MOCK-1",
    scopeOptions: [
      { id: "main", label: "MOCK-1 主事项" },
      { id: "all", label: "全部子事项 (3)" },
    ],
    branch: "demo/MOCK-1",
    summaryStats: "+70 −26",
    sessions: [
      wireSessionView({
        id: "ses_a2",
        item_id: "MOCK-1",
        no: 2,
        bot_id: "dev",
        harness: "claude-code",
        model: "claude-opus-4-6",
        node_id: "local",
        device_id: "hub",
        cwd: "/workspace/demo",
        title: "配置化限流窗口并补并发单测",
        source: "item",
        status: "running",
        busy: true,
        used: 24_000,
        size: 200_000,
        created: mins(25),
        updated: mins(1),
      }),
      wireSessionView({
        id: "ses_a1",
        item_id: "MOCK-1",
        no: 1,
        bot_id: "qa",
        harness: "codex",
        model: "gpt-5.4",
        node_id: "local",
        device_id: "hub",
        cwd: "/workspace/demo",
        title: "梳理限流边界与示例测试",
        source: "item",
        status: "idle",
        busy: false,
        used: 18_500,
        size: 200_000,
        created: mins(60),
        updated: mins(30),
      }),
    ],
    defaultOpenFilePath: "src/limiter/window.rs",
    editingTargetPath: "src/limiter/window.rs",
    initialQuoteLabel: "src/limiter/window.rs:40-44",
    liveStepActive: "编辑 src/limiter/window.rs (+4 −1)",
    liveStepNormal: "运行 cargo test -p demo-app -- window",
    files: [
      {
        path: "src/limiter/window.rs",
        kind: "code",
        changed: true,
        changeLabel: "M",
        added: 24,
        removed: 8,
        sessionId: "ses_a2",
        sizeLabel: "2.4 KB",
        updatedLabel: "1 分钟前",
        lang: "rust",
        code: WINDOW_RS_SOURCE,
        diffLines: WINDOW_RS_DIFF,
        updatedByAgent: {
          sessionId: "ses_a2",
          added: 4,
          removed: 1,
          updatedCode: WINDOW_RS_SOURCE_UPDATED,
          updatedDiffLines: WINDOW_RS_DIFF_UPDATED,
        },
      },
      {
        path: "src/limiter/store.rs",
        kind: "code",
        changed: true,
        changeLabel: "M",
        added: 16,
        removed: 0,
        sessionId: "ses_a2",
        sizeLabel: "1.9 KB",
        updatedLabel: "4 分钟前",
        lang: "rust",
        code: STORE_RS_SOURCE,
        diffLines: STORE_RS_DIFF,
      },
      {
        path: "src/limiter/tests/window_test.rs",
        kind: "code",
        changed: true,
        changeLabel: "A",
        added: 18,
        removed: 0,
        sessionId: "ses_a1",
        sizeLabel: "1.2 KB",
        updatedLabel: "18 分钟前",
        lang: "rust",
        code: WINDOW_TEST_SOURCE,
        diffLines: WINDOW_TEST_DIFF,
      },
      {
        path: "src/limiter/legacy_counter.rs",
        kind: "code",
        changed: true,
        changeLabel: "D",
        added: 0,
        removed: 14,
        sessionId: "ses_a2",
        sizeLabel: "0.4 KB",
        updatedLabel: "12 分钟前",
        lang: "rust",
        code: LEGACY_COUNTER_SOURCE,
        diffLines: LEGACY_COUNTER_DIFF,
      },
      {
        path: "docs/limiter-spec.md",
        kind: "markdown",
        changed: true,
        changeLabel: "M",
        added: 12,
        removed: 4,
        sessionId: "ses_a1",
        sizeLabel: "1.5 KB",
        updatedLabel: "25 分钟前",
        lang: "markdown",
        markdown: LIMITER_SPEC_MD,
        code: LIMITER_SPEC_MD,
        diffLines: LIMITER_SPEC_DIFF,
      },
      {
        path: "assets/limiter-flow.svg",
        kind: "image",
        changed: false,
        sizeLabel: "8.2 KB",
        updatedLabel: "昨天",
        imageDataUri: LIMITER_SVG_URI,
        imageMeta: "760 × 360 px · SVG · 8.2 KB",
        code: `<svg viewBox="0 0 760 360">...</svg>`,
      },
      {
        path: "proto/limiter-demo.html",
        kind: "html",
        changed: false,
        sizeLabel: "3.1 KB",
        updatedLabel: "昨天",
        htmlDoc: DEMO_HTML_PROTO.replace("Acme Demo 交互试算原型", "Acme Demo 限流仿真沙箱"),
        code: DEMO_HTML_PROTO,
      },
      {
        path: "Cargo.toml",
        kind: "code",
        changed: false,
        sizeLabel: "0.6 KB",
        updatedLabel: "3 天前",
        lang: "toml",
        code: `[package]\nname = "demo-app"\nversion = "0.1.0"\nedition = "2024"\n\n[dependencies]\ntokio = { version = "1.42", features = ["full"] }`,
      },
      {
        path: "dist/demo-app-bundle.zip",
        kind: "binary",
        changed: false,
        sizeLabel: "1.2 MB",
        updatedLabel: "2 天前",
        binaryNote: "示例编译包（ZIP），只读预览不支持展开，可直接下载或引用到会话。",
      },
    ],
  },
  deliverables: {
    id: "deliverables",
    itemId: "MOCK-2",
    scopeOptions: [{ id: "main", label: "MOCK-2 主事项" }],
    summaryStats: "交付 4 份 · 其他改动 4 份",
    sessions: [
      wireSessionView({
        id: "ses_b2",
        item_id: "MOCK-2",
        no: 2,
        bot_id: "design",
        harness: "codex",
        model: "gpt-5.4",
        node_id: "local",
        device_id: "hub",
        cwd: "/workspace/demo-docs",
        title: "更新演示网页原型与幻灯片",
        source: "item",
        status: "running",
        busy: true,
        used: 21_000,
        size: 128_000,
        created: mins(20),
        updated: mins(1),
      }),
      wireSessionView({
        id: "ses_b1",
        item_id: "MOCK-2",
        no: 1,
        bot_id: "doc",
        harness: "claude-code",
        model: "claude-opus-4-6",
        node_id: "local",
        device_id: "hub",
        cwd: "/workspace/demo-docs",
        title: "整理示例表格与说明文档",
        source: "item",
        status: "idle",
        busy: false,
        used: 19_200,
        size: 200_000,
        created: mins(70),
        updated: mins(22),
      }),
    ],
    defaultOpenFilePath: "data/demo-budget.xlsx",
    editingTargetPath: "outputs/demo-prototype.html",
    initialQuoteLabel: "data/demo-budget.xlsx · DemoBudget!B3:D4",
    liveStepActive: "写入 outputs/demo-prototype.html (交互试算模块)",
    liveStepNormal: "整理 outputs/demo-review.pptx 第 6 页备注",
    files: [
      {
        path: "data/demo-budget.xlsx",
        kind: "sheet",
        changed: true,
        changeLabel: "改",
        sessionId: "ses_b1",
        sizeLabel: "48 KB",
        updatedLabel: "6 分钟前",
        sheets: [
          {
            name: "DemoBudget",
            columns: ["档位", "月付", "年付", "示例席位", "年化合计"],
            rows: [
              { cells: [{ value: "Starter" }, { value: "$10", align: "right" }, { value: "$96", formula: "=B2*12*0.8", align: "right" }, { value: "50", align: "right" }, { value: "$4,800", formula: "=C2*D2", align: "right" }] },
              { cells: [{ value: "Pro（示例）" }, { value: "$30", align: "right" }, { value: "$288", formula: "=B3*12*0.8", align: "right" }, { value: "80", align: "right" }, { value: "$23,040", formula: "=C3*D3", align: "right" }] },
              { cells: [{ value: "Team" }, { value: "$80", align: "right" }, { value: "$768", formula: "=B4*12*0.8", align: "right" }, { value: "20", align: "right" }, { value: "$15,360", formula: "=C4*D4", align: "right" }] },
              { cells: [{ value: "合计" }, { value: "—", align: "right" }, { value: "—", align: "right" }, { value: "150", formula: "=SUM(D2:D4)", align: "right" }, { value: "$43,200", formula: "=SUM(E2:E4)", align: "right" }] },
            ],
          },
          {
            name: "Params",
            columns: ["参数", "示例值", "备注"],
            rows: [
              { cells: [{ value: "年付系数" }, { value: "0.80", align: "right" }, { value: "Mock 试算统一 8 折" }] },
              { cells: [{ value: "负责人" }, { value: "Alice / Bob", align: "left" }, { value: "原型合成占位数据" }] },
            ],
          },
        ],
      },
      {
        path: "outputs/demo-prototype.html",
        kind: "html",
        changed: true,
        changeLabel: "交付·改",
        sessionId: "ses_b2",
        sizeLabel: "4.6 KB",
        updatedLabel: "刚刚",
        htmlDoc: DEMO_HTML_PROTO,
        code: DEMO_HTML_PROTO,
        updatedByAgent: {
          sessionId: "ses_b2",
          added: 8,
          removed: 2,
        },
      },
      {
        path: "docs/demo-research.pdf",
        kind: "pdf",
        changed: true,
        changeLabel: "交付",
        sessionId: "ses_b1",
        sizeLabel: "620 KB",
        updatedLabel: "14 分钟前",
        pdfFooter: "Acme Demo · 合成示例文档",
        pdfPages: [
          {
            page: 1,
            title: "Acme Demo 调研样例",
            subtitle: "第 1 页 · 摘要",
            body: ["本 PDF 为前端原型合成数据，用于演示分页浏览与页码引用能力。"],
          },
          {
            page: 2,
            title: "第二章 · 示例指标对比",
            subtitle: "第 2 页 · 合成样本",
            body: ["对比 Starter、Pro 与 Team 三个演示档位的功能与配额梯度。"],
          },
          {
            page: 3,
            title: "第三章 · 演示交互要点",
            subtitle: "第 3 页 · 评审意见",
            body: ["Alice 建议在演示页提供年付/月付一键切换，Bob 建议增加席位滑块。"],
          },
          {
            page: 4,
            title: "第四章 · 示例结论与确认项",
            subtitle: "第 4 页 · 最终摘要",
            body: ["保持三档简洁结构，并在文件视图中支持直接引用本页到会话。"],
            callout: "示例提示：点击右上角「引用到 #2」可带入当前页码。",
          },
        ],
      },
      {
        path: "outputs/demo-review.pptx",
        kind: "ppt",
        changed: true,
        changeLabel: "交付",
        sessionId: "ses_b2",
        sizeLabel: "1.4 MB",
        updatedLabel: "9 分钟前",
        pptSlides: [
          {
            page: 1,
            title: "Acme Demo 方案演示",
            subtitle: "合成幻灯片预览样例",
            bullets: ["展示伴随图与逐页大纲切换", "所有内容均为演示占位数据"],
            notes: "开场简述本次演示目标。",
          },
          {
            page: 2,
            title: "背景与范围",
            subtitle: "覆盖多类型文件预览",
            bullets: ["代码、Markdown、图片、HTML", "PDF、表格、Word 与 PPT"],
            notes: "说明各类预览器复用同一套顶栏。",
          },
          {
            page: 3,
            title: "示例套餐梯度",
            subtitle: "Starter / Pro / Team",
            bullets: ["Starter：$10/月", "Pro：$30/月（示例主推）", "Team：$80/月"],
            notes: "对应 demo-budget.xlsx 的 DemoBudget 表。",
          },
          {
            page: 4,
            title: "沙箱网页联动",
            subtitle: "离线隔离 iframe 预览",
            bullets: ["支持桌面与手机视口切换", "无外网与凭证访问"],
            notes: "切换到 demo-prototype.html 可直接拖动滑块。",
          },
          {
            page: 5,
            title: "协作分工（示例）",
            subtitle: "Alice 与 Bob 同步评审",
            bullets: ["Alice 负责核对表格与文档", "Bob 负责确认交互原型"],
            notes: "演示多人协作的合成备注。",
          },
          {
            page: 6,
            title: "待确认清单（Mock）",
            subtitle: "用于演示第 6 页指标卡与引用",
            bullets: ["确认三档演示文案", "确认演示页默认视口", "确认归档旧草稿"],
            metric: { label: "示例年化合计", value: "$43,200", delta: "+15% Demo" },
            notes: "请 Alice 与 Bob 在本页确认最终演示口径。",
          },
        ],
      },
      {
        path: "outputs/demo-report.md",
        kind: "markdown",
        changed: true,
        changeLabel: "交付·新",
        sessionId: "ses_b1",
        sizeLabel: "2.1 KB",
        updatedLabel: "16 分钟前",
        lang: "markdown",
        markdown: DEMO_REPORT_MD,
        code: DEMO_REPORT_MD,
      },
      {
        path: "docs/demo-spec.docx",
        kind: "word",
        changed: true,
        changeLabel: "改",
        sessionId: "ses_b1",
        sizeLabel: "84 KB",
        updatedLabel: "19 分钟前",
        wordSections: [
          {
            heading: "第一章 示例背景",
            anchor: "第一章 示例背景",
            paragraphs: ["本文档用于演示 Word 结构化预览与章节引用功能，内容为合成数据。"],
          },
          {
            heading: "第二章 示例档位表",
            anchor: "第二章 示例档位表",
            paragraphs: ["以下为演示用三档配置表："],
            table: {
              headers: ["档位", "月付", "年付", "说明"],
              rows: [
                ["Starter", "$10", "$96", "基础演示档位"],
                ["Pro", "$30", "$288", "标准演示档位"],
                ["Team", "$80", "$768", "团队演示档位"],
              ],
            },
          },
          {
            heading: "第三章 评审与交付说明",
            anchor: "第三章 评审与交付说明",
            paragraphs: ["点击任意章节即可高亮选定，并作为引用标签带入会话输入框。"],
            bullets: ["Alice 完成文档结构核对", "Bob 完成演示页联调"],
          },
        ],
      },
      {
        path: "docs/legacy-draft.md",
        kind: "markdown",
        changed: true,
        changeLabel: "删",
        added: 0,
        removed: 9,
        sessionId: "ses_b1",
        sizeLabel: "0.3 KB",
        updatedLabel: "21 分钟前",
        lang: "markdown",
        markdown: LEGACY_DRAFT_MD,
        code: LEGACY_DRAFT_MD,
        diffLines: LEGACY_DRAFT_DIFF,
      },
      {
        path: "assets/demo-chart.png",
        kind: "image",
        changed: true,
        changeLabel: "新",
        sessionId: "ses_b2",
        sizeLabel: "32.0 KB",
        updatedLabel: "11 分钟前",
        imageDataUri: DEMO_CHART_SVG_URI,
        imageMeta: "760 × 380 px · PNG (2x) · 32.0 KB",
      },
      {
        path: "scripts/calc.py",
        kind: "code",
        changed: false,
        sizeLabel: "0.4 KB",
        updatedLabel: "昨天",
        lang: "python",
        code: CALC_PY,
      },
      {
        path: "archive/demo-export.zip",
        kind: "binary",
        changed: false,
        sizeLabel: "2.4 MB",
        updatedLabel: "2 天前",
        binaryNote: "合成示例导出包（ZIP），请下载后在本地查看。",
      },
    ],
  },
}

const TRANSCRIPTS: Record<string, REvent[]> = {}
const ITEM_DETAILS: Record<string, RItemDetail> = {}
const SESSION_LIST: Record<string, SessionView> = {}
const DECISION_LIST: Record<string, DecisionView> = {}
const ITEM_VIEWS: Record<string, WireItemView> = {}
let installed = false

function makeUsage(input: number, output: number, cacheRead: number, est: number): Usage {
  const total = input + output + cacheRead
  return {
    coverage: fixtureCoverage({ total, input, output, cache_read: cacheRead, cache_write: 0 }),
    input,
    output,
    cache_read: cacheRead,
    cache_write: 0,
    total,
    hit_rate: input + cacheRead ? cacheRead / (input + cacheRead) : null,
    est,
    reported: 0,
    unpriced_tokens: 0,
    rough: false,
  }
}

function emptyFacts(turns: number, created: number, agentMs: number, waitMs: number): ItemFacts {
  return {
    created,
    first_turn: created + 30_000,
    first_deliver: null,
    last_deliver: null,
    accepted: null,
    done_at: null,
    dropped_at: null,
    lead_ms: null,
    cycle_ms: null,
    wait_ms: waitMs,
    agent_ms: agentMs,
    turns,
    delivers: 0,
    reworks: 0,
    first_pass: null,
    fails: 0,
    stalls: 0,
    releases: 0,
    release_fails: 0,
    decisions: 1,
  }
}

function buildSeedData(editingMode: boolean, withDecision = false) {
  let seq = 1
  const ev = (ts: number, kind: string, data: Record<string, unknown>): REvent => ({ seq: seq++, ts, kind, data })
  const tool = (ts: number, v: Record<string, unknown>, phase = "succeeded"): REvent =>
    ev(ts, "tool", { tool: { id: "t_" + seq, origin: "harness", phase, ...v } })

  TRANSCRIPTS.ses_a1 = [
    ev(mins(58), "user", { text: "先排查 demo-app 限流模块的边界条件，并补一条示例单测。", via: "steve" }),
    tool(mins(56), { name: "Read", category: "read", title: "Read src/limiter/window.rs", target: "src/limiter/window.rs" }),
    tool(mins(48), {
      name: "Edit",
      category: "edit",
      title: "Edit src/limiter/tests/window_test.rs",
      target: "src/limiter/tests/window_test.rs",
      result: [{ type: "diff", path: "src/limiter/tests/window_test.rs", added: 18, removed: 0, old: "", new: WINDOW_TEST_SOURCE }],
    }),
    tool(mins(42), {
      name: "Edit",
      category: "edit",
      title: "Edit docs/limiter-spec.md",
      target: "docs/limiter-spec.md",
      result: [{ type: "diff", path: "docs/limiter-spec.md", added: 12, removed: 4, old: "", new: LIMITER_SPEC_MD }],
    }),
    ev(mins(35), "text", {
      role: "assistant",
      text: "已补齐 `src/limiter/tests/window_test.rs` 与 `docs/limiter-spec.md`（见 §3.2），后续配置化改造可由 #2 继续。",
    }),
    ev(mins(32), "turn_end", { stopReason: "end_turn" }),
  ]

  TRANSCRIPTS.ses_a2 = [
    ev(mins(25), "user", { text: "把限流窗口时长抽离到 LimitConfig，移除旧计数器并补齐原子更新。", via: "me" }),
    tool(mins(22), { name: "Read", category: "read", title: "Read src/limiter/window.rs", target: "src/limiter/window.rs" }),
    tool(mins(18), {
      name: "Edit",
      category: "edit",
      title: "Edit src/limiter/store.rs",
      target: "src/limiter/store.rs",
      result: [{ type: "diff", path: "src/limiter/store.rs", added: 16, removed: 0, old: "", new: STORE_RS_SOURCE }],
    }),
    tool(mins(14), {
      name: "Edit",
      category: "edit",
      title: "Edit src/limiter/window.rs",
      target: "src/limiter/window.rs",
      result: [{ type: "diff", path: "src/limiter/window.rs", added: 24, removed: 8, old: "", new: WINDOW_RS_SOURCE }],
    }),
    ev(mins(10), "text", {
      role: "assistant",
      text: "已接入 `cfg.window_sec` 并在 `WindowStore` 中实现 `increment_atomic`，同时清理了 `legacy_counter.rs`。",
    }),
    ev(mins(8), "turn_end", { stopReason: "end_turn" }),
    ev(mins(4), "user", { text: "请确认触发限流时写入一条示例计数记录。", via: "me" }),
    tool(
      mins(1),
      editingMode
        ? {
            name: "Edit",
            category: "edit",
            title: "Edit src/limiter/window.rs",
            target: "src/limiter/window.rs",
            result: [{ type: "diff", path: "src/limiter/window.rs", added: 4, removed: 1, old: "", new: WINDOW_RS_SOURCE_UPDATED }],
          }
        : {
            name: "Bash",
            category: "exec",
            title: "cargo test -p demo-app -- window",
            target: "cargo test -p demo-app -- window",
            action: { type: "exec", command: "cargo test -p demo-app -- window" },
          },
      "running",
    ),
  ]

  TRANSCRIPTS.ses_b1 = [
    ev(mins(68), "user", { text: "整理 MOCK-2 的示例测算表、报告与说明文档，并清理旧草稿。", via: "steve" }),
    tool(mins(54), { name: "Read", category: "read", title: "Read data/demo-budget.xlsx", target: "data/demo-budget.xlsx" }),
    tool(mins(40), {
      name: "Edit",
      category: "edit",
      title: "Edit outputs/demo-report.md",
      target: "outputs/demo-report.md",
      result: [{ type: "diff", path: "outputs/demo-report.md", added: 18, removed: 0, old: "", new: DEMO_REPORT_MD }],
    }),
    ev(mins(25), "text", {
      role: "assistant",
      text: "已更新 `data/demo-budget.xlsx`、`outputs/demo-report.md` 与 `docs/demo-spec.docx`，并删除旧草稿 `docs/legacy-draft.md`。",
    }),
    ev(mins(23), "turn_end", { stopReason: "end_turn" }),
  ]

  TRANSCRIPTS.ses_b2 = [
    ev(mins(20), "user", { text: "更新交互网页原型 outputs/demo-prototype.html 与 outputs/demo-review.pptx。", via: "me" }),
    tool(mins(12), {
      name: "Edit",
      category: "edit",
      title: "Edit outputs/demo-prototype.html",
      target: "outputs/demo-prototype.html",
      result: [{ type: "diff", path: "outputs/demo-prototype.html", added: 8, removed: 2, old: "", new: DEMO_HTML_PROTO }],
    }),
    ev(mins(6), "text", {
      role: "assistant",
      text: "已完成交互试算原型与第 6 页待确认清单，正在运行脚本核对示例数字。",
    }),
    tool(
      mins(1),
      editingMode
        ? {
            name: "Edit",
            category: "edit",
            title: "Edit outputs/demo-prototype.html",
            target: "outputs/demo-prototype.html",
          }
        : {
            name: "Bash",
            category: "exec",
            title: "python3 scripts/calc.py",
            target: "python3 scripts/calc.py",
            action: { type: "exec", command: "python3 scripts/calc.py" },
          },
      "running",
    ),
  ]

  for (const key of Object.keys(DECISION_LIST)) delete DECISION_LIST[key]
  if (withDecision) {
    DECISION_LIST.dec_mock1 = decisionView({
      id: "dec_mock1",
      item_id: "MOCK-1",
      session_id: "ses_a2",
      kind: "ask",
      subject_type: "item",
      subject_id: "MOCK-1",
      question: { kind: "raw", text: "window_sec 默认值设为 60 秒是否合适？" },
      options: ["确认 60 秒", "改为 30 秒", "保持 10 秒示例值"],
      requested_by: "dev",
      created: mins(2),
    })
  }

  ITEM_VIEWS["MOCK-1"] = itemView({
    id: "MOCK-1",
    title: "Demo 限流器滑动窗口改造",
    bot_id: "dev",
    project_id: "p1",
    source: "chat",
    state: { kind: "active" },
    waits: [],
    priority: "high",
    star: true,
    goals: 2,
    plan_total: 4,
    plan_done: 3,
    has_branch: true,
    created: mins(65),
    updated: mins(1),
  })

  ITEM_VIEWS["MOCK-2"] = itemView({
    id: "MOCK-2",
    title: "Demo 产品方案与演示材料",
    bot_id: "design",
    project_id: "p2",
    source: "chat",
    state: { kind: "active" },
    priority: "medium",
    goals: 1,
    plan_total: 4,
    plan_done: 3,
    has_branch: false,
    created: mins(75),
    updated: mins(1),
  })

  ITEM_DETAILS["MOCK-1"] = fixtureItemDetail({
    id: "MOCK-1",
    source: ["对话", "chat"],
    cwd: "/workspace/demo",
    branch: "demo/MOCK-1",
    goalsList: [
      { version: 1, text: "排查 demo-app 限流模块的并发边界。", created: mins(65) },
      { version: 2, text: "将窗口参数抽离到 `LimitConfig`，引入滑动窗口存储并移除旧计数器。", created: mins(26) },
    ],
    plan: [
      { step: "补充并发限流示例单测与说明文档", done: true },
      { step: "实现 WindowStore::increment_atomic", done: true },
      { step: "删除 legacy_counter.rs 并切换新实现", done: true },
      { step: "补充限流计数记录并完成回归验证", done: false },
    ],
    timeline: [
      { id: 1, ts: mins(65), actor: "steve", kind: "sys", text: "建立事项 MOCK-1，交给 复核 Bot", session_id: null },
      { id: 2, ts: mins(60), actor: "qa", kind: "session", text: "开始会话 #1", session_id: "ses_a1" },
      { id: 3, ts: mins(35), actor: "qa", kind: "progress", text: "已补齐 window_test.rs 与 docs/limiter-spec.md。", session_id: "ses_a1" },
      { id: 4, ts: mins(25), actor: "dev", kind: "session", text: "开始会话 #2", session_id: "ses_a2" },
      { id: 5, ts: mins(10), actor: "dev", kind: "progress", text: "已完成滑动窗口核心改动并移除旧计数器，正在跑示例单测。", session_id: "ses_a2" },
    ],
    artifacts: [
      { id: "art_branch", kind: "branch", title: "demo/MOCK-1", location: null, created: mins(10), delivery_id: null },
      { id: "art_doc", kind: "document", title: "限流模块示例说明", location: "docs/limiter-spec.md", created: mins(35), delivery_id: null },
    ],
    decisions: withDecision && DECISION_LIST.dec_mock1 ? [DECISION_LIST.dec_mock1] : [],
  })

  ITEM_DETAILS["MOCK-2"] = fixtureItemDetail({
    id: "MOCK-2",
    source: ["对话", "chat"],
    cwd: "/workspace/demo-docs",
    branch: null,
    goalsList: [
      { version: 1, text: "汇总合成示例报告、测算表格、网页原型与幻灯片，供 Alice 与 Bob 演示验证。", created: mins(75) },
    ],
    plan: [
      { step: "生成示例测算表与 Markdown 报告", done: true },
      { step: "整理示例 PDF 与 Word 结构稿", done: true },
      { step: "更新离线交互 HTML 原型", done: true },
      { step: "核对幻灯片第 6 页待确认清单", done: false },
    ],
    timeline: [
      { id: 1, ts: mins(75), actor: "steve", kind: "sys", text: "建立事项 MOCK-2，交给 研究 Bot", session_id: null },
      { id: 2, ts: mins(70), actor: "doc", kind: "session", text: "开始会话 #1", session_id: "ses_b1" },
      { id: 3, ts: mins(25), actor: "doc", kind: "progress", text: "已完成示例表格、报告与 Word 文档，并移除旧草稿。", session_id: "ses_b1" },
      { id: 4, ts: mins(20), actor: "design", kind: "session", text: "开始会话 #2", session_id: "ses_b2" },
      { id: 5, ts: mins(6), actor: "design", kind: "progress", text: "正在更新 outputs/demo-prototype.html 与 outputs/demo-review.pptx。", session_id: "ses_b2" },
    ],
    artifacts: [
      { id: "art_b1", kind: "report", title: "demo-report.md", location: "outputs/demo-report.md", created: mins(25), delivery_id: null },
      { id: "art_b2", kind: "design", title: "demo-prototype.html", location: "outputs/demo-prototype.html", created: mins(8), delivery_id: null },
      { id: "art_b3", kind: "document", title: "demo-review.pptx", location: "outputs/demo-review.pptx", created: mins(6), delivery_id: null },
    ],
    decisions: [],
  })

  for (const sc of Object.values(SCENARIOS)) {
    for (const s of sc.sessions) SESSION_LIST[s.id] = s
  }
}

export function initPrototypeFixtures(opts: { editing?: boolean; withDecision?: boolean } = {}) {
  buildSeedData(!!opts.editing, !!opts.withDecision)

  const bots = [
    fixtureRawBot({ id: "steve", name: "Steve", main: true, role: "协调者", harness: "claude-code", model: "claude-opus-4-6" }),
    fixtureRawBot({ id: "dev", name: "后端 Bot", role: "示例开发", harness: "claude-code", model: "claude-opus-4-6", avatar: { color: "#3b82f6" } }),
    fixtureRawBot({ id: "qa", name: "复核 Bot", role: "示例复核", harness: "codex", model: "gpt-5.4", avatar: { color: "#14b8a6" } }),
    fixtureRawBot({ id: "doc", name: "研究 Bot", role: "示例文档", harness: "claude-code", model: "claude-opus-4-6", avatar: { color: "#8b5cf6" } }),
    fixtureRawBot({ id: "design", name: "设计 Bot", role: "示例原型", harness: "codex", model: "gpt-5.4", avatar: { color: "#d97757" } }),
  ]

  const runtimes: RRuntime[] = [
    fixtureRuntime({ id: "claude-code", name: "Claude Code", models: ["claude-opus-4-6", "claude-sonnet-4-6"], default_model: "claude-opus-4-6" }),
    fixtureRuntime({ id: "codex", name: "Codex", models: ["gpt-5.4"], default_model: "gpt-5.4" }),
  ]

  const devices: RDevice[] = [
    {
      id: "hub",
      node_id: "local",
      name: "Demo Runner",
      roles: ["Hub"],
      os: "macOS",
      version: "0.0.0-demo",
      status: "online",
      max_sessions: 8,
      seen: BASE_TIME,
      created: mins(200),
      connected: true,
    },
  ]

  const shell: Shell = fixtureShell({
    version: "0.0.0-demo",
    web_version: "0.0.0-demo",
    owner: true,
    me: { user_id: "usr_alice", name: "Alice", login: "alice", role: "owner" },
    members: [
      { user_id: "usr_alice", name: "Alice", login: "alice", role: "owner" },
      { user_id: "usr_bob", name: "Bob", login: "bob", role: "member" },
    ],
    workspace: fixtureWorkspace({ id: "default", name: "Acme Demo", item_prefix: "MOCK", role: "owner" }),
    workspaces: [fixtureWorkspace({ id: "default", name: "Acme Demo", item_prefix: "MOCK", role: "owner" })],
    bots,
    allBots: bots.map((b) => ({ id: b.id, name: b.name, owner: null, workspaces: ["default"] })),
    projects: [
      {
        id: "p1",
        workspace_id: "default",
        name: "acme/demo-app",
        description: "",
        device_id: "hub",
        path: "/workspace/demo",
        kind: "git",
        worktree: true,
        default_bot: "dev",
        release: null,
        archived: false,
        created: mins(500),
        updated: mins(10),
      },
      {
        id: "p2",
        workspace_id: "default",
        name: "acme/demo-docs",
        description: "",
        device_id: "hub",
        path: "/workspace/demo-docs",
        kind: "dir",
        worktree: false,
        default_bot: "doc",
        release: null,
        archived: false,
        created: mins(500),
        updated: mins(10),
      },
    ],
    tags: [],
    settings: {},
    harnessNames: { "claude-code": "Claude Code", codex: "Codex" },
  })

  try {
    localStorage.setItem(
      "steve.hubs",
      JSON.stringify([{ url: location.origin, name: "Acme Demo Hub", version: "0.0.0-demo", lastUsed: BASE_TIME }]),
    )
  } catch {
    // ignore storage errors in restricted contexts
  }

  if (!installed) {
    installed = true

    api.shell = async () => structuredClone(shell)
    api.summary = async () => ({ ws: "default", workspace_name: "Acme Demo", thinking: false, hold: null })
    api.notifications = async () => []
    api.tags = async () => ({ tags: [], uses: {} })
    api.me = async () => ({ user: { id: "usr_alice", name: "Alice", email: null, role: "owner" }, version: "0.0.0-demo", web_version: "0.0.0-demo" })
    api.devices = async () => ({ devices })
    api.runtimes = async () => runtimes
    api.queued = async () => []
    api.itemWorkflow = async () => ({ run: null })
    api.resumeInfo = async (sid) => {
      const s = SESSION_LIST[sid]
      return { harness: s?.harness ?? "claude-code", id: null, cwd: s?.cwd ?? "", cwd_exists: true, command: null, transcript: null }
    }

    api.item = async (id) => structuredClone(ITEM_DETAILS[id] ?? fixtureItemDetail({ id }))
    api.transcript = async (sid) => ({ events: [...(TRANSCRIPTS[sid] ?? [])], next: null })
    api.transcriptAfter = async (sid, after) => ({
      events: (TRANSCRIPTS[sid] ?? []).filter((e) => e.seq > after),
      next: null,
    })

    api.itemGit = async (id): Promise<ItemGitResponse> => {
      if (id === "MOCK-1") {
        const changedFiles = SCENARIOS.git.files.filter((f) => f.changed)
        return {
          status: "ready",
          branch: "demo/MOCK-1",
          base: "origin/main",
          worktree: "/workspace/demo",
          head: "1111111111111111",
          dirty: true,
          dirty_files: 2,
          merged: false,
          truncated: false,
          commits: [
            { hash: "1111111111111111", abbrev: "1111111", subject: "feat(limiter): add sliding window config", author: "alice", at: mins(10) },
            { hash: "2222222222222222", abbrev: "2222222", subject: "test(limiter): add mock sliding window spec", author: "bob", at: mins(35) },
          ],
          total_commits: 2,
          omitted_commits: 0,
          files: changedFiles.map((f) => ({
            path: f.path,
            status: f.changeLabel === "A" ? "added" : f.changeLabel === "D" ? "deleted" : "modified",
            added: f.added ?? 0,
            removed: f.removed ?? 0,
            binary: false,
          })),
          total_files: changedFiles.length,
          omitted_files: 0,
          total_added: 70,
          total_removed: 26,
        }
      }
      return {
        status: "no_repo",
        dirty: false,
        dirty_files: 0,
        merged: false,
        commits: [],
        total_commits: 0,
        omitted_commits: 0,
        files: [],
        total_files: 0,
        omitted_files: 0,
        total_added: 0,
        total_removed: 0,
        truncated: false,
      }
    }

    api.itemGitDiff = async (id, path): Promise<ItemGitFileDiffResponse> => {
      const sc = id === "MOCK-1" ? SCENARIOS.git : SCENARIOS.deliverables
      const file = sc.files.find((f) => f.path === path)
      return {
        status: "ready",
        path,
        change: file?.changeLabel === "A" ? "added" : file?.changeLabel === "D" ? "deleted" : "modified",
        added: file?.added ?? 0,
        removed: file?.removed ?? 0,
        binary: file?.kind === "binary",
        patch: file?.diffLines?.join("\n") ?? "",
        truncated: false,
      }
    }

    api.outPreview = async (_id, art): Promise<ROutPreview> => {
      if (art === "art_doc" || art === "art_b1") {
        return {
          type: "text",
          name: art === "art_doc" ? "limiter-spec.md" : "demo-report.md",
          path: art === "art_doc" ? "docs/limiter-spec.md" : "outputs/demo-report.md",
          lang: "markdown",
          text: art === "art_doc" ? LIMITER_SPEC_MD : DEMO_REPORT_MD,
          truncated: false,
        }
      }
      return { type: "office", name: "demo-review.pptx", path: "outputs/demo-review.pptx", mime: "", large: false, size: 1_400_000 }
    }

    api.sessionSay = async (sid, text) => {
      const list = (TRANSCRIPTS[sid] ??= [])
      const nextSeq = (list.at(-1)?.seq ?? 100) + 1
      const userEv: REvent = { seq: nextSeq, ts: nextTs(), kind: "user", data: { text, via: "me" } }
      const replyEv: REvent = {
        seq: nextSeq + 1,
        ts: nextTs(),
        kind: "text",
        data: { role: "assistant", text: `收到，已按引用要求处理：「${text.slice(0, 120)}」。` },
      }
      const endEv: REvent = { seq: nextSeq + 2, ts: nextTs(), kind: "turn_end", data: { stopReason: "end_turn" } }
      list.push(userEv, replyEv, endEv)
      appendTranscript(sid, userEv)
      appendTranscript(sid, replyEv)
      appendTranscript(sid, endEv)
      return { ok: true }
    }

    api.supplement = async (id, text) => {
      const det = ITEM_DETAILS[id]
      if (det) {
        det.timeline.push({ id: det.timeline.length + 1, ts: nextTs(), actor: "me", kind: "me", text, session_id: null })
        void qc.invalidateQueries({ queryKey: ["detail", scopeKey(), "item", id] })
      }
      return { ok: true }
    }

    api.decide = async (decId, choice, text) => {
      const dec = DECISION_LIST[decId]
      if (dec) {
        const updated: DecisionView = { ...dec, status: "resolved", resolved: nextTs(), result: { choice, text } }
        DECISION_LIST[decId] = updated
        applyPatch({ type: "patch", ws: "default", rev: 99, ops: [{ type: "decision", op: "upsert", id: decId, view: updated }] })
      }
      return fixtureDecisionAnswer({ id: decId, kind: dec?.kind ?? "ask", subject_type: dec?.subject_type ?? "item", result: { choice, text } })
    }

    api.itemAction = async () => ({ ok: true })
    api.patchItem = async () => ({ ok: true })
    api.cancel = async () => ({ ok: true })

    approvalApi.sessionMode = async (): Promise<SessionPermissionView> => ({
      policy: "auto",
      status: "applied",
      target: "acceptEdits",
      native_id: "acceptEdits",
      applied: "acceptEdits",
      desired: null,
      refused: null,
      unknown: false,
      released: false,
    })
    todosApi.list = async () => ({ todos: [] })
    calendarApi.sources = async () => []
    calendarApi.events = async () => ({
      range: { from: "2026-01-15", to: "2026-01-15", tz: "UTC", from_ms: mins(600), to_ms: mins(-600) },
      events: [],
      calendars: [],
    })

    stats.item = async (id): Promise<ItemDetail> => {
      const isGit = id === "MOCK-1"
      const u = isGit ? makeUsage(24_000, 3_200, 180_000, 0.24) : makeUsage(21_000, 4_100, 150_000, 0.28)
      return {
        item_id: id,
        no: isGit ? 1 : 2,
        title: isGit ? "Demo 限流器滑动窗口改造" : "Demo 产品方案与演示材料",
        status: "run",
        facts: emptyFacts(isGit ? 3 : 2, mins(isGit ? 65 : 75), isGit ? 240_000 : 280_000, isGit ? 60_000 : 0),
        usage: u,
        age_ms: isGit ? 3_900_000 : 4_500_000,
      }
    }
    stats.session = async (sid) => ({
      session_id: sid,
      turns: sid === "ses_a2" ? 2 : 1,
      usage: makeUsage(12_000, 1_800, 90_000, 0.12),
    })
  }

  resetTranscripts()
  resetViews()
  qc.setQueryData(["device-inventory"], devices)
  qc.setQueryData(["tag-uses", scopeKey()], { tags: [], uses: {} })
  qc.setQueryData(["notifications", scopeKey()], [])
  setRuntimes(runtimes)

  applyPatch({
    type: "patch",
    ws: "default",
    rev: 1,
    ops: [
      ...Object.values(ITEM_VIEWS).map((view) => ({ type: "item" as const, op: "upsert" as const, id: view.id, view })),
      ...Object.values(SESSION_LIST).map((view) => ({ type: "session" as const, op: "upsert" as const, id: view.id, view })),
      ...Object.values(DECISION_LIST).map((view) => ({ type: "decision" as const, op: "upsert" as const, id: view.id, view })),
    ],
  })

  void refresh()
}

export function updateSeededEditingTranscript(editing: boolean, withDecision = false) {
  buildSeedData(editing, withDecision)
  for (const sid of ["ses_a2", "ses_b2"]) {
    const list = TRANSCRIPTS[sid]
    const last = list?.at(-1)
    if (last) {
      const nextSeq = last.seq + 1
      const stepEv: REvent = {
        seq: nextSeq,
        ts: nextTs(),
        kind: "tool",
        data: {
          tool: {
            id: "t_live_" + nextSeq,
            origin: "harness",
            phase: "running",
            ...(editing
              ? {
                  name: "Edit",
                  category: "edit",
                  title: sid === "ses_a2" ? "Edit src/limiter/window.rs" : "Edit outputs/demo-prototype.html",
                  target: sid === "ses_a2" ? "src/limiter/window.rs" : "outputs/demo-prototype.html",
                }
              : {
                  name: "Bash",
                  category: "exec",
                  title: sid === "ses_a2" ? "cargo test -p demo-app -- window" : "python3 scripts/calc.py",
                  target: sid === "ses_a2" ? "cargo test -p demo-app -- window" : "python3 scripts/calc.py",
                  action: {
                    type: "exec",
                    command: sid === "ses_a2" ? "cargo test -p demo-app -- window" : "python3 scripts/calc.py",
                  },
                }),
          },
        },
      }
      list.push(stepEv)
      appendTranscript(sid, stepEv)
    }
  }
  applyPatch({
    type: "patch",
    ws: "default",
    rev: nextTs(),
    ops: [
      ...Object.values(SESSION_LIST).map((view) => ({ type: "session" as const, op: "upsert" as const, id: view.id, view })),
      ...(withDecision && DECISION_LIST.dec_mock1
        ? [{ type: "decision" as const, op: "upsert" as const, id: DECISION_LIST.dec_mock1.id, view: DECISION_LIST.dec_mock1 }]
        : [{ type: "decision" as const, op: "remove" as const, id: "dec_mock1" }]),
    ],
  })
}
