/* Guard ensuring standalone browser-test fixtures mount through `mountFixture` from `./mount`
 * (which awaits `languageReady` before `createRoot().render()`) so English passes never flash the
 * Chinese fallback or require per-test `documentElement.lang` workarounds. */
import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync, readdirSync } from "node:fs"
import { join, relative } from "node:path"
import { fileURLToPath } from "node:url"
import ts from "typescript"

const root = fileURLToPath(new URL("..", import.meta.url))
const fixturesDir = join(root, "test/fixtures")

function listFiles(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = join(dir, entry.name)
    return entry.isDirectory() ? listFiles(full) : /\.(ts|tsx)$/.test(entry.name) ? [full] : []
  })
}

function unwrap(expr) {
  while (
    ts.isParenthesizedExpression(expr) ||
    ts.isAsExpression(expr) ||
    ts.isNonNullExpression(expr) ||
    ts.isSatisfiesExpression(expr)
  ) {
    expr = expr.expression
  }
  return expr
}

function scanFixtureFile(rel, src) {
  const ast = ts.createSourceFile(
    rel,
    src,
    ts.ScriptTarget.Latest,
    true,
    rel.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
  )
  const violations = []
  let mountLocalName = null
  let mountCalls = 0

  function visit(node, fnDepth) {
    if (rel !== "test/fixtures/mount.ts" && ts.isImportDeclaration(node) && node.importClause?.namedBindings) {
      const bindings = node.importClause.namedBindings
      if (ts.isNamedImports(bindings)) {
        const specText = ts.isStringLiteral(node.moduleSpecifier) ? node.moduleSpecifier.text : ""
        for (const el of bindings.elements) {
          const imported = (el.propertyName ?? el.name).text
          if (imported === "createRoot" || imported === "hydrateRoot") {
            violations.push(`${rel}: forbidden ${imported} import — import mountFixture from "./mount" instead`)
          }
          if (rel.endsWith(".tsx") && (specText === "./mount" || specText === "./mount.ts") && imported === "mountFixture") {
            mountLocalName = el.name.text
          }
        }
      }
    }

    if (ts.isCallExpression(node)) {
      const callee = unwrap(node.expression)
      const calleeName = ts.isIdentifier(callee)
        ? callee.text
        : ts.isPropertyAccessExpression(callee)
          ? callee.name.text
          : null

      if (rel !== "test/fixtures/mount.ts" && (calleeName === "createRoot" || calleeName === "hydrateRoot")) {
        violations.push(`${rel}: forbidden ${calleeName}() call — use mountFixture(...) from "./mount" instead`)
      }

      if (rel !== "test/fixtures/mount.ts" && fnDepth === 0) {
        const isTopLevelLocaleCall =
          (ts.isIdentifier(callee) && callee.text === "setLang") ||
          (ts.isPropertyAccessExpression(callee) && callee.name.text === "changeLanguage")
        if (isTopLevelLocaleCall) {
          violations.push(
            `${rel}: forbidden top-level ${calleeName}() call — pass { lang } to mountFixture(..., { lang }) so mounting waits for the lazy catalog`,
          )
        }
      }

      if (mountLocalName && ts.isIdentifier(callee) && callee.text === mountLocalName) {
        mountCalls++
      }
    }

    const nextDepth = ts.isFunctionLike(node) ? fnDepth + 1 : fnDepth
    ts.forEachChild(node, (child) => visit(child, nextDepth))
  }

  visit(ast, 0)

  if (rel.endsWith(".tsx")) {
    if (!mountLocalName) {
      violations.push(`${rel}: missing mountFixture import from "./mount"`)
    } else if (mountCalls === 0) {
      violations.push(`${rel}: missing mountFixture(...) call`)
    }
  }

  return violations
}

function scanMountHelper(src) {
  const ast = ts.createSourceFile("test/fixtures/mount.ts", src, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS)
  let awaitLangPos = null
  let createRootPos = null

  function visit(node, inMountFixture) {
    const insideMount =
      inMountFixture ||
      (ts.isFunctionDeclaration(node) && node.name?.text === "mountFixture")

    if (insideMount) {
      if (ts.isAwaitExpression(node)) {
        const awaited = unwrap(node.expression)
        if (ts.isIdentifier(awaited) && awaited.text === "languageReady") {
          awaitLangPos ??= node.getStart(ast)
        }
      }
      if (ts.isCallExpression(node)) {
        const callee = unwrap(node.expression)
        if (ts.isIdentifier(callee) && callee.text === "createRoot") {
          createRootPos ??= node.getStart(ast)
        }
      }
    }

    ts.forEachChild(node, (child) => visit(child, insideMount))
  }

  visit(ast, false)
  const errors = []
  if (awaitLangPos === null) errors.push('test/fixtures/mount.ts: mountFixture must await languageReady')
  if (createRootPos === null) errors.push('test/fixtures/mount.ts: mountFixture must call createRoot(...)')
  if (awaitLangPos !== null && createRootPos !== null && awaitLangPos >= createRootPos) {
    errors.push('test/fixtures/mount.ts: await languageReady must occur before createRoot(...)')
  }
  return errors
}

test("all standalone browser fixtures mount via mountFixture after languageReady", () => {
  const mountSrc = readFileSync(join(fixturesDir, "mount.ts"), "utf8")
  const violations = [...scanMountHelper(mountSrc)]

  for (const full of listFiles(fixturesDir)) {
    const rel = relative(root, full).replaceAll("\\", "/")
    violations.push(...scanFixtureFile(rel, readFileSync(full, "utf8")))
  }

  assert.deepEqual(violations, [])
})

test("fixture mount guard rejects direct createRoot, top-level setLang, missing mountFixture, and wrong await order", () => {
  const direct = scanFixtureFile(
    "test/fixtures/bad.tsx",
    `import { createRoot } from "react-dom/client"\ncreateRoot(document.getElementById("root")!).render(<div />)\n`,
  )
  assert.ok(direct.some((v) => v.includes("forbidden createRoot import")))
  assert.ok(direct.some((v) => v.includes("forbidden createRoot() call")))
  assert.ok(direct.some((v) => v.includes("missing mountFixture import")))

  const topLang = scanFixtureFile(
    "test/fixtures/bad-lang.tsx",
    `import { mountFixture } from "./mount"\nimport { setLang } from "../../src/i18n"\nsetLang("en")\nvoid mountFixture(<div />)\n`,
  )
  assert.equal(topLang.length, 1)
  assert.match(topLang[0], /top-level setLang\(\) call/)

  const runtimeButton = scanFixtureFile(
    "test/fixtures/ok-button.tsx",
    `import { mountFixture } from "./mount"\nimport { setLang } from "../../src/i18n"\nfunction App() { return <button onClick={() => setLang("en")}>EN</button> }\nvoid mountFixture(<App />)\n`,
  )
  assert.deepEqual(runtimeButton, [])

  const badOrder = scanMountHelper(
    `export async function mountFixture() {\n  const r = createRoot(document.getElementById("root")!)\n  await languageReady\n  return r\n}\n`,
  )
  assert.equal(badOrder.length, 1)
  assert.match(badOrder[0], /must occur before createRoot/)
})
