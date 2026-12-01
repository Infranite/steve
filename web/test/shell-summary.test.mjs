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
  REDACTED_MARKER,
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
  assert.equal(res.sanitizedFull, 'BRAIN="~/.steve/data/…/brain" ls -la "$BRAIN"')
})

test("summarizeShellCommand strips ulimit bootstrap prefix from screenshot cargo test command", () => {
  const cmd = "ulimit -n 8192 && cargo +1.99.1 test --locked --manifest-path hub-rs/Cargo.toml -p steve-core -- --test-threads=8 && cargo +1.99.1 test --locked -p steve-hub"
  const res = summarizeShellCommand(cmd)
  assert.equal(
    res.summary,
    "cargo +1.99.1 test --locked --manifest-path hub-rs/Cargo.toml -p steve-core -- --test-threads=8",
  )
  assert.equal(res.sanitizedFull, cmd)
})

test("summarizeShellCommand skips env/export/cd/set and recursively unwraps shell wrappers", () => {
  const cmd = `cd /Users/user/work/steve && export RUST_LOG=info && set -euo pipefail && env -i API_TOKEN="secret-xyz" PWD="/Users/user/work/steve" /bin/zsh -lc 'ulimit -n 4096 && /opt/homebrew/bin/python3 /home/example/.steve/worktrees/ST-325/web/src/thread/shell-summary.ts --check'`
  const res = summarizeShellCommand(cmd)
  assert.equal(res.summary, "python3 ~/.steve/worktrees/ST-325/…/shell-summary.ts --check")
  assert.ok(!res.summary.includes("secret-xyz"))
  assert.ok(!res.sanitizedFull.includes("secret-xyz"))
  assert.ok(res.sanitizedFull.includes(`API_TOKEN=${REDACTED_MARKER}`))
  assert.ok(res.sanitizedFull.includes('PWD="~/work/steve"'), "PWD is not falsely redacted")
  assert.ok(res.sanitizedFull.includes("~/.steve/worktrees/ST-325/…/shell-summary.ts"))

  const nestedWrapped = `BRAIN="/Users/user/.steve/data/node/state/default-1/brain" env -i API_TOKEN="top-secret" /bin/zsh -lc 'export GITHUB_TOKEN=ghp_12345 && python3 /home/example/app.py'`
  const nestedRes = summarizeShellCommand(nestedWrapped)
  assert.equal(nestedRes.summary, "python3 ~/app.py")
  assert.ok(!nestedRes.sanitizedFull.includes("top-secret"))
  assert.ok(!nestedRes.sanitizedFull.includes("ghp_12345"))
  assert.ok(nestedRes.sanitizedFull.includes(`GITHUB_TOKEN=${REDACTED_MARKER}`))
  assert.ok(nestedRes.sanitizedFull.includes('BRAIN="~/.steve/data/…/brain"'))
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

  const envOnly = summarizeShellCommand('BRAIN="/Users/user/.steve/data/node/state/default-37a8eec1/usr_aaa/brain" API_KEY="top-secret"')
  assert.equal(envOnly.summary, `BRAIN="~/.steve/data/…/brain" API_KEY=${REDACTED_MARKER}`)
  assert.equal(envOnly.sanitizedFull, `BRAIN="~/.steve/data/…/brain" API_KEY=${REDACTED_MARKER}`)
})

test("foldPathValue folds macOS/Linux home and .steve paths without mangling URLs", () => {
  assert.equal(foldPathValue("/Users/user/project/src"), "~/project/src")
  assert.equal(foldPathValue("/home/example/.steve/data/node/state/default-1/brain"), "~/.steve/data/…/brain")
  assert.equal(foldPathValue("--cwd=/Users/user/.steve/worktrees/ST-325/hub-rs/crates/steve-core/lib.rs"), "--cwd=~/.steve/worktrees/ST-325/…/lib.rs")
  assert.equal(foldPathValue("https://api.example.com/Users/user/test"), "https://api.example.com/Users/user/test")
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
  // AST regex gate stays unchanged above
  assert.deepEqual(foundRegex, [], "shell-summary.ts must not use regular expressions")
})

test("summarizeShellCommand keeps summary, sanitizedFull, and redactedCommand redaction consistent without false positives", () => {
  const tokenCmd = "python3 script.py API_TOKEN=supersecret123 WEBHOOK_SECRET=whsec_456 SIGNING_KEY=sig_789 OAUTH_TOKEN=oat_abc GITHUB_PAT=ghp_def WEBHOOK_URL=https://hooks.example.test/services/secret"
  const tokenRes = summarizeShellCommand(tokenCmd)
  for (const field of [tokenRes.summary, tokenRes.sanitizedFull, tokenRes.redactedCommand]) {
    assert.ok(!field.includes("supersecret123"), `API_TOKEN leaked: ${field}`)
    assert.ok(!field.includes("whsec_456"), `WEBHOOK_SECRET leaked: ${field}`)
    assert.ok(!field.includes("sig_789"), `SIGNING_KEY leaked: ${field}`)
    assert.ok(!field.includes("oat_abc"), `OAUTH_TOKEN leaked: ${field}`)
    assert.ok(!field.includes("ghp_def"), `GITHUB_PAT leaked: ${field}`)
    assert.ok(!field.includes("https://hooks.example.test/services/secret"), `WEBHOOK_URL leaked: ${field}`)
    assert.ok(field.includes(`API_TOKEN=${REDACTED_MARKER}`))
    assert.ok(field.includes(`WEBHOOK_SECRET=${REDACTED_MARKER}`))
    assert.ok(field.includes(`SIGNING_KEY=${REDACTED_MARKER}`))
    assert.ok(field.includes(`OAUTH_TOKEN=${REDACTED_MARKER}`))
    assert.ok(field.includes(`GITHUB_PAT=${REDACTED_MARKER}`))
    assert.ok(field.includes(`WEBHOOK_URL=${REDACTED_MARKER}`))
  }

  // Env-position assignments (leading env / export / declare) and nested sh -c also stay consistent
  const envAndNested = `AUTH=auth_top declare -x SIGNING=sig_top && sh -c 'python3 app.py API_TOKEN=nested_tok'`
  const envRes = summarizeShellCommand(envAndNested)
  for (const field of [envRes.sanitizedFull, envRes.redactedCommand]) {
    assert.ok(!field.includes("auth_top"), `env AUTH leaked: ${field}`)
    assert.ok(!field.includes("sig_top"), `declare SIGNING leaked: ${field}`)
    assert.ok(!field.includes("nested_tok"), `nested API_TOKEN leaked: ${field}`)
    assert.ok(field.includes(`AUTH=${REDACTED_MARKER}`))
    assert.ok(field.includes(`SIGNING=${REDACTED_MARKER}`))
    assert.ok(field.includes(`API_TOKEN=${REDACTED_MARKER}`))
  }
  assert.equal(envRes.summary, `python3 app.py API_TOKEN=${REDACTED_MARKER}`)

  // Non-credential broad names in command arguments must not be falsely redacted in any output
  const publicArgs = "gh api -f key=public_val -f session=public_sid -f pass=ok -f private=false -f pat=*.ts"
  const pubRes = summarizeShellCommand(publicArgs)
  assert.equal(pubRes.summary, publicArgs)
  assert.equal(pubRes.sanitizedFull, publicArgs)
  assert.equal(pubRes.redactedCommand, publicArgs)
})

test("summarizeShellCommand preserves full paths in redactedCommand and never rewrites multiline scripts or heredocs", () => {
  const deepStevePath = "cat /Users/user/.steve/data/node/state/runs/r42/output.log"
  const deepRes = summarizeShellCommand(deepStevePath)
  assert.equal(deepRes.summary, "cat ~/.steve/data/…/output.log")
  assert.equal(deepRes.sanitizedFull, "cat ~/.steve/data/…/output.log")
  assert.equal(deepRes.redactedCommand, deepStevePath)

  const ifCmd = "if [ -f /Users/user/foo ]; then\n  # keep comment\n  echo ok\nfi"
  const ifRes = summarizeShellCommand(ifCmd)
  assert.equal(ifRes.summary, "if [ -f ~/foo ]")
  assert.equal(ifRes.sanitizedFull, "if [ -f ~/foo ]; then\n  # keep comment\n  echo ok\nfi")
  assert.equal(ifRes.redactedCommand, ifCmd)
  assert.ok(!ifRes.sanitizedFull.includes("then;"), "must never emit invalid then; syntax")

  const heredocCmd = "cat <<'EOF' > /Users/user/out.txt\nhello world\nEOF"
  const hdRes = summarizeShellCommand(heredocCmd)
  assert.equal(hdRes.summary, "cat <<'EOF' > ~/out.txt")
  assert.equal(hdRes.sanitizedFull, "cat <<'EOF' > ~/out.txt\nhello world\nEOF")
  assert.equal(hdRes.redactedCommand, heredocCmd)

  const spacedHeredocCmd = "cat << 'EOF' > /Users/user/out.txt\nhello world\nEOF"
  const spacedHdRes = summarizeShellCommand(spacedHeredocCmd)
  assert.equal(spacedHdRes.summary, "cat << 'EOF' > ~/out.txt")
  assert.equal(spacedHdRes.sanitizedFull, "cat << 'EOF' > ~/out.txt\nhello world\nEOF")
  assert.equal(spacedHdRes.redactedCommand, spacedHeredocCmd)

  const stripTabsHeredoc = "cat <<-EOF > /Users/user/out.txt\n\tindented body\n\tEOF\npython3 script.py API_TOKEN=secret123"
  const tabRes = summarizeShellCommand(stripTabsHeredoc)
  assert.equal(tabRes.summary, "cat <<-EOF > ~/out.txt")
  assert.equal(tabRes.sanitizedFull, `cat <<-EOF > ~/out.txt\n\tindented body\n\tEOF\npython3 script.py API_TOKEN=${REDACTED_MARKER}`)
  assert.equal(tabRes.redactedCommand, `cat <<-EOF > /Users/user/out.txt\n\tindented body\n\tEOF\npython3 script.py API_TOKEN=${REDACTED_MARKER}`)

  const hereString = 'grep foo <<< "hello /Users/user/bar"'
  const hsRes = summarizeShellCommand(hereString)
  assert.equal(hsRes.redactedCommand, hereString)
  assert.equal(hsRes.sanitizedFull, hereString)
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
