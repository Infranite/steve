/* affectUI Pro – licensed under https://www.affectui.com/license, not under this project's open-source license. Don't copy it out of this project. */
"use client";

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from "react";

/*
 * Agent Metro Map – a multi-agent run drawn as a metro map, in a single self-contained file.
 *   · every agent is a line in its own color, every step a station on it; where agents hand work over, their lines
 *     meet at an interchange – a larger white circle with a dark grey ring
 *   · lines run straight and bend at 45°, with softly rounded corners, like a real metro map
 *   · each agent rides its line as a small white train with its pixel mark; the stretch behind it is solid, the stretch
 *     ahead faint – when it moves on, the train glides to the next station, the line fills in behind it and a light
 *     runs ahead
 *   · a station waiting for a person turns amber and can be approved in its card; a failed one is red
 * The lines are listed on top. Point at a line or a station and what belongs to it comes forward; click a station or
 * a line and its card opens.
 * The styles are injected below, so no extra files are needed.
 */

export type MetroStation = {
  id: string;
  label: string;
  /** Where it sits on the map's grid – columns left to right, rows top to bottom */
  col: number;
  row: number;
  /** Where its name should go – below by default; if a line leaves the station on that side, the name moves to the
   *  next free spot around it, so it never sits on a line */
  labelSide?: "below" | "above" | "left" | "right";
  /** waiting – needs a person, amber; failed – red. Done and current follow from where the trains are */
  status?: "waiting" | "failed";
  /** In its card: what happens there */
  detail?: string;
  /** The tools used there – small overlapping logo tiles in its card */
  tools?: { name: string; logo?: ReactNode }[];
  /** How long it took, in its card – "2m 10s" */
  duration?: string;
};

export type MetroLine = {
  id: string;
  /** The agent riding it */
  name: string;
  /** Its stations in order, by id */
  stations: string[];
  /** Where its train is now – by default at the first station */
  at?: string;
  /** done – the train has reached the end */
  status?: "running" | "done" | "idle";
  color?: string;
  /** The model it runs on, and its maker's logo */
  model?: string;
  logo?: ReactNode;
};

export type AgentMetroMapLabels = {
  empty: string;
  now: string;
  station: string;
  interchange: string;
  stateNow: string;
  stateDone: string;
  stateAhead: string;
  stateWaiting: string;
  stateFailed: string;
  close: string;
  linesAria: string;
  toolsAria: string;
  stopOf: (index: number, total: number) => string;
  approve: string;
  reject: string;
};

const DEFAULT_METRO_LABELS: AgentMetroMapLabels = {
  empty: "No lines yet",
  now: "Now",
  station: "Station",
  interchange: "Interchange",
  stateNow: "Train here",
  stateDone: "Passed",
  stateAhead: "Not reached",
  stateWaiting: "Waiting for you",
  stateFailed: "Failed",
  close: "Close",
  linesAria: "Lines",
  toolsAria: "Tools",
  stopOf: (i, n) => `stop ${i} of ${n}`,
  approve: "Approve",
  reject: "Reject",
};

export type AgentMetroMapProps = {
  lines: MetroLine[];
  stations: MetroStation[];
  title?: string;
  /** Show Approve and Reject in the card of a station that's waiting – the card closes after either */
  onApprove?: (station: MetroStation) => void;
  onReject?: (station: MetroStation) => void;
  /** A click on a station or a line – its card opens; null when it closes */
  onSelect?: (item: { station: MetroStation } | { line: MetroLine } | null) => void;
  /** Localized UI labels overriding built-in English defaults */
  labels?: Partial<AgentMetroMapLabels>;
  className?: string;
};

/* ---------- Helpers ---------- */

/** The lines after the first take these in order – the first is the library's blue */
const COLORS = ["var(--ui-ammc-blue)", "#a651f0", "#14b3a0", "#f28a2e", "#ee3e9e", "#5e6ad2"];
/** Twinkle order of a pixel mark – a diagonal wave */
const WAVE = [0, 120, 240, 120, 240, 360, 240, 360, 480];
/** An agent's own pixel mark: a 3×3 pattern, mirrored left to right, from its id – never fewer than five squares */
const pattern = (id: string) => {
  let h = 0;
  for (const c of id) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  for (let k = 0; k < 64; k++) {
    const bits = (h >> (k % 26)) & 63;
    const cells = [0, 1, 2].flatMap((r) => {
      const a = (bits >> (r * 2)) & 1;
      const b = (bits >> (r * 2 + 1)) & 1;
      return [a, b, a];
    });
    if (cells.filter(Boolean).length >= 5) return cells;
    h = (h * 1103515245 + 12345) >>> 0;
  }
  return [1, 0, 1, 0, 1, 0, 1, 0, 1];
};

function Mark({ id, color, busy }: { id: string; color: string; busy?: boolean }) {
  return (
    <span className="ui-ammc__mark" data-busy={busy ? "" : undefined} style={{ "--ui-ammc-c": color } as CSSProperties} aria-hidden="true">
      {pattern(id).map((on, i) => (
        <i key={i} data-on={on ? "" : undefined} style={{ animationDelay: `${WAVE[i]}ms` }} />
      ))}
    </span>
  );
}

type Pt = [number, number];
/** A polyline with softly rounded corners – straight stretches stay straight, and a corner at a station stays sharp, so
 *  the line always runs through the station's middle (the station's circle hides the corner) */
const rounded = (pts: Pt[], keep?: Set<string>, r = 10) => {
  const p = pts.filter((q, i) => i === 0 || q[0] !== pts[i - 1][0] || q[1] !== pts[i - 1][1]);
  if (p.length < 2) return p.length ? `M${p[0][0]} ${p[0][1]}` : "";
  let d = `M${p[0][0]} ${p[0][1]}`;
  for (let i = 1; i < p.length - 1; i++) {
    const [ax, ay] = p[i - 1];
    const [bx, by] = p[i];
    const [cx, cy] = p[i + 1];
    const l1 = Math.hypot(bx - ax, by - ay);
    const l2 = Math.hypot(cx - bx, cy - by);
    const cross = (bx - ax) * (cy - by) - (by - ay) * (cx - bx);
    if (Math.abs(cross) < 0.01 || !l1 || !l2 || keep?.has(`${bx},${by}`)) {
      d += `L${bx} ${by}`;
      continue;
    }
    const k = Math.min(r, l1 / 2, l2 / 2);
    d += `L${bx - ((bx - ax) / l1) * k} ${by - ((by - ay) / l1) * k}Q${bx} ${by} ${bx + ((cx - bx) / l2) * k} ${by + ((cy - by) / l2) * k}`;
  }
  const last = p[p.length - 1];
  return `${d}L${last[0]} ${last[1]}`;
};
/**
 * Metro routing between two stations: straight, a 45° diagonal, straight again. Out of an interchange the diagonal
 * comes first, into one last – so the straight stretch never runs along the other lines that meet there
 */
const route = (a: Pt, b: Pt, mode: "first" | "last" | "middle" = "middle"): Pt[] => {
  const dx = b[0] - a[0];
  const dy = b[1] - a[1];
  if (Math.abs(dy) < 0.5 || Math.abs(dx) < 0.5) return [a, b];
  const d = Math.min(Math.abs(dy), Math.abs(dx));
  // Nearly diagonal already: one straight line from middle to middle – a bend just beside a station would make the
  // line look as if it met the circle off-centre
  if (Math.abs(Math.abs(dx) - Math.abs(dy)) < 24) return [a, b];
  const sx = Math.sign(dx);
  if (Math.abs(dx) >= Math.abs(dy) && mode === "first") return [a, [a[0] + sx * d, b[1]], b];
  if (Math.abs(dx) >= Math.abs(dy) && mode === "last") return [a, [b[0] - sx * d, a[1]], b];
  if (Math.abs(dx) >= Math.abs(dy)) {
    const mx = (a[0] + b[0]) / 2;
    return [a, [mx - (sx * d) / 2, a[1]], [mx + (sx * d) / 2, b[1]], b];
  }
  const sy = Math.sign(dy);
  const my = (a[1] + b[1]) / 2;
  return [a, [a[0], my - (sy * d) / 2], [b[0], my + (sy * d) / 2], b];
};

/** A polyline moved sideways by o px – the corners mitred, so the moved line stays parallel to the original */
const offset = (pts: Pt[], o: number): Pt[] => {
  if (!o || pts.length < 2) return pts;
  const normal = (a: Pt, b: Pt): Pt => {
    const l = Math.hypot(b[0] - a[0], b[1] - a[1]) || 1;
    return [-(b[1] - a[1]) / l, (b[0] - a[0]) / l];
  };
  return pts.map((p, i) => {
    const n1 = i > 0 ? normal(pts[i - 1], p) : null;
    const n2 = i < pts.length - 1 ? normal(p, pts[i + 1]) : null;
    if (!n1 || !n2) {
      const n = (n1 ?? n2)!;
      return [p[0] + n[0] * o, p[1] + n[1] * o];
    }
    const m: Pt = [n1[0] + n2[0], n1[1] + n2[1]];
    const ml = Math.hypot(m[0], m[1]) || 1;
    const k = o / ((m[0] / ml) * n1[0] + (m[1] / ml) * n1[1] || 1);
    return [p[0] + (m[0] / ml) * k, p[1] + (m[1] / ml) * k];
  });
};
/** Lines sharing a stretch run side by side, this far apart (centre to centre) */
const GAP = 3.5;

/* Icons: Hugeicons Free (MIT, © Hugeicons, hugeicons.com), redrawn at 12px */
const CloseIcon = () => (
  <svg width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
    <path d="M18 6 6 18M6 6l12 12" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
  </svg>
);

/* ---------- The light running ahead of a train ---------- */

const TAIL = 64;
const LAYERS = 8;
function Light({ d, ms }: { d: string; ms: number }) {
  const refs = useRef<(SVGPathElement | null)[]>([]);
  useLayoutEffect(() => {
    const layer = refs.current.filter(Boolean) as SVGPathElement[];
    if (!layer.length || typeof layer[0].animate !== "function") return;
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    const len = layer[0].getTotalLength();
    const anims = layer.map((el, k) => {
      const l = (TAIL * (k + 1)) / LAYERS;
      el.style.strokeDasharray = `${l} ${len + TAIL * 2}`;
      return el.animate([{ strokeDashoffset: l }, { strokeDashoffset: -(len + TAIL) + l }], { duration: ms, easing: "cubic-bezier(0.45, 0, 0.3, 1)", fill: "both" });
    });
    return () => anims.forEach((a) => a.cancel());
  }, [d, ms]);
  return (
    <g className="ui-ammc__light">
      {Array.from({ length: LAYERS }, (_, k) => (
        <path key={k} ref={(el) => void (refs.current[k] = el)} d={d} />
      ))}
    </g>
  );
}

/* ---------- The card: in the top layer, so no edge cuts it ---------- */

function Card({
  anchor,
  bounds,
  label,
  focusIn,
  onClose,
  children,
}: {
  anchor: HTMLElement;
  bounds: { current: HTMLElement | null };
  label: string;
  focusIn?: boolean;
  onClose: (back?: boolean) => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (focusIn) (ref.current?.querySelector<HTMLElement>(".ui-ammc__btn--primary") ?? ref.current?.querySelector<HTMLElement>(".ui-ammc__card-close"))?.focus();
  }, [focusIn]);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    try {
      el.showPopover?.();
    } catch {
      /* already open */
    }
    const put = () => {
      const a = anchor.getBoundingClientRect();
      const box = (bounds.current ?? document.body).getBoundingClientRect();
      const w = el.offsetWidth;
      const h = el.offsetHeight;
      const lo = Math.max(8, box.left);
      const hi = Math.min(window.innerWidth - 8, box.right);
      const left = Math.min(Math.max(a.left + a.width / 2 - w / 2, lo), Math.max(lo, hi - w));
      let top = a.bottom + 10;
      let side = "below";
      if (top + h > window.innerHeight - 8 && a.top - 10 - h > 8) {
        top = a.top - 10 - h;
        side = "above";
      }
      el.style.left = `${Math.round(left)}px`;
      el.style.top = `${Math.round(top)}px`;
      el.dataset.side = side;
    };
    put();
    const ro = new ResizeObserver(put);
    ro.observe(el);
    window.addEventListener("scroll", put, true);
    window.addEventListener("resize", put);
    return () => {
      ro.disconnect();
      window.removeEventListener("scroll", put, true);
      window.removeEventListener("resize", put);
      try {
        el.hidePopover?.();
      } catch {
        /* already closed */
      }
    };
  }, [anchor, bounds]);
  // A click anywhere else closes it – a station or a line opens its own; Esc closes it from anywhere
  useEffect(() => {
    const down = (e: PointerEvent) => {
      const t = e.target as Element;
      if (ref.current?.contains(t) || anchor.contains(t) || t.closest?.(".ui-ammc__station, .ui-ammc__legend-item")) return;
      onClose();
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose(true);
    };
    document.addEventListener("pointerdown", down);
    document.addEventListener("keydown", key);
    return () => {
      document.removeEventListener("pointerdown", down);
      document.removeEventListener("keydown", key);
    };
  }, [anchor, onClose]);
  return (
    <div ref={ref} popover="manual" role="dialog" aria-label={label} className="ui-ammc__card">
      {children}
    </div>
  );
}

/* ---------- The map ---------- */

/* Geometry, px */
const COL_MIN = 76;
const COL_MAX = 128;
const ROW = 88;
const PAD_X = 34;
const PAD_TOP = 22;
const PAD_BOTTOM = 22;
const MOVE = 1100;

export function AgentMetroMap({ lines, stations, title = "Metro map", onApprove, onReject, onSelect, labels, className }: AgentMetroMapProps) {
  const L: AgentMetroMapLabels = { ...DEFAULT_METRO_LABELS, ...labels };
  const root = useRef<HTMLElement>(null);
  const track = useRef<HTMLDivElement>(null);
  const [w, setW] = useState(0);
  useLayoutEffect(() => {
    const el = track.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setW(el.clientWidth));
    ro.observe(el);
    setW(el.clientWidth);
    return () => ro.disconnect();
  }, []);

  // Each line's color: the first blue, then the palette
  const colors = useMemo(() => new Map(lines.map((l, i) => [l.id, l.color ?? COLORS[i % COLORS.length]])), [lines]);

  const layout = useMemo(() => {
    const byId = new Map<string, MetroStation>();
    stations.forEach((s) => !byId.has(s.id) && Number.isFinite(s.col) && Number.isFinite(s.row) && byId.set(s.id, s));
    const list = [...byId.values()];
    const cols = list.length ? Math.max(...list.map((s) => s.col)) - Math.min(...list.map((s) => s.col)) : 0;
    const rows = list.length ? Math.max(...list.map((s) => s.row)) - Math.min(...list.map((s) => s.row)) : 0;
    const c0 = list.length ? Math.min(...list.map((s) => s.col)) : 0;
    const r0 = list.length ? Math.min(...list.map((s) => s.row)) : 0;
    // The columns spread over the width; short of room the map scales down to fit
    const room = w || 800;
    const colW = cols ? Math.max(COL_MIN, Math.min(COL_MAX, (room - PAD_X * 2) / cols)) : COL_MAX;
    const width = PAD_X * 2 + cols * colW;
    // Room for the names: above the top row if any sit above, below the bottom row if any sit below
    const top = PAD_TOP + (list.some((s) => s.row === r0 && s.labelSide === "above") ? 30 : 0);
    const bottom = PAD_BOTTOM + (list.some((s) => s.row === r0 + rows && (s.labelSide ?? "below") === "below") ? 30 : 0);
    const height = top + rows * ROW + bottom;
    // Whole pixels, so every line runs exactly through the middle of its stations
    const at = (s: MetroStation): Pt => [Math.round(PAD_X + (s.col - c0) * colW), Math.round(top + (s.row - r0) * ROW)];
    // Each line: its stations that exist, in order, and the points of its route
    const shown = lines
      .map((l) => ({ l, ids: l.stations.filter((id, i, all) => byId.has(id) && all.indexOf(id) === i) }))
      .filter((o) => o.ids.length > 0);
    // Stations on two lines or more are interchanges – lines leave and enter them on a diagonal
    const count = new Map<string, number>();
    shown.forEach(({ ids }) => ids.forEach((id) => count.set(id, (count.get(id) ?? 0) + 1)));
    const hub = (id: string) => (count.get(id) ?? 0) > 1;
    // Who runs between which two stations – lines sharing a stretch run side by side there, like on a real metro map
    const pairKey = (a: string, b: string) => (a < b ? `${a}\u0000${b}` : `${b}\u0000${a}`);
    const users = new Map<string, string[]>();
    shown.forEach(({ l, ids }) => ids.slice(1).forEach((id, i) => {
      const k = pairKey(ids[i], id);
      if (!users.get(k)?.includes(l.id)) users.set(k, [...(users.get(k) ?? []), l.id]);
    }));
    const routes = new Map(
      shown.map(({ l, ids }) => {
        // The points of the whole line, and where each station sits among them
        const pts: Pt[] = [at(byId.get(ids[0])!)];
        const idx: number[] = [0];
        ids.slice(1).forEach((id, i) => {
          const from = ids[i];
          // Every line between the same two stations takes the same route – drawn from the lower id to the higher
          const [a, b] = from < id ? [from, id] : [id, from];
          let seg = route(at(byId.get(a)!), at(byId.get(b)!), hub(b) ? "last" : hub(a) ? "first" : "middle");
          const share = users.get(pairKey(a, b)) ?? [l.id];
          seg = offset(seg, (share.indexOf(l.id) - (share.length - 1) / 2) * GAP);
          if (from !== a) seg = [...seg].reverse();
          // Side by side on this stretch, centred again at the station – the station's circle hides the step
          if (seg[0][0] !== pts[pts.length - 1][0] || seg[0][1] !== pts[pts.length - 1][1]) pts.push(seg[0]);
          pts.push(...seg.slice(1));
          idx.push(pts.length - 1);
        });
        const pos = Math.max(0, ids.indexOf(l.at ?? ids[0]));
        return [l.id, { l, ids, pts, idx, pos }];
      }),
    );
    // How many lines pass each station – two or more make an interchange
    const through = new Map<string, string[]>();
    shown.forEach(({ l, ids }) => ids.forEach((id) => through.set(id, [...(through.get(id) ?? []), l.id])));
    const fit = w && width > w ? w / width : 1;
    const keep = new Set(list.map((s) => at(s).join(",")));
    // Which way the lines leave each station – in eighths of a turn, 0 east, 2 south, 4 west, 6 north
    const ways = new Map<string, Set<number>>();
    routes.forEach((r) =>
      r.ids.forEach((id, i) => {
        const c = r.pts[r.idx[i]];
        const set = ways.get(id) ?? new Set<number>();
        // The way the line really goes – past any short stub hidden under the circle
        for (const step of [-1, 1]) {
          let k = r.idx[i] + step;
          while (r.pts[k] && Math.hypot(r.pts[k][0] - c[0], r.pts[k][1] - c[1]) < 14) k += step;
          const n = r.pts[k];
          if (!n) continue;
          set.add(((Math.round(Math.atan2(n[1] - c[1], n[0] - c[0]) / (Math.PI / 4)) % 8) + 8) % 8);
        }
        ways.set(id, set);
      }),
    );
    // Each spot around a station, and the ways a line would run through a name put there
    const SPOTS: [string, number[]][] = [
      ["below", [1, 2, 3]],
      ["above", [5, 6, 7]],
      ["right", [0]],
      ["left", [4]],
      ["below-right", [1]],
      ["below-left", [3]],
      ["above-right", [7]],
      ["above-left", [5]],
    ];
    // Where a name would sit for each spot – a box around its text, estimated from its length
    type Box = [number, number, number, number];
    const box = (st: MetroStation, spot: string): Box => {
      const [x, y] = at(st);
      const w = Math.min(126, Array.from(st.label).length * 6.6 + 6);
      const h = 16;
      const place: Record<string, [number, number]> = {
        below: [x - w / 2, y + 12],
        above: [x - w / 2, y - 12 - h],
        right: [x + 14, y - h / 2],
        left: [x - 14 - w, y - h / 2],
        "below-right": [x + 6, y + 8],
        "below-left": [x - 6 - w, y + 8],
        "above-right": [x + 6, y - 8 - h],
        "above-left": [x - 6 - w, y - 8 - h],
      };
      const [bx, by] = place[spot];
      return [bx, by, w, h];
    };
    const hits = (a: Box, b: Box) => a[0] < b[0] + b[2] + 4 && b[0] < a[0] + a[2] + 4 && a[1] < b[1] + b[3] + 2 && b[1] < a[1] + a[3] + 2;
    const placed: Box[] = [];
    // The stations' circles count as taken too
    const dots: Box[] = list.map((st) => {
      const [x, y] = at(st);
      return [x - 6, y - 6, 12, 12];
    });
    const side = new Map<string, string>();
    list.forEach((st, i) => {
      const taken = ways.get(st.id) ?? new Set<number>();
      const want = st.labelSide ?? "below";
      const order = [want, ...SPOTS.map(([n]) => n).filter((n) => n !== want)];
      const clear = (n: string) => !SPOTS.find(([k]) => k === n)![1].some((d) => taken.has(d));
      const roomy = (n: string) => {
        const b = box(st, n);
        const touch = (d: Box) => b[0] < d[0] + d[2] && d[0] < b[0] + b[2] && b[1] < d[1] + d[3] && d[1] < b[1] + b[3];
        return !placed.some((o) => hits(o, b)) && !dots.some((d, j) => j !== i && touch(d));
      };
      // Free of lines and of other names first, then free of lines, then what it asked for
      const pick = order.find((n) => clear(n) && roomy(n)) ?? order.find(clear) ?? want;
      side.set(st.id, pick);
      placed.push(box(st, pick));
    });
    return { byId, list, routes, through, width, height, fit, at, keep, side };
  }, [lines, stations, w]);

  // When a train moves on: it glides from the station it was at to the new one, the line fills in behind it
  const prev = useRef(new Map<string, number>());
  const [moving, setMoving] = useState<Map<string, { from: number; to: number; n: number }>>(new Map());
  useEffect(() => {
    const next = new Map(moving);
    let changed = false;
    layout.routes.forEach((r, id) => {
      const before = prev.current.get(id);
      if (before !== undefined && r.pos > before) {
        next.set(id, { from: before, to: r.pos, n: (moving.get(id)?.n ?? 0) + 1 });
        changed = true;
      } else if (before !== undefined && r.pos < before) {
        next.delete(id);
        changed = true;
      }
      prev.current.set(id, r.pos);
    });
    if (changed) setMoving(next);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [layout]);
  const done = useCallback((id: string, n: number) => {
    setMoving((m) => {
      if (m.get(id)?.n !== n) return m;
      const next = new Map(m);
      next.delete(id);
      return next;
    });
  }, []);

  // Pointing at a line or a station brings it forward
  const [hover, setHover] = useState<{ line?: string; station?: string } | null>(null);
  const [open, setOpen] = useState<{ kind: "station" | "line"; id: string; el: HTMLElement; kb?: boolean } | null>(null);
  const close = useCallback(
    (back?: boolean) => {
      setOpen((o) => {
        if (back && o) requestAnimationFrame(() => o.el.focus());
        if (o) onSelect?.(null);
        return null;
      });
    },
    [onSelect],
  );
  const focusLine = hover?.line ?? (open?.kind === "line" ? open.id : undefined);
  const focusStation = hover?.station ?? (open?.kind === "station" ? open.id : undefined);
  const lineLit = (id: string) => (focusLine ? focusLine === id : focusStation ? !!layout.through.get(focusStation)?.includes(id) : false);
  const anyFocus = !!focusLine || !!focusStation;

  // A station's state: waiting or failed if it says so, current if a train is there, done if one has passed it
  const stationState = (s: MetroStation) => {
    if (s.status) return s.status;
    let now = false;
    let passed = false;
    for (const r of layout.routes.values()) {
      const i = r.ids.indexOf(s.id);
      if (i < 0) continue;
      if (i === r.pos && r.l.status !== "done" && r.l.status !== "idle") now = true;
      else if (i < r.pos || (i === r.pos && r.l.status === "done")) passed = true;
    }
    return now ? ("now" as const) : passed ? ("done" as const) : ("ahead" as const);
  };
  const progress = (r: { ids: string[]; pos: number; l: MetroLine }) => (r.l.status === "done" ? r.ids.length : r.pos);

  const openStation = open?.kind === "station" ? layout.byId.get(open.id) : undefined;
  const openLine = open?.kind === "line" ? layout.routes.get(open.id) : undefined;

  return (
    <section ref={root} className={["ui-ammc", className].filter(Boolean).join(" ")} aria-label={title}>
      <style href="ui-agent-metro-map-clean" precedence="default">
        {css}
      </style>

      <div className="ui-ammc__head">
        <b className="ui-ammc__title" dir="auto">
          {title}
        </b>
        {/* The lines – each agent, where its train is now */}
        <ul className="ui-ammc__legend" aria-label="Lines">
          {[...layout.routes.values()].map((r) => {
            const c = colors.get(r.l.id)!;
            const here = layout.byId.get(r.ids[r.pos]);
            const isOpen = open?.kind === "line" && open.id === r.l.id;
            return (
              <li key={r.l.id}>
                <button
                  type="button"
                  className="ui-ammc__legend-item"
                  style={{ "--ui-ammc-c": c } as CSSProperties}
                  data-dim={anyFocus && !lineLit(r.l.id) ? "" : undefined}
                  aria-expanded={isOpen}
                  aria-label={`${r.l.name} line${r.l.model ? `, ${r.l.model}` : ""} – ${r.l.status === "done" ? "arrived" : `at ${here?.label ?? "the start"}`}, ${progress(r)} of ${r.ids.length} stations`}
                  onPointerEnter={() => setHover({ line: r.l.id })}
                  onPointerLeave={() => setHover(null)}
                  onFocus={() => setHover({ line: r.l.id })}
                  onBlur={() => setHover(null)}
                  onClick={(e) => {
                    const el = e.currentTarget;
                    const next = isOpen ? null : { kind: "line" as const, id: r.l.id, el, kb: e.detail === 0 };
                    setOpen(next);
                    onSelect?.(next ? { line: r.l } : null);
                  }}
                >
                  <span className="ui-ammc__swatch" aria-hidden="true" />
                  <span className="ui-ammc__legend-name" dir="auto">
                    {r.l.name}
                  </span>
                  {r.l.logo ? (
                    <span className="ui-ammc__tile" aria-hidden="true">
                      {r.l.logo}
                    </span>
                  ) : null}
                </button>
              </li>
            );
          })}
        </ul>
      </div>

      <div ref={track} className="ui-ammc__track">
        {layout.list.length ? (
          <div
            className="ui-ammc__canvas"
            style={{ width: layout.width, height: layout.height, zoom: layout.fit < 1 ? layout.fit : undefined } as CSSProperties}
            data-focus={anyFocus ? "" : undefined}
          >
            <svg className="ui-ammc__lines" width={layout.width} height={layout.height} viewBox={`0 0 ${layout.width} ${layout.height}`} aria-hidden="true">
              {[...layout.routes.values()].map((r, i) => {
                const c = colors.get(r.l.id)!;
                const mv = moving.get(r.l.id);
                const behindTo = mv ? mv.from : progress(r) >= r.ids.length ? r.ids.length - 1 : r.pos;
                const behind = r.pts.slice(0, r.idx[behindTo] + 1);
                const grow = mv ? r.pts.slice(r.idx[mv.from], r.idx[mv.to] + 1) : null;
                return (
                  <g key={r.l.id} className="ui-ammc__line" data-lit={lineLit(r.l.id) ? "" : undefined} style={{ "--ui-ammc-c": c, "--ui-ammc-i": i } as CSSProperties}>
                    <path className="ui-ammc__rail ui-ammc__rail--ahead" d={rounded(r.pts, layout.keep)} />
                    {behind.length > 1 ? <path className="ui-ammc__rail" d={rounded(behind, layout.keep)} /> : null}
                    {grow && grow.length > 1 ? (
                      <>
                        <path key={`g${mv!.n}`} className="ui-ammc__rail ui-ammc__rail--grow" d={rounded(grow, layout.keep)} pathLength={1} style={{ animationDuration: `${MOVE}ms` }} />
                        <Light key={`l${mv!.n}`} d={rounded(grow, layout.keep)} ms={MOVE + 200} />
                      </>
                    ) : null}
                  </g>
                );
              })}
              {/* The stations' circles – in the same drawing as the lines, so at any size they sit exactly on them */}
              {layout.list.map((s) => {
                const [x, y] = layout.at(s);
                const via = layout.through.get(s.id) ?? [];
                const lit = focusStation === s.id || (focusLine ? via.includes(focusLine) : false);
                return (
                  <circle
                    key={s.id}
                    className="ui-ammc__ring"
                    cx={x}
                    cy={y}
                    r={5}
                    data-big={via.length > 1 ? "" : undefined}
                    data-state={stationState(s)}
                    data-lit={lit ? "" : undefined}
                    data-open={open?.kind === "station" && open.id === s.id ? "" : undefined}
                    data-dim={anyFocus && !lit ? "" : undefined}
                    style={{ "--ui-ammc-c": via.length === 1 ? colors.get(via[0]) : "var(--ui-ammc-hub)" } as CSSProperties}
                  />
                );
              })}
            </svg>

            {/* The stations – a hit area over each circle, and its name */}
            {layout.list.map((s) => {
              const [x, y] = layout.at(s);
              const via = layout.through.get(s.id) ?? [];
              const big = via.length > 1;
              const state = stationState(s);
              const isOpen = open?.kind === "station" && open.id === s.id;
              const lit = focusStation === s.id || (focusLine ? via.includes(focusLine) : false);
              const c = via.length === 1 ? colors.get(via[0])! : "var(--ui-ammc-hub)";
              const names = via.map((id) => layout.routes.get(id)?.l.name).filter(Boolean);
              return (
                <button
                  key={s.id}
                  type="button"
                  className="ui-ammc__station"
                  data-big={big ? "" : undefined}
                  data-state={state}
                  data-side={layout.side.get(s.id)}
                  data-lit={lit ? "" : undefined}
                  data-dim={anyFocus && !lit ? "" : undefined}
                  style={{ left: x, top: y, "--ui-ammc-c": c } as CSSProperties}
                  aria-expanded={isOpen}
                  aria-label={`${s.label}${big ? " – interchange" : ""}, ${names.join(" and ")} line${names.length > 1 ? "s" : ""}, ${state === "now" ? "a train is here" : state === "done" ? "passed" : state === "waiting" ? "waiting for you" : state === "failed" ? "failed" : "not reached yet"}`}
                  onPointerEnter={() => setHover({ station: s.id })}
                  onPointerLeave={() => setHover(null)}
                  onFocus={() => setHover({ station: s.id })}
                  onBlur={() => setHover(null)}
                  onClick={(e) => {
                    const el = e.currentTarget;
                    const next = isOpen ? null : { kind: "station" as const, id: s.id, el, kb: e.detail === 0 };
                    setOpen(next);
                    onSelect?.(next ? { station: s } : null);
                  }}
                >
                  <span className="ui-ammc__dot" />
                  <span className="ui-ammc__name" dir="auto">
                    {s.label}
                  </span>
                </button>
              );
            })}

            {/* The trains – one per line, at its station or gliding to the next */}
            {[...layout.routes.values()].map((r) => {
              const c = colors.get(r.l.id)!;
              const mv = moving.get(r.l.id);
              // No train on a line that hasn't started or has arrived – unless it's still gliding in
              if (!mv && (r.l.status === "idle" || r.l.status === "done")) return null;
              return (
                <Train
                  key={r.l.id}
                  id={r.l.id}
                  color={c}
                  busy={r.l.status !== "done" && r.l.status !== "idle"}
                  at={r.pts[r.idx[r.pos]]}
                  path={mv ? rounded(r.pts.slice(r.idx[mv.from], r.idx[mv.to] + 1), layout.keep) : undefined}
                  n={mv?.n ?? 0}
                  dim={anyFocus && !lineLit(r.l.id)}
                  onArrive={() => mv && done(r.l.id, mv.n)}
                />
              );
            })}
          </div>
        ) : (
          <p className="ui-ammc__empty">{L.empty}</p>
        )}
      </div>

      {/* A station's card */}
      {openStation && open ? (
        <Card anchor={open.el} bounds={root} label={openStation.label} focusIn={open.kb} onClose={close}>
          {(() => {
            const via = layout.through.get(openStation.id) ?? [];
            const state = stationState(openStation);
            const label = { now: L.stateNow, done: L.stateDone, ahead: L.stateAhead, waiting: L.stateWaiting, failed: L.stateFailed }[state];
            return (
              <>
                <div className="ui-ammc__card-top">
                  <span className="ui-ammc__chip">{via.length > 1 ? L.interchange : L.station}</span>
                  <span className="ui-ammc__chip" data-state={state}>
                    {label}
                  </span>
                  {openStation.duration ? <span className="ui-ammc__card-time">{openStation.duration}</span> : null}
                  <button type="button" className="ui-ammc__card-close" aria-label={L.close} onClick={() => close(true)}>
                    <CloseIcon />
                  </button>
                </div>
                <p className="ui-ammc__card-title" dir="auto">
                  {openStation.label}
                </p>
                {openStation.detail ? (
                  <p className="ui-ammc__card-text" dir="auto">
                    {openStation.detail}
                  </p>
                ) : null}
                <ul className="ui-ammc__card-list" aria-label={L.linesAria}>
                  {via.map((id) => {
                    const r = layout.routes.get(id)!;
                    const i = r.ids.indexOf(openStation.id);
                    return (
                      <li key={id} style={{ "--ui-ammc-c": colors.get(id) } as CSSProperties}>
                        <span className="ui-ammc__swatch" aria-hidden="true" />
                        <span className="ui-ammc__card-who" dir="auto">
                          {r.l.name}
                        </span>
                        <span className="ui-ammc__card-muted">
                          {L.stopOf(i + 1, r.ids.length)}
                        </span>
                      </li>
                    );
                  })}
                </ul>
                {openStation.tools?.length ? (
                  <ul className="ui-ammc__card-tools" aria-label={L.toolsAria}>
                    {openStation.tools.map((t, k) => (
                      <li key={k}>
                        <span className="ui-ammc__tile" aria-hidden="true">
                          {t.logo ?? <b>{Array.from(t.name)[0]?.toUpperCase()}</b>}
                        </span>
                        <span dir="auto">{t.name}</span>
                      </li>
                    ))}
                  </ul>
                ) : null}
                {state === "waiting" && (onApprove || onReject) ? (
                  <div className="ui-ammc__card-actions">
                    {onReject ? (
                      <button
                        type="button"
                        className="ui-ammc__btn"
                        onClick={() => {
                          onReject(openStation);
                          close(true);
                        }}
                      >
                        {L.reject}
                      </button>
                    ) : null}
                    {onApprove ? (
                      <button
                        type="button"
                        className="ui-ammc__btn ui-ammc__btn--primary"
                        onClick={() => {
                          onApprove(openStation);
                          close(true);
                        }}
                      >
                        {L.approve}
                      </button>
                    ) : null}
                  </div>
                ) : null}
              </>
            );
          })()}
        </Card>
      ) : null}

      {/* A line's card */}
      {openLine && open ? (
        <Card anchor={open.el} bounds={root} label={openLine.l.name} focusIn={open.kb} onClose={close}>
          <div className="ui-ammc__card-top">
            <Mark id={openLine.l.id} color={colors.get(openLine.l.id)!} busy={openLine.l.status !== "done" && openLine.l.status !== "idle"} />
            <p className="ui-ammc__card-name" dir="auto">
              {openLine.l.name}
            </p>
            <button type="button" className="ui-ammc__card-close" aria-label={L.close} onClick={() => close(true)}>
              <CloseIcon />
            </button>
          </div>
          {openLine.l.model ? (
            <p className="ui-ammc__card-model">
              {openLine.l.logo ? (
                <span className="ui-ammc__tile" aria-hidden="true">
                  {openLine.l.logo}
                </span>
              ) : null}
              <span dir="auto">{openLine.l.model}</span>
            </p>
          ) : null}
          <ol className="ui-ammc__card-stops" style={{ "--ui-ammc-c": colors.get(openLine.l.id) } as CSSProperties}>
            {openLine.ids.map((id, i) => {
              const s = layout.byId.get(id)!;
              const passed = i < progress(openLine);
              const here = i === openLine.pos && openLine.l.status !== "done";
              return (
                <li key={id} data-passed={passed ? "" : undefined} data-here={here ? "" : undefined}>
                  <span className="ui-ammc__stop-dot" aria-hidden="true" />
                  <span dir="auto">{s.label}</span>
                  {here ? <span className="ui-ammc__chip" data-state="now">{L.now}</span> : null}
                </li>
              );
            })}
          </ol>
        </Card>
      ) : null}
    </section>
  );
}

export default AgentMetroMap;

/* ---------- A train ---------- */

function Train({
  id,
  color,
  busy,
  at,
  path,
  n,
  dim,
  onArrive,
}: {
  id: string;
  color: string;
  busy: boolean;
  at: Pt;
  path?: string;
  n: number;
  dim: boolean;
  onArrive: () => void;
}) {
  const ref = useRef<HTMLSpanElement>(null);
  const probe = useRef<SVGPathElement>(null);
  const arrive = useRef(onArrive);
  arrive.current = onArrive;
  // Gliding along the line: the point on the path for the eased progress, every frame
  useLayoutEffect(() => {
    const el = ref.current;
    const p = probe.current;
    if (!el) return;
    if (!path || !p || window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
      el.style.transform = `translate(${at[0]}px, ${at[1]}px) translate(-50%, -50%)`;
      if (path) arrive.current();
      return;
    }
    const len = p.getTotalLength();
    const start = performance.now();
    let raf = 0;
    const ease = (t: number) => (t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2);
    const step = (now: number) => {
      const t = Math.min(1, (now - start) / MOVE);
      const q = p.getPointAtLength(len * ease(t));
      el.style.transform = `translate(${q.x}px, ${q.y}px) translate(-50%, -50%)`;
      if (t < 1) raf = requestAnimationFrame(step);
      else arrive.current();
    };
    raf = requestAnimationFrame(step);
    return () => cancelAnimationFrame(raf);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [path, n, at[0], at[1]]);
  return (
    <>
      {path ? (
        <svg className="ui-ammc__probe" aria-hidden="true">
          <path ref={probe} d={path} />
        </svg>
      ) : null}
      <span ref={ref} className="ui-ammc__train" data-dim={dim ? "" : undefined} style={{ "--ui-ammc-c": color } as CSSProperties} aria-hidden="true">
        <Mark id={id} color={color} busy={busy} />
      </span>
    </>
  );
}

/* ---------- Styles ---------- */

const css = /* css */ `
/* Colors and motion as variables – override them on .ui-ammc */
.ui-ammc, .ui-ammc__card {
  --ui-ammc-card: var(--aui-surface, #ffffff);
  --ui-ammc-strong: var(--aui-ink, #000000);
  --ui-ammc-ink: var(--aui-ink, rgba(0, 0, 0, 0.88));
  --ui-ammc-text: var(--aui-muted, rgba(0, 0, 0, 0.61));
  --ui-ammc-muted: var(--aui-muted, rgba(0, 0, 0, 0.45));
  --ui-ammc-faint: rgba(0, 0, 0, 0.27);
  --ui-ammc-line: var(--aui-border, rgba(0, 0, 0, 0.06));
  --ui-ammc-tag: rgba(0, 0, 0, 0.04);
  --ui-ammc-box: #ffffff;
  /* The interchanges' ring – a dark grey, never black */
  --ui-ammc-hub: rgba(0, 0, 0, 0.55);
  --ui-ammc-blue: rgba(0, 96, 226, 0.85);
  --ui-ammc-run-fg: #006dcbf2;
  --ui-ammc-run-bg: rgba(0, 96, 226, 0.08);
  --ui-ammc-ok-fg: #007d2ee0;
  --ui-ammc-ok-bg: #00a43319;
  --ui-ammc-warn: #e8a200;
  --ui-ammc-warn-fg: var(--aui-warning, #b25e00);
  --ui-ammc-warn-bg: #ff9c0029;
  --ui-ammc-bad: #e5484d;
  --ui-ammc-bad-fg: #d72400da;
  --ui-ammc-bad-bg: #f52b0018;
  --ui-ammc-focus: rgba(0, 96, 226, 0.7);
  --ui-ammc-shadow: 0 0 0 0.5px var(--aui-border, rgba(0, 0, 0, 0.06)), 0 1px 1px -1px rgba(0, 0, 0, 0.1), 0 1px 2px 0 rgba(0, 0, 0, 0.05);
  --ui-ammc-shadow-on: 0 0 0 0.5px rgba(0, 0, 0, 0.14), 0 1px 1px -1px rgba(0, 0, 0, 0.12), 0 2px 4px 0 rgba(0, 0, 0, 0.06);
  --ui-ammc-pop: 0 0 0 0.5px rgba(0, 0, 0, 0.08), 0 12px 28px -10px rgba(0, 0, 0, 0.18), 0 1px 2px rgba(0, 0, 0, 0.05);
  --ui-ammc-ease: cubic-bezier(0.32, 0.72, 0.24, 1);
}
.ui-ammc {
  position: relative;
  box-sizing: border-box;
  display: grid;
  gap: 16px;
  width: 100%;
  padding: 20px 22px 18px;
  border-radius: calc(var(--aui-radius-lg, 10px) + 4px);
  background: var(--aui-surface, var(--ui-ammc-card));
  box-shadow: var(--aui-shadow-card, var(--ui-ammc-shadow));
  font-family: var(--aui-font, "Inter", "InterVariable", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif);
  font-size: 13px;
  line-height: 20px;
  letter-spacing: -0.15px;
  color: var(--ui-ammc-text);
  text-align: left;
  -webkit-font-smoothing: antialiased;
}
.ui-ammc *, .ui-ammc *::before, .ui-ammc *::after { box-sizing: border-box; }
.ui-ammc p { margin: 0; }
.ui-ammc svg { display: block; flex: none; }
.ui-ammc b { font-weight: 500; color: var(--ui-ammc-strong); }
/* A light reset – :where keeps it below every class, so the buttons' own fills always win */
:where(.ui-ammc, .ui-ammc__card) button { margin: 0; padding: 0; border: 0; background: none; font: inherit; letter-spacing: inherit; color: inherit; cursor: pointer; -webkit-tap-highlight-color: transparent; }

/* ----- The header: the title and the lines ----- */
.ui-ammc__head { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 16px; min-width: 0; }
.ui-ammc__title { flex: 1 1 auto; min-width: min(140px, 100%); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.ui-ammc__legend { display: flex; flex-wrap: wrap; gap: 6px; margin: 0; padding: 0; list-style: none; }
.ui-ammc__legend-item { display: inline-flex; align-items: center; gap: 7px; max-width: 220px; height: 28px; padding: 0 8px 0 9px; border-radius: 7px; background: var(--ui-ammc-box); box-shadow: var(--ui-ammc-shadow); color: var(--ui-ammc-ink); font-size: 12px; font-weight: 500; transition: box-shadow 200ms ease, opacity 260ms ease; }
.ui-ammc__legend-item:hover, .ui-ammc__legend-item[aria-expanded="true"] { box-shadow: var(--ui-ammc-shadow-on); }
.ui-ammc__legend-item:focus-visible { outline: 2px solid var(--ui-ammc-focus); outline-offset: 2px; }
.ui-ammc__legend-item[data-dim] { opacity: 0.45; }
.ui-ammc__legend-name { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.ui-ammc__swatch { flex: none; width: 12px; height: 3px; border-radius: 2px; background: var(--ui-ammc-c); }
.ui-ammc__tile { display: grid; flex: none; place-items: center; width: 18px; height: 18px; border-radius: 5px; background: var(--ui-ammc-box); box-shadow: 0 0 0 0.5px rgba(0, 0, 0, 0.1), 0 1px 2px rgba(0, 0, 0, 0.08); }
.ui-ammc__tile > svg, .ui-ammc__tile > img { width: 11px; height: 11px; }
.ui-ammc__tile > b { font-size: 9px; line-height: 1; color: var(--ui-ammc-text); }

/* The pixel mark */
.ui-ammc__mark { display: grid; grid-template-columns: repeat(3, 3px); grid-auto-rows: 3px; gap: 1.5px; place-content: center; width: 16px; height: 16px; flex: none; }
.ui-ammc__mark i { border-radius: 0.75px; background: var(--ui-ammc-c); opacity: 0; }
.ui-ammc__mark i[data-on] { opacity: 1; }
.ui-ammc__mark[data-busy] i { animation: ui-ammc-pixel 1.2s ease-in-out infinite both; }
.ui-ammc__mark[data-busy] i:not([data-on]) { opacity: 0.16; }

/* ----- The map: never scrolls – the columns narrow, then it scales down to fit ----- */
.ui-ammc__track { min-width: 0; overflow: hidden; }
.ui-ammc__canvas { position: relative; direction: ltr; margin: 0 auto; }
.ui-ammc__empty { padding: 24px 0; font-size: 13px; color: var(--ui-ammc-muted); text-align: center; }

/* The lines: thick, round, the stretch ahead faint */
.ui-ammc__lines { position: absolute; inset: 0; overflow: visible; pointer-events: none; }
.ui-ammc__line { transition: opacity 260ms ease; animation: ui-ammc-fade 500ms ease calc(80ms + var(--ui-ammc-i, 0) * 90ms) backwards; }
.ui-ammc__rail { fill: none; stroke: var(--ui-ammc-c); stroke-width: 2.25; stroke-linecap: round; stroke-linejoin: round; }
/* The stretch ahead: the same line, only see-through – where the train has been it's the full color */
.ui-ammc__rail--ahead { stroke-opacity: 0.24; }
.ui-ammc__rail--grow { stroke-dasharray: 1; animation: ui-ammc-draw ease-in-out both; }
.ui-ammc__canvas[data-focus] .ui-ammc__line:not([data-lit]) { opacity: 0.25; }
.ui-ammc__light path { fill: none; stroke: #ffffff; stroke-width: 2.25; stroke-linecap: butt; stroke-opacity: 0.28; stroke-dasharray: 0 2000; }
.ui-ammc__probe { position: absolute; width: 0; height: 0; overflow: hidden; }

/* ----- A station ----- */
.ui-ammc__station { position: absolute; z-index: 2; display: block; width: 0; height: 0; transition: opacity 260ms ease; animation: ui-ammc-fade 400ms ease 300ms backwards; }
.ui-ammc__station[data-dim] { opacity: 0.35; }
.ui-ammc__dot { position: absolute; left: -7px; top: -7px; width: 14px; height: 14px; border-radius: 50%; }
.ui-ammc__ring { fill: var(--ui-ammc-box); stroke: var(--ui-ammc-c); stroke-width: 2; transform-box: fill-box; transform-origin: center; transition: transform 200ms var(--ui-ammc-ease), stroke 200ms ease, opacity 260ms ease; animation: ui-ammc-fade 400ms ease 300ms backwards; }
.ui-ammc__ring:is([data-lit], [data-open]) { transform: scale(1.15); }
.ui-ammc__ring[data-dim] { opacity: 0.35; }
.ui-ammc__ring[data-state="ahead"] { stroke: color-mix(in srgb, var(--ui-ammc-c) 30%, var(--ui-ammc-card)); }
.ui-ammc__ring[data-big][data-state="ahead"] { stroke: color-mix(in srgb, var(--ui-ammc-hub) 40%, var(--ui-ammc-card)); }
.ui-ammc__ring[data-state="waiting"] { fill: color-mix(in srgb, var(--ui-ammc-warn) 18%, var(--ui-ammc-box)); stroke: var(--ui-ammc-warn); animation: ui-ammc-ask 2s ease-in-out infinite; }
.ui-ammc__ring[data-state="failed"] { fill: color-mix(in srgb, var(--ui-ammc-bad) 14%, var(--ui-ammc-box)); stroke: var(--ui-ammc-bad); }
.ui-ammc__station:focus-visible { outline: none; }
.ui-ammc__station:focus-visible .ui-ammc__dot { outline: 2px solid var(--ui-ammc-focus); outline-offset: 2px; }
/* Its name, on the side it asks for */
/* Names sit on a small patch of the card's color, so a line running past never cuts through them */
.ui-ammc__name { position: absolute; left: 0; top: 0; max-width: 120px; overflow: hidden; padding: 0 3px; border-radius: 4px; background: var(--ui-ammc-card); color: var(--ui-ammc-ink); font-size: 12px; font-weight: 500; line-height: 16px; white-space: nowrap; text-overflow: ellipsis; transition: color 200ms ease; }
.ui-ammc__station[data-side="below"] .ui-ammc__name { transform: translate(-50%, 12px); }
.ui-ammc__station[data-side="above"] .ui-ammc__name { transform: translate(-50%, calc(-100% - 12px)); }
.ui-ammc__station[data-side="right"] .ui-ammc__name { transform: translate(14px, -50%); }
.ui-ammc__station[data-side="left"] .ui-ammc__name { transform: translate(calc(-100% - 14px), -50%); }
.ui-ammc__station[data-side="below-right"] .ui-ammc__name { transform: translate(6px, 8px); }
.ui-ammc__station[data-side="below-left"] .ui-ammc__name { transform: translate(calc(-100% - 6px), 8px); }
.ui-ammc__station[data-side="above-right"] .ui-ammc__name { transform: translate(6px, calc(-100% - 8px)); }
.ui-ammc__station[data-side="above-left"] .ui-ammc__name { transform: translate(calc(-100% - 6px), calc(-100% - 8px)); }
.ui-ammc__station[data-state="ahead"] .ui-ammc__name { color: var(--ui-ammc-muted); }
.ui-ammc__station[data-state="waiting"] .ui-ammc__name { color: var(--ui-ammc-warn-fg); }
.ui-ammc__station[data-state="failed"] .ui-ammc__name { color: var(--ui-ammc-bad-fg); }
.ui-ammc__station[data-state="now"] .ui-ammc__name { color: var(--ui-ammc-strong); }

/* ----- A train: a small white car with the agent's mark ----- */
.ui-ammc__train { position: absolute; left: 0; top: 0; z-index: 3; display: grid; place-items: center; width: 20px; height: 20px; border-radius: 6px; background: linear-gradient(color-mix(in srgb, var(--ui-ammc-c) 14%, transparent), color-mix(in srgb, var(--ui-ammc-c) 14%, transparent)), var(--ui-ammc-box); box-shadow: 0 0 0 0.5px color-mix(in srgb, var(--ui-ammc-c) 45%, transparent), 0 1px 3px rgba(0, 0, 0, 0.08); pointer-events: none; transition: opacity 260ms ease; will-change: transform; }
.ui-ammc__train .ui-ammc__mark { width: 11px; height: 11px; grid-template-columns: repeat(3, 2.5px); grid-auto-rows: 2.5px; gap: 1px; }
.ui-ammc__train[data-dim] { opacity: 0.3; }

/* ----- The card ----- */
.ui-ammc__card { position: fixed; inset: auto; margin: 0; border: 0; overflow: visible; display: grid; gap: 8px; width: min(256px, calc(100vw - 24px)); padding: 10px 10px 11px; border-radius: calc(var(--aui-radius-lg, 10px) - 2px); background: var(--aui-overlay, var(--ui-ammc-card)); box-shadow: var(--aui-shadow-popover, var(--ui-ammc-pop)); color: var(--ui-ammc-text); font-family: var(--aui-font, "Inter", "InterVariable", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif); font-size: 12px; line-height: 16px; letter-spacing: -0.15px; text-align: left; -webkit-font-smoothing: antialiased; animation: ui-ammc-pop 180ms var(--ui-ammc-ease) both; }
.ui-ammc__card:not(:popover-open) { display: none; }
.ui-ammc__card[data-side="above"] { animation-name: ui-ammc-pop-up; }
.ui-ammc__card *, .ui-ammc__card *::before, .ui-ammc__card *::after { box-sizing: border-box; }
.ui-ammc__card p { margin: 0; }
.ui-ammc__card svg { display: block; flex: none; }
.ui-ammc__card-top { display: flex; align-items: center; gap: 4px; min-width: 0; min-height: 20px; }
.ui-ammc__card-name { flex: 1 1 auto; min-width: 0; overflow: hidden; padding-left: 2px; white-space: nowrap; text-overflow: ellipsis; font-size: 13px; line-height: 20px; font-weight: 500; color: var(--ui-ammc-strong); }
.ui-ammc__card-time { color: var(--ui-ammc-muted); font-variant-numeric: tabular-nums; white-space: nowrap; }
.ui-ammc__card-close { display: grid; place-items: center; flex: none; width: 22px; height: 22px; margin: -2px -4px -2px auto; border-radius: 5px; color: var(--ui-ammc-muted); outline: none; }
.ui-ammc__card-close:hover { background: var(--ui-ammc-tag); color: var(--ui-ammc-ink); }
.ui-ammc__card-close:focus-visible { outline: 2px solid var(--ui-ammc-focus); outline-offset: 2px; }
.ui-ammc__card-title { overflow-wrap: anywhere; font-size: 13px; line-height: 18px; font-weight: 500; color: var(--ui-ammc-strong); }
.ui-ammc__card-text { display: -webkit-box; -webkit-line-clamp: 4; -webkit-box-orient: vertical; overflow: hidden; overflow-wrap: anywhere; }
.ui-ammc__card-model { display: flex; align-items: center; gap: 6px; min-width: 0; color: var(--ui-ammc-muted); }
.ui-ammc__card-model > span[dir] { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.ui-ammc__chip { max-width: 100%; overflow: hidden; padding: 1px 6px; border-radius: 5px; background: var(--ui-ammc-tag); color: var(--ui-ammc-text); font-size: 11px; line-height: 16px; white-space: nowrap; text-overflow: ellipsis; }
.ui-ammc__chip[data-state="now"] { background: var(--ui-ammc-run-bg); color: var(--ui-ammc-run-fg); }
.ui-ammc__chip[data-state="done"] { background: var(--ui-ammc-ok-bg); color: var(--ui-ammc-ok-fg); }
.ui-ammc__chip[data-state="waiting"] { background: var(--ui-ammc-warn-bg); color: var(--ui-ammc-warn-fg); }
.ui-ammc__chip[data-state="failed"] { background: var(--ui-ammc-bad-bg); color: var(--ui-ammc-bad-fg); }
.ui-ammc__card-list, .ui-ammc__card-tools { display: grid; gap: 4px; margin: 0; padding: 8px 0 0; border-top: 0.5px solid var(--ui-ammc-line); list-style: none; }
.ui-ammc__card-list > li, .ui-ammc__card-tools > li { display: flex; align-items: center; gap: 6px; min-width: 0; }
.ui-ammc__card-who { min-width: 0; overflow: hidden; color: var(--ui-ammc-ink); font-weight: 500; white-space: nowrap; text-overflow: ellipsis; }
.ui-ammc__card-muted { flex: none; margin-left: auto; color: var(--ui-ammc-muted); font-variant-numeric: tabular-nums; }
.ui-ammc__card-tools > li { color: var(--ui-ammc-ink); }
.ui-ammc__card-tools > li > span[dir] { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
/* A line's stops, as a small strip map */
.ui-ammc__card-stops { position: relative; display: grid; gap: 2px; margin: 0; padding: 8px 0 0; border-top: 0.5px solid var(--ui-ammc-line); list-style: none; }
.ui-ammc__card-stops > li { position: relative; display: flex; align-items: center; gap: 8px; min-height: 20px; padding-left: 2px; color: var(--ui-ammc-muted); }
.ui-ammc__card-stops > li > span[dir] { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.ui-ammc__card-stops > li[data-passed], .ui-ammc__card-stops > li[data-here] { color: var(--ui-ammc-ink); }
.ui-ammc__card-stops > li[data-here] > span[dir] { font-weight: 500; }
.ui-ammc__card-stops > li + li::before { content: ""; position: absolute; left: 6px; top: -9px; width: 3px; height: 14px; border-radius: 2px; background: color-mix(in srgb, var(--ui-ammc-c) 28%, var(--ui-ammc-card)); }
.ui-ammc__card-stops > li[data-passed] + li::before, .ui-ammc__card-stops > li[data-passed] + li[data-here]::before { background: var(--ui-ammc-c); }
.ui-ammc__stop-dot { position: relative; z-index: 1; flex: none; width: 11px; height: 11px; border-radius: 50%; background: var(--ui-ammc-box); box-shadow: inset 0 0 0 2.5px color-mix(in srgb, var(--ui-ammc-c) 30%, var(--ui-ammc-card)); }
.ui-ammc__card-stops > li[data-passed] .ui-ammc__stop-dot, .ui-ammc__card-stops > li[data-here] .ui-ammc__stop-dot { box-shadow: inset 0 0 0 2.5px var(--ui-ammc-c); }
.ui-ammc__card-actions { display: flex; justify-content: flex-end; gap: 6px; padding-top: 8px; border-top: 0.5px solid var(--ui-ammc-line); }
.ui-ammc__btn { display: inline-flex; align-items: center; height: 28px; padding: 0 10px; border-radius: 6px; background: var(--ui-ammc-box); box-shadow: var(--ui-ammc-shadow); color: var(--ui-ammc-strong); font-size: 13px; font-weight: 500; transition: box-shadow 160ms ease, opacity 160ms ease; }
.ui-ammc__btn:hover { box-shadow: var(--ui-ammc-shadow-on); }
.ui-ammc__btn--primary { background: var(--ui-ammc-strong); box-shadow: none; color: var(--ui-ammc-card); }
.ui-ammc__btn--primary:hover { box-shadow: none; opacity: 0.88; }
.ui-ammc__btn:focus-visible { outline: 2px solid var(--ui-ammc-focus); outline-offset: 2px; }

@keyframes ui-ammc-fade { from { opacity: 0; } }
@keyframes ui-ammc-draw { from { stroke-dashoffset: 1; } to { stroke-dashoffset: 0; } }
@keyframes ui-ammc-pixel { 0%, 100% { opacity: 1; } 50% { opacity: 0.2; } }
@keyframes ui-ammc-ask { 0%, 100% { stroke-width: 2; } 50% { stroke-width: 4; } }
@keyframes ui-ammc-pop { from { opacity: 0; transform: translateY(-3px) scale(0.98); } }
@keyframes ui-ammc-pop-up { from { opacity: 0; transform: translateY(3px) scale(0.98); } }

@media (prefers-reduced-motion: reduce) {
  .ui-ammc *, .ui-ammc *::before, .ui-ammc *::after, .ui-ammc__card { animation: none !important; transition: none !important; }
  .ui-ammc__light { display: none; }
}

/* Dark mode: follows a .dark class or data-theme="dark" on any ancestor, e.g. <html> */
:where(.dark, [data-theme="dark"]) .ui-ammc, :where(.dark, [data-theme="dark"]) .ui-ammc__card {
  --ui-ammc-card: var(--aui-surface, #1c1c1e);
  --ui-ammc-strong: var(--aui-ink, #ffffff);
  --ui-ammc-ink: var(--aui-ink, rgba(255, 255, 255, 0.9));
  --ui-ammc-text: var(--aui-muted, rgba(255, 255, 255, 0.62));
  --ui-ammc-muted: var(--aui-muted, rgba(255, 255, 255, 0.46));
  --ui-ammc-faint: rgba(255, 255, 255, 0.28);
  --ui-ammc-line: var(--aui-border, rgba(255, 255, 255, 0.08));
  --ui-ammc-tag: rgba(255, 255, 255, 0.07);
  --ui-ammc-box: #2c2c2f;
  --ui-ammc-hub: rgba(255, 255, 255, 0.62);
  --ui-ammc-blue: rgba(77, 141, 255, 0.9);
  --ui-ammc-run-fg: #7fb0ff;
  --ui-ammc-run-bg: rgba(77, 141, 255, 0.14);
  --ui-ammc-ok-fg: #6fd398;
  --ui-ammc-ok-bg: rgba(70, 200, 120, 0.14);
  --ui-ammc-warn: #e6c24d;
  --ui-ammc-warn-fg: #ffb35c;
  --ui-ammc-warn-bg: rgba(255, 170, 60, 0.16);
  --ui-ammc-bad: #ff6369;
  --ui-ammc-bad-fg: #ff8f8a;
  --ui-ammc-bad-bg: rgba(255, 90, 80, 0.16);
  --ui-ammc-focus: rgba(77, 141, 255, 0.8);
  --ui-ammc-shadow: 0 0 0 0.5px rgba(255, 255, 255, 0.08), 0 1px 2px rgba(0, 0, 0, 0.4);
  --ui-ammc-shadow-on: 0 0 0 0.5px rgba(255, 255, 255, 0.2), 0 1px 3px rgba(0, 0, 0, 0.5);
  --ui-ammc-pop: 0 0 0 0.5px rgba(255, 255, 255, 0.1), 0 12px 28px -10px rgba(0, 0, 0, 0.6);
}
:where(.dark, [data-theme="dark"]) .ui-ammc__tile { box-shadow: 0 0 0 0.5px rgba(255, 255, 255, 0.14), 0 1px 2px rgba(0, 0, 0, 0.4); }
`;
