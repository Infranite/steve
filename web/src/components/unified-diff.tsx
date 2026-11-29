import type { ReactNode } from "react"
import { cn } from "cn"
import { diffWords } from "@/components/affect/inline-diff-clean"

/**
 * Shared unified-diff renderer with intra-line word highlights (via affectUI `diffWords`).
 * Used by both artifact diff previews (`outputs.tsx`) and live branch diff panes (`git-pane.tsx`).
 */
export function renderUnifiedDiffLines(source: string | string[]): ReactNode[] {
  const lines = typeof source === "string" ? source.replace(/\n+$/, "").split("\n") : source
  const out: ReactNode[] = []
  let i = 0
  while (i < lines.length) {
    const l = lines[i]
    if (l.startsWith("-") && !l.startsWith("---")) {
      const remStart = i
      while (i < lines.length && lines[i].startsWith("-") && !lines[i].startsWith("---")) i++
      const addStart = i
      while (i < lines.length && lines[i].startsWith("+") && !lines[i].startsWith("+++")) i++
      const rem = lines.slice(remStart, addStart)
      const add = lines.slice(addStart, i)
      const pairs = Math.min(rem.length, add.length)
      const segs = Array.from({ length: pairs }, (_, p) => diffWords(rem[p].slice(1), add[p].slice(1)))
      rem.forEach((line, idx) => {
        const s = idx < pairs ? segs[idx] : null
        out.push(
          <div key={`r-${remStart + idx}`} className="bg-destructive/10 px-3 py-0.5 whitespace-pre">
            {s ? (
              <>
                <span className="select-none text-destructive">−</span>
                {s.map((seg, j) =>
                  seg.type === "equal" ? (
                    <span key={j}>{seg.text}</span>
                  ) : seg.remove ? (
                    <del key={j} className="rounded-xs bg-destructive/22 no-underline">
                      {seg.remove}
                    </del>
                  ) : null,
                )}
              </>
            ) : (
              line
            )}
          </div>,
        )
      })
      add.forEach((line, idx) => {
        const s = idx < pairs ? segs[idx] : null
        out.push(
          <div key={`a-${addStart + idx}`} className="bg-success/10 px-3 py-0.5 whitespace-pre">
            {s ? (
              <>
                <span className="select-none text-success">+</span>
                {s.map((seg, j) =>
                  seg.type === "equal" ? (
                    <span key={j}>{seg.text}</span>
                  ) : seg.insert ? (
                    <ins key={j} className="rounded-xs bg-success/22 no-underline">
                      {seg.insert}
                    </ins>
                  ) : null,
                )}
              </>
            ) : (
              line
            )}
          </div>,
        )
      })
      continue
    }
    out.push(
      <div
        key={i}
        className={cn(
          "px-3 py-0.5 whitespace-pre",
          l.startsWith("@@")
            ? "bg-blue/8 text-muted-foreground"
            : l.startsWith("+")
              ? "bg-success/10 text-foreground"
              : "text-foreground/85",
        )}
      >
        {l || " "}
      </div>,
    )
    i++
  }
  return out
}
