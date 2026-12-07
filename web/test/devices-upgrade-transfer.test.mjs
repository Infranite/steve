import assert from "node:assert/strict"
import { test } from "node:test"
import {
  canCancelUpgradePhase,
  canResumeCancelledUpgrade,
  canResumeUpgradeFailure,
  formatUpgradeRateLimit,
  nodeAlerts,
  nodeStatus,
  statusText,
  upgradeCard,
  upgradeFailureReason,
  upgradeFailureTitle,
  upgradeInitiatorText,
  upgradeRetryHint,
  upgradeTransferSummary,
} from "../src/device-model.ts"

const i18n = (await import("../src/i18n/index.ts")).default
const inLang = async (lng, fn) => {
  await i18n.changeLanguage(lng)
  try {
    return fn()
  } finally {
    await i18n.changeLanguage("zh-CN")
  }
}
const MB = 1024 * 1024

test("upgrade transfer renders bytes, speed, percent, path, and unpack state in zh-CN and en", async () => {
  await i18n.loadLanguages(["zh-CN", "en"])

  assert.equal(upgradeTransferSummary(null), null)
  assert.equal(upgradeTransferSummary(undefined), null)

  const active = upgradeTransferSummary(
    { done: 41.2 * MB, total: 93 * MB, rate: 2.1 * MB, last_byte_at: 1000, path: "http", restarts: 1 },
  )
  assert.equal(active.line, "41.2 MB / 93.0 MB · 2.1 MB/s")
  assert.equal(active.percent, 44)
  assert.equal(active.unpacking, false)
  assert.equal(active.via, "经 HTTP")
  assert.equal(active.restarts, 1)

  await inLang("en", () => {
    const activeEn = upgradeTransferSummary(
      { done: 41.2 * MB, total: 93 * MB, rate: null, last_byte_at: 1000, path: "link", restarts: 2 },
    )
    assert.equal(activeEn.line, "41.2 MB / 93.0 MB")
    assert.equal(activeEn.via, "via link")
    assert.equal(activeEn.restarts, 2)

    const unpacking = upgradeTransferSummary(
      { done: 93 * MB, total: 93 * MB, rate: null, last_byte_at: 2000, path: "http", restarts: 0 },
    )
    assert.equal(unpacking.percent, 100)
    assert.equal(unpacking.unpacking, true)

    const waiting = upgradeTransferSummary(
      { done: 0, total: 93 * MB, rate: null, last_byte_at: null, path: null, restarts: 0 },
    )
    assert.equal(waiting.waiting, true)
    assert.equal(waiting.percent, 0)
    assert.ok(waiting.line.length > 0)
  })
})

const NOW = Date.UTC(2026, 11, 6, 12)
const makeView = (latest) => ({
  id: "n-1",
  name: "Remote laptop",
  local: false,
  state: "active",
  linked: true,
  paused: false,
  running: 0,
  waiting: 0,
  max: 8,
  version: "0.24.0",
  node: {
    node_id: "n-1",
    name: "Remote laptop",
    fingerprint: "9E3F5A07",
    state: "active",
    linked: true,
    local: false,
    upgrade: {
      build: { version: "0.24.0", commit: "a".repeat(40), target: "aarch64-apple-darwin" },
      policy: "notify",
      can: true,
      reason: "outdated",
      latest,
    },
  },
})

test("pre-switch staging failure is distinguished from post-switch rollback and never says rolled back", async () => {
  await i18n.loadLanguages(["zh-CN", "en"])

  const stagingRun = {
    operation_id: "nup_stage_fail",
    version: "0.25.0",
    from_version: "0.24.0",
    phase: "failed",
    error: "served 41.2 MB of 93.0 MB via HTTP; no new progress for 10 min",
    failure: {
      step: "staging",
      code: "stage_stall",
      switched: false,
      path: "http",
      done: Math.round(41.2 * MB),
      total: 93 * MB,
      duration_ms: 10 * 60_000,
    },
    requested_by: "usr_owner",
    requested_by_self: true,
    force: false,
    created: NOW - 12 * 60_000,
    updated: NOW - 5_000,
  }
  const vStage = makeView(stagingRun)
  const st = nodeStatus(vStage, "0.25.0")
  assert.equal(st.kind, "upgradeFailed")
  assert.equal(st.tone, "bad")
  assert.equal(st.failureStep, "staging")

  const card = upgradeCard(vStage, "0.25.0")
  assert.equal(card.kind, "failed")
  assert.equal(card.rolledBack, false)
  assert.deepEqual(card.steps, ["done", "bad", "todo", "todo", "todo"])

  const alerts = nodeAlerts(vStage, "0.25.0", NOW)
  assert.equal(alerts[0].kind, "upgradeFailed")
  assert.doesNotMatch(alerts[0].text, /回滚|自动回到|rolled back|went back/i)

  const zhStatus = statusText(st, NOW)
  assert.doesNotMatch(zhStatus, /回滚/)
  const zhTitle = upgradeFailureTitle(stagingRun, "0.24.0")
  assert.match(zhTitle, /下载.*0\.25\.0.*未完成.*(?:未|没有)切换.*0\.24\.0/)
  assert.doesNotMatch(zhTitle, /回滚|自动回到/)

  await inLang("en", () => {
    const enTitle = upgradeFailureTitle(stagingRun, "0.24.0")
    assert.match(enTitle, /0\.25\.0/)
    assert.match(enTitle, /0\.24\.0/)
    assert.doesNotMatch(enTitle, /rolled back|went back/i)
    assert.doesNotMatch(statusText(st, NOW), /rolled back/i)
  })

  const rolledRun = {
    operation_id: "nup_rb",
    version: "0.25.0",
    from_version: "0.24.0",
    phase: "rolled_back",
    error: "the new release did not link",
    failure: {
      step: "linking",
      code: "rollback_failed_health",
      switched: true,
    },
    requested_by: "usr_alice",
    requested_by_self: false,
    requested_by_name: "Alice",
    force: false,
    created: NOW - 12 * 60_000,
    updated: NOW - 5_000,
  }
  const vRb = makeView(rolledRun)
  assert.equal(nodeStatus(vRb, "0.25.0").kind, "rolledBack")
  const rbCard = upgradeCard(vRb, "0.25.0")
  assert.equal(rbCard.kind, "failed")
  assert.equal(rbCard.rolledBack, true)
  assert.deepEqual(rbCard.steps, ["done", "done", "done", "bad", "back"])
  assert.match(upgradeFailureTitle(rolledRun, "0.24.0"), /已自动回到 0\.24\.0/)
  await inLang("en", () => {
    assert.match(upgradeFailureTitle(rolledRun, "0.24.0"), /went back to 0\.24\.0/i)
  })

  // An unknown phase must have its own unknown-outcome title and status, never claiming "not switched".
  const unknownRun = {
    operation_id: "nup_unk",
    version: "0.25.0",
    from_version: "0.24.0",
    phase: "unknown",
    error: "the node did not say how the switch ended",
    failure: {
      step: "switching",
      code: "switch_unknown",
      switched: false,
    },
    requested_by: "usr_alice",
    requested_by_self: false,
    requested_by_name: "Alice",
    force: false,
    created: NOW - 12 * 60_000,
    updated: NOW - 5_000,
  }
  const vUnknown = makeView(unknownRun)
  const unkStatus = nodeStatus(vUnknown, "0.25.0")
  assert.equal(unkStatus.kind, "upgradeFailed")
  assert.equal(statusText(unkStatus, NOW), "升级结果不明")
  const unkTitleZh = upgradeFailureTitle(unknownRun, "0.24.0")
  assert.match(unkTitleZh, /结果不明.*核对实际版本/)
  assert.doesNotMatch(unkTitleZh, /没有切换|未切换|仍在 0\.24\.0/)
  const unkAlerts = nodeAlerts(vUnknown, "0.25.0", NOW)
  assert.equal(unkAlerts[0].kind, "upgradeFailed")
  assert.doesNotMatch(unkAlerts[0].text, /没有切换|未切换|仍在 0\.24\.0/)
  await inLang("en", () => {
    assert.equal(statusText(unkStatus, NOW), "Upgrade outcome unknown")
    const unkTitleEn = upgradeFailureTitle(unknownRun, "0.24.0")
    assert.match(unkTitleEn, /unknown.*actual version/i)
    assert.doesNotMatch(unkTitleEn, /nothing switched|not switched|still on 0\.24\.0/i)
  })
})

test("structured upgrade failures format into localized prose in zh-CN and en", async () => {
  await i18n.loadLanguages(["zh-CN", "en"])

  assert.equal(upgradeFailureReason(null), null)
  assert.equal(upgradeFailureReason(undefined), null)

  const cases = [
    [
      { step: "staging", code: "stage_stall", switched: false, path: "http", done: Math.round(41.2 * MB), total: 93 * MB, duration_ms: 10 * 60_000 },
      /^传输在 41\.2 MB \/ 93\.0 MB 处停滞（经 HTTP），超过 10 分钟未收到新数据。$/,
      /Transfer via HTTP stalled at 41\.2 MB of 93\.0 MB with no new data for 10 min\./,
    ],
    [
      { step: "staging", code: "stage_stall", switched: false, path: "link", done: Math.round(41.2 * MB), total: 93 * MB, duration_ms: 10 * 60_000 },
      /^传输在 41\.2 MB \/ 93\.0 MB 处停滞（经连接），超过 10 分钟未收到新数据。$/,
      /Transfer via link stalled at 41\.2 MB of 93\.0 MB with no new data for 10 min\./,
    ],
    [
      { step: "staging", code: "stage_stall", switched: false, done: 0, total: 93 * MB, duration_ms: 10 * 60_000 },
      /^下载在 0 B \/ 93\.0 MB 处停滞，超过 10 分钟未收到新数据。$/,
      /0 B of 93\.0 MB with no new data for 10 min\./,
    ],
    [
      { step: "staging", code: "unpack_timeout", switched: false, path: "http", done: 93 * MB, total: 93 * MB, duration_ms: 10 * 60_000 },
      /^已传完 93\.0 MB（经 HTTP），但超过 10 分钟未收到节点进展或解包完成报告。$/,
      /93\.0 MB via HTTP.*unpack confirmation.*10 min\./,
    ],
    [
      { step: "staging", code: "unpack_timeout", switched: false, done: 93 * MB, total: 93 * MB, duration_ms: 10 * 60_000 },
      /^已传完 93\.0 MB，但超过 10 分钟未收到节点进展或解包完成报告。$/,
      /93\.0 MB.*unpack confirmation.*10 min\./,
    ],
    [
      { step: "staging", code: "download_stall", switched: false, path: "http", offset: 12 * MB, total: 93 * MB, duration_ms: 90_000 },
      /^节点下载在 12\.0 MB \/ 93\.0 MB 偏移处停滞（经 HTTP），超过 1 分 30 秒无新进展。$/,
      /via HTTP stalled at offset 12\.0 MB of 93\.0 MB for 1 min 30 sec\.$/,
    ],
    [
      { step: "staging", code: "download_stall", switched: false, path: "http", offset: 0, total: 93 * MB, duration_ms: 600_000, transient_error: "tunnel_failed" },
      /无法建立 tailcat 隧道/,
      /last error: could not open the tailcat tunnel/,
    ],
    [
      { step: "staging", code: "download_stall", switched: false, offset: 0, total: 93 * MB, duration_ms: 600_000, transient_error: "tls_error" },
      /TLS 校验失败/,
      /last error: TLS verification failed/,
    ],
    [
      { step: "staging", code: "download_stall", switched: false, path: "http", offset: 4 * MB, total: 93 * MB, duration_ms: 600_000, transient_error: "server_error" },
      /Hub 返回服务端错误/,
      /last error: Hub returned a server error/,
    ],
    [
      { step: "staging", code: "download_stall", switched: false, path: "http", offset: 4 * MB, total: 93 * MB, duration_ms: 90_000, transient_error: "unknown" },
      /^节点下载在 4\.0 MB \/ 93\.0 MB 偏移处停滞（经 HTTP），超过 1 分 30 秒无新进展。$/,
      /via HTTP stalled at offset 4\.0 MB of 93\.0 MB for 1 min 30 sec\.$/,
    ],
    [
      { step: "staging", code: "download_failed", switched: false, offset: 4 * MB, total: 93 * MB },
      /4\.0 MB.*93\.0 MB/,
      /4\.0 MB.*93\.0 MB/,
    ],
    [
      { step: "staging", code: "clock_skew", switched: false, path: "http", offset: 0, total: 93 * MB, skew_ms: 420_000 },
      /^节点时钟与 Hub 相差 7 分钟，下载请求被拒绝。$/,
      /^The Node's clock differs from the Hub's by 7 min, so the download request was rejected\.$/,
    ],
    [
      { step: "staging", code: "clock_skew", switched: false, path: "http", offset: 1024, total: 93 * MB, skew_ms: -420_000 },
      /^节点时钟与 Hub 相差 7 分钟，下载请求被拒绝。$/,
      /^The Node's clock differs from the Hub's by 7 min, so the download request was rejected\.$/,
    ],
    [
      { step: "staging", code: "clock_skew", switched: false, offset: 0, total: 93 * MB },
      /^节点时钟与 Hub 偏差过大，下载请求被拒绝。$/,
      /clock differs too much/i,
    ],
    [
      { step: "staging", code: "auth_refused", switched: false, path: "http", offset: 0, total: 93 * MB },
      /^Hub 拒绝了节点的升级下载认证请求。$/,
      /rejected the Node's authentication/i,
    ],
    [
      { step: "staging", code: "stage_conflict", switched: false, path: "http", offset: 12 * MB, total: 93 * MB },
      /^此次升级在 Hub 上已离开下载阶段（可能已取消或被新升级替代）。$/,
      /no longer in the download stage on the Hub/i,
    ],
    [
      { step: "staging", code: "redirect_refused", switched: false, path: "http", offset: 0, total: 93 * MB },
      /^配对的 Hub 返回了意外的 HTTP 重定向，节点已拒绝跳转。$/,
      /unexpected HTTP redirect/i,
    ],
    [
      { step: "staging", code: "local_storage", switched: false, path: "http", offset: 12 * MB, total: 93 * MB },
      /^节点无法读写本地存储中的升级临时文件（请检查磁盘空间和权限）。$/,
      /local storage/i,
    ],
    [
      { step: "staging", code: "checksum_mismatch", switched: false, expected_sha256: "0123456789abcdef0000", actual_sha256: "fedcba98765432100000" },
      /0123456789ab.*fedcba987654/,
      /0123456789ab.*fedcba987654/,
    ],
    [
      { step: "staging", code: "size_mismatch", switched: false, done: 10 * MB, total: 93 * MB },
      /10\.0 MB.*93\.0 MB/,
      /10\.0 MB.*93\.0 MB/,
    ],
    [
      { step: "staging", code: "unpack_failed", switched: false },
      /校验或解包/,
      /verify or unpack/i,
    ],
    [
      { step: "draining", code: "drain_timeout", switched: false, running_turns: 1, duration_ms: 1800 * 1000 },
      /^等待 30 分钟后仍有 1 个运行中的回合未结束/,
      /1 turn was still running after 30 min/,
    ],
    [
      { step: "draining", code: "drain_timeout", switched: false, running_turns: 3, duration_ms: 1800 * 1000 },
      /^等待 30 分钟后仍有 3 个运行中的回合未结束/,
      /3 turns were still running after 30 min/,
    ],
    [
      { step: "linking", code: "rolled_back", switched: true },
      /切换后新版本没有正常运行，节点已退回原版本/,
      /did not run healthy.*previous release/i,
    ],
    [
      { step: "linking", code: "rollback_failed_health", switched: true },
      /重新连上 Hub/,
      /reconnect to the Hub/i,
    ],
    [
      { step: "preparing", code: "prepare_failed", switched: false },
      /准备/,
      /prepare/i,
    ],
    [
      { step: "staging", code: "stage_refused", switched: false },
      /拒绝接收/,
      /refused to stage/i,
    ],
    [
      { step: "switching", code: "switch_refused", switched: false },
      /拒绝切换/,
      /refused to switch/i,
    ],
    [
      { step: "switching", code: "switch_unknown", switched: false },
      /没有确认/,
      /did not confirm/i,
    ],
    [
      { step: "staging", code: "hub_restarted", switched: false },
      /Hub 发生重启/,
      /Hub restarted/i,
    ],
    [
      { step: "switching", code: "hub_restarted_unknown", switched: false },
      /Hub 发生重启/,
      /Hub restarted/i,
    ],
    [
      { step: "staging", code: "node_failed", switched: false },
      /节点.*阶段报告失败/,
      /Node reported.*"Download and check"/i,
    ],
    [
      { step: "unknown", code: "unknown", switched: false },
      /节点在「未知步骤」阶段出现未知错误/,
      /unknown error during "Unknown step"/,
    ],
  ]

  for (const [failure, zhPat, enPat] of cases) {
    assert.match(upgradeFailureReason(failure), zhPat, `zh mismatch for ${failure.code}`)
    await inLang("en", () => {
      assert.match(upgradeFailureReason(failure), enPat, `en mismatch for ${failure.code}`)
    })
  }

  for (const code of ["clock_skew", "auth_refused", "stage_conflict", "redirect_refused", "local_storage"]) {
    const failure = { step: "staging", code, switched: false, path: "http", offset: 12 * MB, total: 93 * MB, skew_ms: 420_000 }
    assert.doesNotMatch(upgradeFailureReason(failure), /偏移|offset/i, `zh leaked offset for ${code}`)
    await inLang("en", () => {
      assert.doesNotMatch(upgradeFailureReason(failure), /偏移|offset/i, `en leaked offset for ${code}`)
    })
  }
})

test("upgradeInitiatorText uses strictly server-supplied requester fields", async () => {
  await i18n.loadLanguages(["zh-CN", "en"])

  assert.equal(upgradeInitiatorText({ requested_by: "hub" }), "由 Hub 自动发起")
  assert.equal(upgradeInitiatorText({ requested_by: "usr_1", requested_by_self: true }), "由你发起")
  assert.equal(
    upgradeInitiatorText({ requested_by: "usr_2", requested_by_self: false, requested_by_name: "Alice" }),
    "发起人：Alice",
  )
  assert.equal(
    upgradeInitiatorText({ requested_by: "usr_3", requested_by_self: false, requested_by_name: "张三" }),
    "发起人：张三",
  )
  // Legacy `"owner"` or unresolved raw user ID without `requested_by_self` / `requested_by_name` falls back to unknown.
  assert.equal(upgradeInitiatorText({ requested_by: "owner" }), "由未知发起人发起")
  assert.equal(upgradeInitiatorText({ requested_by: "usr_99", requested_by_self: false }), "由未知发起人发起")
  assert.doesNotMatch(upgradeInitiatorText({ requested_by: "usr_99" }), /usr_99|owner/)

  await inLang("en", () => {
    assert.equal(upgradeInitiatorText({ requested_by: "hub" }), "started by the Hub (automatic)")
    assert.equal(upgradeInitiatorText({ requested_by: "usr_1", requested_by_self: true }), "started by you")
    assert.equal(
      upgradeInitiatorText({ requested_by: "usr_2", requested_by_self: false, requested_by_name: "Alice" }),
      "started by Alice",
    )
    assert.equal(upgradeInitiatorText({ requested_by: "owner" }), "started by an unknown user")
    assert.equal(upgradeInitiatorText({ requested_by: "usr_99" }), "started by an unknown user")
  })
})

test("cancel eligibility, rate-limit formatting, retry hints, and cancelled outdated cards", async () => {
  await i18n.loadLanguages(["zh-CN", "en"])

  for (const phase of ["preparing", "staging", "staged", "draining"]) {
    assert.equal(canCancelUpgradePhase(phase), true, `${phase} should be cancellable`)
  }
  for (const phase of ["switching", "succeeded", "failed", "rolled_back", "abandoned", "unknown", null, undefined]) {
    assert.equal(canCancelUpgradePhase(phase), false, `${String(phase)} should not be cancellable`)
  }

  assert.equal(formatUpgradeRateLimit(null), "不限速")
  assert.equal(formatUpgradeRateLimit(undefined), "不限速")
  assert.equal(formatUpgradeRateLimit(0), "不限速")
  assert.equal(formatUpgradeRateLimit(512 * 1024), "512 KB/s")
  assert.equal(formatUpgradeRateLimit(2 * MB), "2.0 MB/s")
  await inLang("en", () => {
    assert.equal(formatUpgradeRateLimit(null), "Unlimited")
    assert.equal(formatUpgradeRateLimit(512 * 1024), "512 KB/s")
    assert.equal(formatUpgradeRateLimit(2 * MB), "2.0 MB/s")
  })

  assert.equal(upgradeRetryHint(null), "自动升级不会对同一版本重试。")
  assert.equal(
    upgradeRetryHint({ policy: "auto", auto_retry: { attempts: 1, max_attempts: 3, will_retry: true } }),
    "将在下次检查时自动重试（第 2/3 次尝试）。",
  )
  assert.equal(
    upgradeRetryHint({ policy: "auto", auto_retry: { attempts: 3, max_attempts: 3, will_retry: false } }),
    "同一版本已尝试 3 次，不再自动重试；可点击下方手动重试。",
  )
  assert.equal(
    upgradeRetryHint({ policy: "notify", auto_retry: { attempts: 3, max_attempts: 3, will_retry: false } }),
    "自动升级不会对同一版本重试。",
  )
  await inLang("en", () => {
    assert.equal(upgradeRetryHint(undefined), "An automatic upgrade is not tried again for the same version.")
    assert.equal(
      upgradeRetryHint({ policy: "auto", auto_retry: { attempts: 1, max_attempts: 3, will_retry: true } }),
      "Automatic retry will resume on the next check (attempt 2/3).",
    )
    assert.equal(
      upgradeRetryHint({ policy: "auto", auto_retry: { attempts: 3, max_attempts: 3, will_retry: false } }),
      "Automatic retries stopped after 3 attempts; you can still retry manually below.",
    )
    assert.equal(
      upgradeRetryHint({ policy: "notify", auto_retry: { attempts: 3, max_attempts: 3, will_retry: false } }),
      "An automatic upgrade is not tried again for the same version.",
    )
  })

  const cancelledRun = {
    operation_id: "nup_cancel",
    version: "0.25.0",
    from_version: "0.24.0",
    phase: "abandoned",
    error: null,
    requested_by: "usr_1",
    force: false,
    created: NOW - 60_000,
    updated: NOW - 10_000,
  }
  const matchCard = upgradeCard(makeView(cancelledRun), "0.25.0")
  assert.equal(matchCard.kind, "outdated")
  if (matchCard.kind === "outdated") {
    assert.equal(matchCard.lastCancelled?.operation_id, "nup_cancel")
  }
  const newerTargetCard = upgradeCard(makeView(cancelledRun), "0.26.0")
  assert.equal(newerTargetCard.kind, "outdated")
  if (newerTargetCard.kind === "outdated") {
    assert.equal(newerTargetCard.lastCancelled, undefined)
  }

  // Resume hints use a strict allowlist on failed staging runs and require cancelled_from === "staging".
  for (const code of ["stage_stall", "download_stall", "stage_conflict"]) {
    assert.equal(canResumeUpgradeFailure({ step: "staging", code, switched: false }), true)
  }
  for (const code of [
    "unpack_failed",
    "unpack_timeout",
    "checksum_mismatch",
    "size_mismatch",
    "stage_refused",
    "auth_refused",
    "clock_skew",
    "redirect_refused",
    "local_storage",
    "download_failed",
    "unknown",
  ]) {
    assert.equal(canResumeUpgradeFailure({ step: "staging", code, switched: false }), false, code)
  }
  assert.equal(canResumeUpgradeFailure({ step: "draining", code: "drain_timeout", switched: false }), false)
  assert.equal(canResumeUpgradeFailure({ step: "draining", code: "stage_stall", switched: false }), false)
  assert.equal(canResumeUpgradeFailure(null), false)
  assert.equal(canResumeUpgradeFailure(undefined), false)

  assert.equal(canResumeCancelledUpgrade({ phase: "abandoned", cancelled_from: "staging" }), true)
  for (const cancelled_from of ["draining", "staged", "preparing", null, undefined]) {
    assert.equal(canResumeCancelledUpgrade({ phase: "abandoned", cancelled_from }), false, String(cancelled_from))
  }
  assert.equal(canResumeCancelledUpgrade({ phase: "failed", cancelled_from: "staging" }), false)
})
