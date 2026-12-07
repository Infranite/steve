import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })

const RAW_ENUMS = [
  "auth_failed",
  "repo_not_found",
  "dir_missing",
  "outside_roots",
  "node_exec_disabled",
  "node_offline",
  "node_unauthorized",
  "git_unavailable",
  "network_error",
  "timeout",
  "remote_missing",
  "unsupported_node",
  "invalid_target",
]

try {
  for (const width of [1440, 390]) {
    for (const theme of ["light", "dark"]) {
      const page = await browser.newPage({
        locale: "zh-CN",
        viewport: { width, height: 900 },
        reducedMotion: "reduce",
        colorScheme: theme,
      })
      const errors = []
      page.on("pageerror", (e) => errors.push(e.message))
      page.on("console", (msg) => {
        if (msg.type() === "error") errors.push(msg.text())
      })

      await page.route("**/*", (route) => {
        const u = new URL(route.request().url())
        if (u.origin !== new URL(base).origin) return route.abort()
        if (u.pathname.startsWith("/api/")) return route.fulfill({ status: 503, json: { error: "fixture" } })
        return route.continue()
      })

      await page.goto(`${base}/test/fixtures/project-node-decisions.html${theme === "dark" ? "?dark" : ""}`)
      await page.locator('[data-decision-id="dec_pn_proposal"]').waitFor()
      await page.locator('[data-decision-id="dec_pn_alert_auth"]').waitFor()

      const metrics = await page.evaluate(() => ({
        scrollWidth: document.documentElement.scrollWidth,
        clientWidth: document.documentElement.clientWidth,
        bodyText: document.body.innerText,
      }))
      assert.ok(
        metrics.scrollWidth <= metrics.clientWidth,
        `no horizontal overflow at width=${width}, theme=${theme}: ${metrics.scrollWidth} > ${metrics.clientWidth}`,
      )
      for (const raw of RAW_ENUMS) {
        assert.ok(
          !metrics.bodyText.includes(raw),
          `raw enum ${raw} must not render in visible copy at ${width}/${theme}: ${metrics.bodyText}`,
        )
      }
      assert.ok(
        !metrics.bodyText.includes("Hub"),
        `hardcoded Hub node label must not leak in visible copy at ${width}/${theme}`,
      )
      assert.ok(metrics.bodyText.includes("本机"), "local node must render localized 本机")

      const proposalCard = page.locator('[data-decision-id="dec_pn_proposal"]')
      assert.equal(await proposalCard.locator("[data-binding-mode='directory']").count(), 1)
      assert.equal(
        await proposalCard.locator("[data-binding-path]").innerText(),
        "/srv/workspaces/monorepo/services/long-service-package-name-for-wrap-check",
      )
      assert.ok(
        (await proposalCard.locator("[data-binding-reason]").innerText()).includes("local monorepo checkout"),
      )
      assert.ok(
        (await proposalCard.locator("[data-binding-last-error]").innerText()).includes("超出允许的工作空间目录范围"),
      )

      const authAlert = page.locator('[data-decision-id="dec_pn_alert_auth"]')
      assert.equal(await authAlert.locator("[data-alert-mode='directory']").count(), 1)
      assert.equal(
        await authAlert.locator("[data-alert-path]").innerText(),
        "/srv/workspaces/monorepo/services/payments",
      )
      assert.ok(
        (await authAlert.locator("[data-alert-reason]").innerText()).includes("认证失败或权限不足"),
      )

      const unauthAlert = page.locator('[data-decision-id="dec_pn_alert_unauth"]')
      assert.ok((await unauthAlert.innerText()).includes("已暂停或未授权"))

      const outdatedAlert = page.locator('[data-decision-id="dec_pn_alert_outdated"]')
      assert.ok((await outdatedAlert.innerText()).includes("版本较旧"))

      const driftAlert = page.locator('[data-decision-id="dec_pn_alert_drift"]')
      assert.ok((await driftAlert.locator("[data-alert-reason]").innerText()).includes("目录路径已变化或目标无效"))

      await proposalCard.locator('[data-option="confirm"]').click()
      await authAlert.locator('[data-fail="recheck"]').click()
      const recorded = await page.evaluate(() => window.__calls)
      assert.deepEqual(
        recorded.map((c) => ({ id: c.id, choice: c.choice })),
        [
          { id: "dec_pn_proposal", choice: "confirm" },
          { id: "dec_pn_alert_auth", choice: "recheck" },
        ],
      )

      if (shots) {
        await page.screenshot({ path: `${shots}/project-node-decisions-${width}-${theme}.png`, fullPage: true })
      }
      assert.deepEqual(errors, [], `unexpected console/page errors at ${width}/${theme}: ${errors.join("; ")}`)
      await page.close()
    }
  }
} finally {
  await browser.close()
}
