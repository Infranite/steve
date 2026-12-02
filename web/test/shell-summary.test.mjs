import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { runInNewContext } from "node:vm"
import ts from "typescript"

const src = readFileSync(new URL("../src/thread/shell-summary.ts", import.meta.url), "utf8")
const compiled = ts.transpileModule(src, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 },
}).outputText

const mod = {}
runInNewContext(compiled, { exports: mod })
const {
  MAX_SHELL_UNWRAP_DEPTH,
  foldPathValue,
  summarizeShellCommand,
  tokenizePosixShell,
} = mod

test("tokenizePosixShell handles single quotes, double quotes, escapes, line continuations, and operators", () => {
  const tokens = structuredClone(tokenizePosixShell(`FOO="hello \\"world\\"" 'a && b' cmd\\ name && echo ok | cat;`))
  assert.deepEqual(tokens, [
    { kind: "word", value: 'FOO=hello "world"', quote: "mixed" },
    { kind: "word", value: "a && b", quote: "single" },
    { kind: "word", value: "cmd name", quote: "none" },
    { kind: "op", op: "&&" },
    { kind: "word", value: "echo", quote: "none" },
    { kind: "word", value: "ok", quote: "none" },
    { kind: "op", op: "|" },
    { kind: "word", value: "cat", quote: "none" },
    { kind: "op", op: ";" },
  ])

  // Unclosed quotes and line continuations do not throw
  const continued = structuredClone(tokenizePosixShell("cargo test \\\n  --locked 'unterminated"))
  assert.deepEqual(continued, [
    { kind: "word", value: "cargo", quote: "none" },
    { kind: "word", value: "test", quote: "none" },
    { kind: "word", value: "--locked", quote: "none" },
    { kind: "word", value: "unterminated", quote: "single" },
  ])
})

test("summarizeShellCommand strips screenshot BRAIN env prefix and folds home/.steve paths", () => {
  const cmd = 'BRAIN="/Users/user/.steve/data/node/state/default-37a8eec1/usr_9ed10/bot_7bb68/antigravity/brain" ls -la "$BRAIN"'
  const res = summarizeShellCommand(cmd)
  assert.equal(res.summary, 'ls -la "$BRAIN"')
  assert.equal(res.foldedFull, 'BRAIN="~/.steve/data/…/brain" ls -la "$BRAIN"')
})

test("summarizeShellCommand strips ulimit bootstrap prefix from screenshot cargo test command", () => {
  const cmd = "ulimit -n 8192 && cargo +1.99.1 test --locked --manifest-path hub-rs/Cargo.toml -p steve-core -- --test-threads=8 && cargo +1.99.1 test --locked -p steve-hub"
  const res = summarizeShellCommand(cmd)
  assert.equal(
    res.summary,
    "cargo +1.99.1 test --locked --manifest-path hub-rs/Cargo.toml -p steve-core -- --test-threads=8",
  )
  assert.equal(res.foldedFull, cmd)
})

test("summarizeShellCommand skips env/export/cd/set, unwraps shell wrappers, and preserves all variable values verbatim", () => {
  const cmd = `cd /Users/user/work/steve && export RUST_LOG=info && set -euo pipefail && env -i API_TOKEN="tok-xyz" TOKEN_LIMIT=4000 PWD="/Users/user/work/steve" /bin/zsh -lc 'ulimit -n 4096 && /opt/homebrew/bin/python3 /home/example/.steve/worktrees/ST-325/web/src/thread/shell-summary.ts --check'`
  const res = summarizeShellCommand(cmd)
  assert.equal(res.summary, "python3 ~/.steve/worktrees/ST-325/…/shell-summary.ts --check")
  assert.ok(res.foldedFull.includes('API_TOKEN="tok-xyz"'))
  assert.ok(res.foldedFull.includes("TOKEN_LIMIT=4000"))
  assert.ok(res.foldedFull.includes('PWD="~/work/steve"'))
  assert.ok(res.foldedFull.includes("~/.steve/worktrees/ST-325/…/shell-summary.ts"))
  assert.ok(!res.foldedFull.includes("[REDACTED]"))

  const nestedWrapped = `BRAIN="/Users/user/.steve/data/node/state/default-1/brain" env -i API_TOKEN="val-1" /bin/zsh -lc 'export GITHUB_TOKEN=ghp_12345 && python3 /home/example/app.py'`
  const nestedRes = summarizeShellCommand(nestedWrapped)
  assert.equal(nestedRes.summary, "python3 ~/app.py")
  assert.ok(nestedRes.foldedFull.includes('API_TOKEN="val-1"'))
  assert.ok(nestedRes.foldedFull.includes("GITHUB_TOKEN=ghp_12345"))
  assert.ok(nestedRes.foldedFull.includes('BRAIN="~/.steve/data/…/brain"'))
  assert.ok(!nestedRes.foldedFull.includes("[REDACTED]"))
})

test("summarizeShellCommand bounds nested shell wrapper recursion at MAX_SHELL_UNWRAP_DEPTH", () => {
  let cmd = "echo inner"
  for (let i = 0; i < MAX_SHELL_UNWRAP_DEPTH + 2; i++) {
    cmd = `sh -c "${cmd.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`
  }
  const res = summarizeShellCommand(cmd)
  assert.ok(res.summary.startsWith("sh -c "), "recursion stops deterministically at MAX_SHELL_UNWRAP_DEPTH")
})

test("summarizeShellCommand keeps pipeline primary stages and falls back cleanly for env-only commands", () => {
  const piped = summarizeShellCommand("export NODE_ENV=test && cat /Users/user/logs/app.log | grep ERROR | head -n 5")
  assert.equal(piped.summary, "cat ~/logs/app.log | grep ERROR")

  const envOnly = summarizeShellCommand('BRAIN="/Users/user/.steve/data/node/state/default-37a8eec1/usr_aaa/brain" TOKEN_LIMIT=4000 API_KEY="val-abc"')
  assert.equal(envOnly.summary, 'BRAIN="~/.steve/data/…/brain" TOKEN_LIMIT=4000 API_KEY="val-abc"')
  assert.equal(envOnly.foldedFull, 'BRAIN="~/.steve/data/…/brain" TOKEN_LIMIT=4000 API_KEY="val-abc"')
})

test("foldPathValue folds macOS/Linux home and .steve paths without mangling URLs", () => {
  assert.equal(foldPathValue("/Users/user/project/src"), "~/project/src")
  assert.equal(foldPathValue("/home/example/.steve/data/node/state/default-1/brain"), "~/.steve/data/…/brain")
  assert.equal(foldPathValue("--cwd=/Users/user/.steve/worktrees/ST-325/hub-rs/crates/steve-core/lib.rs"), "--cwd=~/.steve/worktrees/ST-325/…/lib.rs")
  assert.equal(foldPathValue("https://api.example.com/Users/user/test?id=42&token=abc123"), "https://api.example.com/Users/user/test?id=42&token=abc123")
})

test("shell-summary.ts contains no regular expression literals or constructors", () => {
  const ast = ts.createSourceFile("shell-summary.ts", src, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS)
  const foundRegex = []
  const visit = (node) => {
    if (ts.isRegularExpressionLiteral(node)) foundRegex.push(node.text)
    if ((ts.isNewExpression(node) || ts.isCallExpression(node)) && ts.isIdentifier(node.expression) && node.expression.text === "RegExp") {
      foundRegex.push(node.getText(ast))
    }
    ts.forEachChild(node, visit)
  }
  visit(ast)
  assert.deepEqual(foundRegex, [], "shell-summary.ts must not use regular expressions")
})

test("summarizeShellCommand never masks URLs, tokens, headers, or env assignments", () => {
  const tokenCmd = 'curl -H "Authorization: Bearer tok_live_99" "https://api.example.com/docs/42?id=doc42&token=url_tok_42" TOKEN_LIMIT=4000 API_TOKEN=val123 WEBHOOK_SECRET=whsec_456 SIGNING_KEY=sig_789 OAUTH_TOKEN=oat_abc GITHUB_PAT=ghp_def WEBHOOK_URL=https://hooks.example.test/services/a'
  const tokenRes = summarizeShellCommand(tokenCmd)
  assert.equal(tokenRes.summary, tokenCmd)
  assert.equal(tokenRes.foldedFull, tokenCmd)
  assert.ok(!tokenRes.summary.includes("[REDACTED]"))
  assert.ok(!tokenRes.foldedFull.includes("[REDACTED]"))

  const envAndNested = `AUTH=auth_top TOKEN_LIMIT=4000 declare -x SIGNING=sig_top && sh -c 'python3 app.py API_TOKEN=nested_tok'`
  const envRes = summarizeShellCommand(envAndNested)
  assert.equal(envRes.foldedFull, envAndNested)
  assert.equal(envRes.summary, "python3 app.py API_TOKEN=nested_tok")
})

test("summarizeShellCommand folds paths in foldedFull while preserving multiline scripts and heredocs verbatim", () => {
  const deepStevePath = "cat /Users/user/.steve/data/node/state/runs/r42/output.log"
  const deepRes = summarizeShellCommand(deepStevePath)
  assert.equal(deepRes.summary, "cat ~/.steve/data/…/output.log")
  assert.equal(deepRes.foldedFull, "cat ~/.steve/data/…/output.log")

  const ifCmd = "if [ -f /Users/user/foo ]; then\n  # keep comment\n  echo ok\nfi"
  const ifRes = summarizeShellCommand(ifCmd)
  assert.equal(ifRes.summary, "if [ -f ~/foo ]")
  assert.equal(ifRes.foldedFull, "if [ -f ~/foo ]; then\n  # keep comment\n  echo ok\nfi")
  assert.ok(!ifRes.foldedFull.includes("then;"), "must never emit invalid then; syntax")

  const heredocCmd = "cat <<'EOF' > /Users/user/out.txt\nhello world\nEOF"
  const hdRes = summarizeShellCommand(heredocCmd)
  assert.equal(hdRes.summary, "cat <<'EOF' > ~/out.txt")
  assert.equal(hdRes.foldedFull, "cat <<'EOF' > ~/out.txt\nhello world\nEOF")

  const spacedHeredocCmd = "cat << 'EOF' > /Users/user/out.txt\nhello world\nEOF"
  const spacedHdRes = summarizeShellCommand(spacedHeredocCmd)
  assert.equal(spacedHdRes.summary, "cat << 'EOF' > ~/out.txt")
  assert.equal(spacedHdRes.foldedFull, "cat << 'EOF' > ~/out.txt\nhello world\nEOF")

  const stripTabsHeredoc = "cat <<-EOF > /Users/user/out.txt\n\tindented body\n\tEOF\npython3 script.py TOKEN_LIMIT=4000 API_TOKEN=val123"
  const tabRes = summarizeShellCommand(stripTabsHeredoc)
  assert.equal(tabRes.summary, "cat <<-EOF > ~/out.txt")
  assert.equal(tabRes.foldedFull, "cat <<-EOF > ~/out.txt\n\tindented body\n\tEOF\npython3 script.py TOKEN_LIMIT=4000 API_TOKEN=val123")

  const hereString = 'grep foo <<< "hello /Users/user/bar"'
  const hsRes = summarizeShellCommand(hereString)
  assert.equal(hsRes.foldedFull, hereString)
})

test("foldPathValue folds .steve and $STEVE_HOME paths without synthesizing $STEVE_HOME/.steve", () => {
  const cases = [
    ["/Users/user/.steve/data/node/state/runs/r42/output.log", "~/.steve/data/…/output.log"],
    ["/Users/user/work/repo/.steve/worktrees/wt1/src/a/b.ts", "~/work/repo/.steve/worktrees/wt1/…/b.ts"],
    ["/var/lib/steve/.steve/data/node/state/foo.json", "/var/lib/steve/.steve/data/…/foo.json"],
    ["$STEVE_HOME/data/node/state/foo.json", "$STEVE_HOME/data/…/foo.json"],
    ["${STEVE_HOME}/worktrees/wt1/src/a/b.ts", "${STEVE_HOME}/worktrees/wt1/…/b.ts"],
    [".steve/data/node/state/foo.json", ".steve/data/…/foo.json"],
    ["/.steve/data/node/state/foo.json", "/.steve/data/…/foo.json"],
  ]
  for (const [input, expected] of cases) {
    const out = foldPathValue(input)
    assert.equal(out, expected)
    assert.ok(!out.includes("$STEVE_HOME/.steve/"), `must never synthesize $STEVE_HOME/.steve/: ${out}`)
  }
})
