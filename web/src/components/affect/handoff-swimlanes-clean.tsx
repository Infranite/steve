/* affectUI Pro – licensed under https://www.affectui.com/license, not under this project's open-source license. Don't copy it out of this project. */
"use client";

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from "react";

/*
 * Handoff Swimlanes – who does what in an agent run, and where the work changes hands, in a single self-contained file.
 * A process diagram with one lane per participant – you, every agent, every tool:
 *   · each task is a box in the lane of whoever does it, in the order the work happens, left to right
 *   · a handoff is an arrow from one box to the next – across lanes when the work changes hands
 *   · an approval is a diamond; the run starts at a thin circle and ends at a thick one
 *   · done boxes are quiet, the running one shimmers in its agent's color, waiting is amber, failed is red
 *   · a light runs along every handoff that's happening right now
 * Click a box, a diamond or a lane and its card opens under it – an approval waiting for you can be approved right there.
 * The styles are injected below, so no extra files are needed.
 */

export type SwimLane = {
  id: string;
  name: string;
  /** person – you or a teammate, the full pixel mark; agent – its own pixel mark; tool – its logo */
  kind?: "person" | "agent" | "tool";
  /** What it does here – "Plans", "Writes code" */
  role?: string;
  /** A logo instead of the pixel mark – e.g. the tool's */
  logo?: ReactNode;
  /** The agent's color – by default the first agent is blue, the others take the palette in order */
  color?: string;
  /** A line on what it does, in its card */
  description?: string;
};

export type SwimStatus = "queued" | "active" | "waiting" | "done" | "failed" | "skipped";

export type SwimTask = {
  id: string;
  /** The lane it sits in */
  lane: string;
  title: string;
  /** queued by default */
  status?: SwimStatus;
  /** task – a box; gate – an approval diamond; start / end – the run's start and end circles */
  kind?: "task" | "gate" | "start" | "end";
  /** The tasks that hand over to this one – by default the one before it in the list; [] starts a new branch */
  after?: string[];
  /** How long it took or has been running – "2m 10s" */
  duration?: string;
  /** In its card: what it did, what came out, why it failed */
  detail?: string;
};

export type HandoffSwimlanesLabels = {
  empty: string;
  countOf: (done: number, total: number) => string;
  statusQueued: string;
  statusActive: string;
  statusWaiting: string;
  statusDone: string;
  statusFailed: string;
  statusSkipped: string;
  stateFailed: string;
  stateWaiting: string;
  stateActive: string;
  stateDone: string;
  stateQueued: string;
  kindPerson: string;
  kindAgent: string;
  kindTool: string;
  nodeApproval: string;
  nodeStart: string;
  nodeEnd: string;
  nodeTask: string;
  from: string;
  to: string;
  working: string;
  idle: string;
  tasks: string;
  done: string;
  handedIn: string;
  handedOut: string;
  approve: string;
  reject: string;
  close: string;
};

const DEFAULT_SWIM_LABELS: HandoffSwimlanesLabels = {
  empty: "Nothing to hand over yet",
  countOf: (done, total) => `${done} of ${total}`,
  statusQueued: "Queued",
  statusActive: "Running",
  statusWaiting: "Waiting",
  statusDone: "Done",
  statusFailed: "Failed",
  statusSkipped: "Skipped",
  stateFailed: "Failed",
  stateWaiting: "Waiting for you",
  stateActive: "Running",
  stateDone: "Done",
  stateQueued: "Not started",
  kindPerson: "Person",
  kindAgent: "Agent",
  kindTool: "Tool",
  nodeApproval: "Approval",
  nodeStart: "Start",
  nodeEnd: "End",
  nodeTask: "Task",
  from: "From",
  to: "To",
  working: "Working",
  idle: "Idle",
  tasks: "Tasks",
  done: "Done",
  handedIn: "Handed to it",
  handedOut: "Handed on",
  approve: "Approve",
  reject: "Reject",
  close: "Close",
};

export type HandoffSwimlanesProps = {
  lanes: SwimLane[];
  tasks: SwimTask[];
  title?: string;
  /** A click or Enter on a task – its card opens; null when it closes */
  onSelect?: (task: SwimTask | null) => void;
  /** Shows Approve and Reject in the card of a gate that's waiting */
  onApprove?: (task: SwimTask) => void;
  onReject?: (task: SwimTask) => void;
  /** Height of a lane in px – 60 by default, 48 at least; lower it when the diagram shares the page with more */
  laneHeight?: number;
  /** Room in px the diagram may fill in height – when the width alone would scale it down, it grows back into this room (up to its own size) and scrolls sideways instead */
  fitHeight?: number;
  /** Localized UI labels overriding built-in English defaults */
  labels?: Partial<HandoffSwimlanesLabels>;
  className?: string;
};

/* ---------- Helpers ---------- */

/** Twinkle order of a pixel mark – a diagonal wave */
const WAVE = [0, 120, 240, 120, 240, 360, 240, 360, 480];
/** Each agent's own pixel mark: a 3×3 pattern, mirrored left to right, from its id – never fewer than five squares */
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
/** The agents after the first take these in order */
const COLORS = ["rgba(166, 81, 240, 0.85)", "rgba(20, 179, 240, 0.85)", "rgba(95, 200, 138, 0.9)", "rgba(238, 62, 158, 0.8)", "rgba(94, 106, 210, 0.85)", "rgba(20, 160, 150, 0.85)"];

/* Geometry, px */
const LANE_HEIGHT = 60;
const BOX_W = 104;
const COL = 136;
const GATE_COL = 64;
/** The start sits at the left of its column, the end at the right of a wider one */
const START_COL = 30;
const END_COL = 64;
const DIAMOND = 26;
const EVENT = 18;

/* ---------- Marks and icons ---------- */

function Mark({ lane, busy, color }: { lane: SwimLane; busy?: boolean; color: string }) {
  if (lane.logo) return <span className="ui-hsc__logo">{lane.logo}</span>;
  const cells = lane.kind === "person" ? Array(9).fill(1) : pattern(lane.id);
  return (
    <span className="ui-hsc__mark" data-busy={busy && lane.kind !== "person" ? "" : undefined} style={{ "--ui-hsc-c": color } as CSSProperties} aria-hidden="true">
      {cells.map((on, i) => (
        <i key={i} data-on={on ? "" : undefined} style={{ animationDelay: `${WAVE[i]}ms` }} />
      ))}
    </span>
  );
}

/* Icons: Hugeicons Free (MIT, © Hugeicons, hugeicons.com), redrawn at 12px */
const Glyph = ({ status }: { status: SwimStatus }) => {
  if (status === "done")
    return (
      <svg className="ui-hsc__glyph" width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
        <path d="M5 12.5 9.5 17 19 7" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
    );
  if (status === "failed")
    return (
      <svg className="ui-hsc__glyph" width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
        <path d="M17 7 7 17M7 7l10 10" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" />
      </svg>
    );
  if (status === "waiting")
    return (
      <svg className="ui-hsc__glyph" width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
        <circle cx="12" cy="12" r="8.5" stroke="currentColor" strokeWidth="2" />
        <path d="M12 7.5V12l3 2" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
    );
  if (status === "skipped")
    return (
      <svg className="ui-hsc__glyph" width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
        <path d="M6 12h12" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" />
      </svg>
    );
  return null;
};
const CloseIcon = () => (
  <svg width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
    <path d="M18 6 6 18M6 6l12 12" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
  </svg>
);
const ArrowIcon = () => (
  <svg width="12" height="12" viewBox="0 0 24 24" fill="none" aria-hidden="true">
    <path d="M5 12h14m-5-5 5 5-5 5" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
  </svg>
);

/* ---------- The light along a handoff ---------- */

/**
 * A short light running along a handoff that's happening now – as thick as the line, full at its head and fading out
 * to nothing behind it: several dashes of growing length end at the same head, each faint, so they stack up to full
 * there and thin out towards the tail – and bend with the line's rounded corners
 */
const TAIL = 56;
const LAYERS = 8;
function Light({ d, delay }: { d: string; delay: number }) {
  const refs = useRef<(SVGPathElement | null)[]>([]);
  useLayoutEffect(() => {
    const layer = refs.current.filter(Boolean) as SVGPathElement[];
    if (!layer.length || typeof layer[0].animate !== "function") return;
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    const len = layer[0].getTotalLength();
    const ms = Math.max(700, Math.min(1600, len * 6));
    const anims = layer.map((el, k) => {
      const l = (TAIL * (k + 1)) / LAYERS;
      el.style.strokeDasharray = `${l} ${len + TAIL * 2}`;
      // The head runs from the start to past the end, so the tail follows it out
      return el.animate([{ strokeDashoffset: l }, { strokeDashoffset: -(len + TAIL) + l }], {
        duration: ms,
        delay,
        endDelay: 700,
        iterations: Infinity,
        easing: "cubic-bezier(0.45, 0, 0.3, 1)",
        fill: "both",
      });
    });
    return () => anims.forEach((a) => a.cancel());
  }, [d, delay]);
  return (
    <g className="ui-hsc__light">
      {Array.from({ length: LAYERS }, (_, k) => (
        <path key={k} ref={(el) => void (refs.current[k] = el)} d={d} />
      ))}
    </g>
  );
}

/* ---------- The card: in the top layer, so no scroller or card edge cuts it ---------- */

function Card({
  anchor,
  bounds,
  clip,
  label,
  focusIn,
  onClose,
  children,
}: {
  anchor: HTMLElement;
  bounds: { current: HTMLElement | null };
  /** The sideways scroller – once its anchor is scrolled out of it, the card closes */
  clip: { current: HTMLElement | null };
  label: string;
  /** Opened with the keyboard – focus moves to Approve, so it's one key away */
  focusIn?: boolean;
  onClose: (back?: boolean) => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (focusIn) (ref.current?.querySelector<HTMLElement>(".ui-hsc__btn--primary") ?? ref.current?.querySelector<HTMLElement>(".ui-hsc__btn"))?.focus();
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
      const view = clip.current?.getBoundingClientRect();
      if (view && (a.right < view.left + 8 || a.left > view.right - 8)) {
        onClose();
        return;
      }
      const box = (bounds.current ?? document.body).getBoundingClientRect();
      const w = el.offsetWidth;
      const h = el.offsetHeight;
      const lo = Math.max(8, box.left);
      const hi = Math.min(window.innerWidth - 8, box.right);
      let left = Math.min(Math.max(a.left + a.width / 2 - w / 2, lo), Math.max(lo, hi - w));
      // Below if there's room on screen, otherwise above
      let top = a.bottom + 8;
      let side = "below";
      if (top + h > window.innerHeight - 8 && a.top - 8 - h > 8) {
        top = a.top - 8 - h;
        side = "above";
      }
      left = Math.round(left);
      el.style.left = `${left}px`;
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
  }, [anchor, bounds, clip, onClose]);
  // A click anywhere else closes it – a box or a lane opens its own instead
  useEffect(() => {
    const down = (e: PointerEvent) => {
      const t = e.target as Element;
      if (ref.current?.contains(t) || anchor.contains(t) || t.closest?.(".ui-hsc__node, .ui-hsc__lane-btn")) return;
      onClose();
    };
    // Esc closes it from anywhere – also while focus is still on what opened it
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
    <div
      ref={ref}
      popover="manual"
      role="dialog"
      aria-label={label}
      className="ui-hsc__card"
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          onClose(true);
        }
      }}
    >
      {children}
    </div>
  );
}

/* ---------- The diagram ---------- */

type Node = { t: SwimTask; status: SwimStatus; kind: NonNullable<SwimTask["kind"]>; col: number; lane: number; x: number; y: number; w: number };
type Edge = { from: Node; to: Node; d: string; head: string; state: "done" | "live" | "next" };

export function HandoffSwimlanes({ lanes, tasks, title = "Handoffs", onSelect, onApprove, onReject, laneHeight, fitHeight, labels, className }: HandoffSwimlanesProps) {
  const L: HandoffSwimlanesLabels = { ...DEFAULT_SWIM_LABELS, ...labels };
  const statusMap: Record<SwimStatus, string> = {
    queued: L.statusQueued,
    active: L.statusActive,
    waiting: L.statusWaiting,
    done: L.statusDone,
    failed: L.statusFailed,
    skipped: L.statusSkipped,
  };
  const kindMap: Record<NonNullable<SwimLane["kind"]>, string> = {
    person: L.kindPerson,
    agent: L.kindAgent,
    tool: L.kindTool,
  };
  const LANE = Math.max(48, laneHeight ?? LANE_HEIGHT);
  const root = useRef<HTMLElement>(null);
  const scroller = useRef<HTMLDivElement>(null);

  // The track's width decides how much room the lane names get
  const [w, setW] = useState(0);
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setW(el.clientWidth));
    ro.observe(el);
    setW(el.clientWidth);
    return () => ro.disconnect();
  }, []);
  const narrow = w > 0 && w < 520;
  const LABEL = narrow ? 44 : 112;

  // Each lane's color: people in ink, tools grey, the first agent blue and the others the palette
  const colors = useMemo(() => {
    let n = 0;
    return new Map(
      lanes.map((l) => {
        const kind = l.kind ?? "agent";
        const c = l.color ?? (kind === "person" ? "var(--ui-hsc-person)" : kind === "tool" ? "var(--ui-hsc-tool)" : n++ === 0 ? "var(--ui-hsc-blue)" : COLORS[(n - 2) % COLORS.length]);
        return [l.id, c];
      }),
    );
  }, [lanes]);

  const layout = useMemo(() => {
    const laneAt = new Map(lanes.map((l, i) => [l.id, i]));
    const shown = tasks.filter((t, i, all) => laneAt.has(t.lane) && all.findIndex((o) => o.id === t.id) === i);
    const ids = new Set(shown.map((t) => t.id));
    // Who hands over to whom: the listed ones, or the one before it
    const deps = new Map(shown.map((t, i) => [t.id, (t.after ?? (i > 0 ? [shown[i - 1].id] : [])).filter((d) => ids.has(d) && d !== t.id)]));
    // Column: one after the latest task handing over to it – loops are cut where they close
    const col = new Map<string, number>();
    const seen = new Set<string>();
    const place = (id: string): number => {
      if (col.has(id)) return col.get(id)!;
      if (seen.has(id)) return 0;
      seen.add(id);
      const c = Math.max(-1, ...deps.get(id)!.map(place)) + 1;
      col.set(id, c);
      return c;
    };
    shown.forEach((t) => place(t.id));
    const cols = Math.max(0, ...col.values()) + (shown.length ? 1 : 0);
    // A column is as wide as its widest kind – boxes need room, diamonds and circles less
    const widths = Array.from({ length: cols }, (_, c) =>
      Math.max(START_COL, ...shown.filter((t) => col.get(t.id) === c).map((t) => (t.kind === "gate" ? GATE_COL : t.kind === "start" ? START_COL : t.kind === "end" ? END_COL : COL))),
    );
    // Room to spare spreads out over the columns, so the diagram fills the card
    const natural = LABEL + 8 + widths.reduce((a, b) => a + b, 0) + 4;
    // The scroller reaches into the card's padding – 18px on each side
    const room = w - 36;
    const spare = cols && room - 2 > natural ? Math.min(room - 2 - natural, cols * 72) / cols : 0;
    widths.forEach((_, c) => (widths[c] += spare));
    // Short of room, the task columns give up to 12px each – past that the whole diagram scales a little, so the gaps keep room for a clear run into each arrowhead
    const taskCols = widths.filter((x) => x >= COL).length;
    const squeeze = w && room < natural && taskCols ? Math.min(12, (natural - room + 2) / taskCols) : 0;
    widths.forEach((x, c) => x >= COL && (widths[c] = x - squeeze));
    // The boxes give most of it, the gaps the rest
    const boxW = BOX_W - squeeze * 0.75;
    const left = widths.map((_, c) => LABEL + 8 + widths.slice(0, c).reduce((a, b) => a + b, 0));
    const nodes = new Map<string, Node>(
      shown.map((t) => {
        const c = col.get(t.id)!;
        const kind = t.kind ?? "task";
        const box = kind === "task" ? boxW : kind === "gate" ? DIAMOND : EVENT;
        return [t.id, { t, status: t.status ?? (kind === "start" ? "done" : "queued"), kind, col: c, lane: laneAt.get(t.lane)!, x: kind === "start" ? left[c] : kind === "end" ? left[c] + widths[c] - box - 2 : left[c] + (widths[c] - box) / 2, y: laneAt.get(t.lane)! * LANE + LANE / 2, w: box }];
      }),
    );
    // The handoffs: straight within a lane, an elbow with round corners across lanes, turning just before the target
    const edges: Edge[] = [];
    shown.forEach((t) => {
      const to = nodes.get(t.id)!;
      deps.get(t.id)!.forEach((d) => {
        const from = nodes.get(d)!;
        if (from.col >= to.col) return;
        const x1 = from.x + from.w;
        const x2 = to.x - 1;
        const y1 = from.y;
        const y2 = to.y;
        let d0: string;
        if (Math.abs(y1 - y2) < 1) d0 = `M${x1} ${y1}H${x2 - 6}`;
        else {
          const s = y2 > y1 ? 1 : -1;
          const r = 4;
          // Turn halfway across the gap after the source, so both ends get a good horizontal run
          const gap = Math.min(x2 - x1, Math.max(28, (x2 - x1) / (to.col - from.col)));
          // …but always leave a clear run into the arrowhead, so the last stretch reads as a line, not just a tip
          const mx = Math.max(x1 + r + 1, x2 - Math.max(r + 20, gap / 2));
          d0 = `M${x1} ${y1}H${mx - r}Q${mx} ${y1} ${mx} ${y1 + s * r}V${y2 - s * r}Q${mx} ${y2} ${mx + r} ${y2}H${x2 - 6}`;
        }
        // A filled triangle, its tip on the target
        const head = `M${x2 - 7} ${y2 - 4}L${x2} ${y2}L${x2 - 7} ${y2 + 4}Z`;
        const done = from.status === "done" || from.status === "skipped";
        const state = done && (to.status === "active" || to.status === "waiting") ? "live" : done && to.status !== "queued" ? "done" : "next";
        edges.push({ from, to, d: d0, head, state });
      });
    });
    // Nothing in the lanes yet – they still span the card, with the message in the middle
    const width = cols ? (left[cols - 1] ?? LABEL) + (widths[cols - 1] ?? 0) + 4 : Math.max(LABEL + 160, room);
    // Keyboard order: column by column, top to bottom
    const order = [...nodes.values()].sort((a, b) => a.col - b.col || a.lane - b.lane);
    // Still too wide – the whole diagram scales down to fit, it never scrolls sideways
    const widthFit = w && width > room ? Math.max(0.25, room / width) : 1;
    // Given room in height, it scales back up into it – never past its own size – and the track pans sideways
    const heightFit = fitHeight && lanes.length ? Math.min(1, fitHeight / (lanes.length * LANE)) : 0;
    const fit = Math.max(widthFit, heightFit);
    return { nodes, edges, order, width, height: lanes.length * LANE, boxW, fit, pan: fit > widthFit + 0.001 };
  }, [lanes, tasks, LABEL, w, LANE, fitHeight]);

  // One card at a time – a task's or a lane's
  const [open, setOpen] = useState<{ kind: "task" | "lane"; id: string; el: HTMLElement; kb?: boolean } | null>(null);
  const close = useCallback(
    (back?: boolean) => {
      setOpen((o) => {
        if (back && o) requestAnimationFrame(() => o.el.focus());
        if (o?.kind === "task") onSelect?.(null);
        return null;
      });
    },
    [onSelect],
  );

  const all = [...layout.nodes.values()].filter((n) => n.kind === "task" || n.kind === "gate");
  // A failed task whose work was handed on (a retry, a fix) is behind the run – it counts as done, not as the run failing
  const handedOn = new Set(layout.edges.filter((e) => e.to.status !== "queued").map((e) => e.from.t.id));
  const settled = (n: (typeof all)[number]) => n.status === "done" || n.status === "skipped" || (n.status === "failed" && handedOn.has(n.t.id));
  const done = all.filter(settled).length;
  const state = all.some((n) => n.status === "failed" && !handedOn.has(n.t.id))
    ? "failed"
    : all.some((n) => n.status === "waiting")
      ? "waiting"
      : all.some((n) => n.status === "active")
        ? "active"
        : all.length && done === all.length
          ? "done"
          : "queued";
  const label = { failed: L.stateFailed, waiting: L.stateWaiting, active: L.stateActive, done: L.stateDone, queued: L.stateQueued }[state];
  const busyLanes = new Set(all.filter((n) => n.status === "active").map((n) => n.t.lane));

  const openNode = open?.kind === "task" ? layout.nodes.get(open.id) : undefined;
  const openLane = open?.kind === "lane" ? lanes.find((l) => l.id === open.id) : undefined;

  return (
    <section ref={root} className={["ui-hsc", className].filter(Boolean).join(" ")} aria-label={title}>
      <style href="ui-handoff-swimlanes-clean" precedence="default">
        {css}
      </style>

      <div className="ui-hsc__head">
        <b className="ui-hsc__title" dir="auto">
          {title}
        </b>
        {all.length ? (
          <span className="ui-hsc__sum">
            <span className="ui-hsc__count">
              {L.countOf(done, all.length)}
            </span>
            <span className="ui-hsc__state" data-state={state} role="status">
              {state === "active" ? <span className="ui-hsc__pulse" aria-hidden="true" /> : null}
              {label}
            </span>
          </span>
        ) : null}
      </div>

      <div
        ref={scroller}
        className="ui-hsc__scroll"
        data-narrow={narrow ? "" : undefined}
        data-pan={layout.pan ? "" : undefined}
      >
        {lanes.length ? (
          <div className="ui-hsc__canvas" style={{ width: layout.width, height: layout.height, zoom: layout.fit < 1 ? layout.fit : undefined, "--ui-hsc-label": `${LABEL}px` } as CSSProperties}>
            {/* The lanes – their names stay on the left while the track scrolls */}
            {lanes.map((l) => {
              const c = colors.get(l.id)!;
              const mine = all.filter((n) => n.t.lane === l.id);
              return (
                <div key={l.id} className="ui-hsc__lane" style={{ height: LANE }}>
                  <button
                    type="button"
                    className="ui-hsc__lane-btn"
                    aria-label={`${l.name}${l.role ? `, ${l.role}` : ""} – ${mine.length} ${mine.length === 1 ? "task" : "tasks"}`}
                    aria-expanded={open?.kind === "lane" && open.id === l.id}
                    onClick={(e) => {
                      const el = e.currentTarget;
                      setOpen((o) => (o?.kind === "lane" && o.id === l.id ? null : { kind: "lane", id: l.id, el }));
                    }}
                  >
                    <Mark lane={l} busy={busyLanes.has(l.id)} color={c} />
                    {narrow ? null : (
                      <span className="ui-hsc__lane-text">
                        <span className="ui-hsc__lane-name" dir="auto">
                          {l.name}
                        </span>
                        {l.role ? (
                          <span className="ui-hsc__lane-role" dir="auto">
                            {l.role}
                          </span>
                        ) : null}
                      </span>
                    )}
                  </button>
                </div>
              );
            })}

            {/* Lanes but nothing in them yet */}
            {!layout.nodes.size ? <p className="ui-hsc__empty ui-hsc__empty--over">{L.empty}</p> : null}

            {/* The handoffs */}
            <svg className="ui-hsc__edges" width={layout.width} height={layout.height} viewBox={`0 0 ${layout.width} ${layout.height}`} aria-hidden="true">
              {layout.edges.map((e, i) => (
                <g
                  key={`${e.from.t.id}-${e.to.t.id}`}
                  className="ui-hsc__edge"
                  data-state={e.state}
                  style={{ "--ui-hsc-c": e.to.status === "waiting" ? "var(--ui-hsc-warn)" : colors.get(e.to.t.lane), "--ui-hsc-i": e.from.col } as CSSProperties}
                >
                  <path d={e.d} pathLength={1} />
                  {e.state === "live" ? <Light d={e.d} delay={(i % 3) * 300} /> : null}
                </g>
              ))}
              {/* The arrowheads above every line: a knockout in the background's color, then the head – no line shows on or under it */}
              {layout.edges.map((e) => (
                <g
                  key={`h-${e.from.t.id}-${e.to.t.id}`}
                  className="ui-hsc__edge ui-hsc__edge--head"
                  data-state={e.state}
                  style={{ "--ui-hsc-c": e.to.status === "waiting" ? "var(--ui-hsc-warn)" : colors.get(e.to.t.lane), "--ui-hsc-i": e.from.col } as CSSProperties}
                >
                  <path className="ui-hsc__knock" d={e.head} />
                  <path className="ui-hsc__head" d={e.head} />
                </g>
              ))}
            </svg>

            {/* A hollow dot where the handoffs leave a box – on top of its edge */}
            <svg className="ui-hsc__edges ui-hsc__dots" width={layout.width} height={layout.height} viewBox={`0 0 ${layout.width} ${layout.height}`} aria-hidden="true">
              {[...new Map(layout.edges.filter((e) => e.from.kind !== "start" && e.from.kind !== "gate").map((e) => [e.from.t.id, e])).values()].map((e) => (
                <circle
                  key={e.from.t.id}
                  className="ui-hsc__dot"
                  cx={e.from.x + e.from.w}
                  cy={e.from.y}
                  r={3.25}
                  data-state={layout.edges.some((o) => o.from === e.from && o.state === "live") ? "live" : e.from.status === "done" || e.from.status === "skipped" ? "done" : "next"}
                  style={{ "--ui-hsc-i": e.from.col, "--ui-hsc-c": ((lv) => (lv ? (lv.to.status === "waiting" ? "var(--ui-hsc-warn)" : colors.get(lv.to.t.lane)) : undefined))(layout.edges.find((o) => o.from === e.from && o.state === "live")) } as CSSProperties}
                />
              ))}
            </svg>

            {/* The tasks, approvals and the start and end */}
            {layout.order.map((n) => {
              const lane = lanes[n.lane];
              const c = colors.get(lane.id)!;
              const isOpen = open?.kind === "task" && open.id === n.t.id;
              const name = n.kind === "start" ? `Start – ${n.t.title}` : n.kind === "end" ? `End – ${n.t.title}` : n.t.title;
              const style = {
                left: n.x,
                top: n.y,
                width: n.kind === "task" ? layout.boxW : undefined,
                "--ui-hsc-c": c,
                "--ui-hsc-i": n.col,
              } as CSSProperties;
              return (
                <button
                  key={n.t.id}
                  type="button"
                  className="ui-hsc__node"
                  data-kind={n.kind}
                  data-status={n.status}
                  data-open={isOpen ? "" : undefined}
                  style={style}
                  aria-expanded={isOpen}
                  aria-label={`${name} – ${lane.name}, ${statusMap[n.status]}`}
                  onClick={(e) => {
                    const el = e.currentTarget;
                    const next = isOpen ? null : { kind: "task" as const, id: n.t.id, el, kb: e.detail === 0 };
                    setOpen(next);
                    onSelect?.(next ? n.t : null);
                  }}
                >
                  {n.kind === "task" ? (
                    <span className="ui-hsc__box-text" dir="auto">
                      {n.status === "active" ? <Mark lane={lane} busy color={c} /> : <Glyph status={n.status} />}
                      {n.t.title}
                    </span>
                  ) : n.kind === "gate" ? (
                    <>
                      <span className="ui-hsc__diamond">
                        <Glyph status={n.status} />
                      </span>
                      <span className="ui-hsc__gate-text" dir="auto">
                        {n.t.title}
                      </span>
                    </>
                  ) : (
                    <span className="ui-hsc__event" />
                  )}
                </button>
              );
            })}
          </div>
        ) : (
          <p className="ui-hsc__empty">{L.empty}</p>
        )}
      </div>

      {/* A task's card */}
      {openNode && open ? (
        <Card anchor={open.el} bounds={root} clip={scroller} label={openNode.t.title} focusIn={open.kb} onClose={close}>
          {(() => {
            const lane = lanes[openNode.lane];
            const c = colors.get(lane.id)!;
            const ins = layout.edges.filter((e) => e.to === openNode).map((e) => e.from);
            const outs = layout.edges.filter((e) => e.from === openNode).map((e) => e.to);
            const who = (list: Node[]) =>
              [...new Set(list.map((n) => n.t.lane))].map((id) => {
                const l = lanes.find((o) => o.id === id)!;
                return (
                  <span key={id} className="ui-hsc__card-who">
                    <Mark lane={l} color={colors.get(id)!} />
                    <span dir="auto">{l.name}</span>
                  </span>
                );
              });
            const kind = openNode.kind === "gate" ? L.nodeApproval : openNode.kind === "start" ? L.nodeStart : openNode.kind === "end" ? L.nodeEnd : L.nodeTask;
            const waiting = openNode.kind === "gate" && openNode.status === "waiting";
            return (
              <>
                <div className="ui-hsc__card-top">
                  <span className="ui-hsc__chip">{kind}</span>
                  {openNode.kind === "task" || openNode.kind === "gate" ? (
                    <span className="ui-hsc__chip" data-status={openNode.status}>
                      {statusMap[openNode.status]}
                    </span>
                  ) : null}
                  {openNode.t.duration ? <span className="ui-hsc__card-time">{openNode.t.duration}</span> : null}
                  <button type="button" className="ui-hsc__card-close" aria-label={L.close} onClick={() => close(true)}>
                    <CloseIcon />
                  </button>
                </div>
                <p className="ui-hsc__card-title" dir="auto">
                  {openNode.t.title}
                </p>
                <p className="ui-hsc__card-row">
                  <span className="ui-hsc__card-who">
                    <Mark lane={lane} busy={openNode.status === "active"} color={c} />
                    <span dir="auto">{lane.name}</span>
                  </span>
                  {lane.role ? <span className="ui-hsc__card-muted">{lane.role}</span> : null}
                </p>
                {openNode.t.detail ? (
                  <p className="ui-hsc__card-text" dir="auto">
                    {openNode.t.detail}
                  </p>
                ) : null}
                {ins.length || outs.length ? (
                  <dl className="ui-hsc__card-flow">
                    {ins.length ? (
                      <div>
                        <dt>{L.from}</dt>
                        <dd>{who(ins)}</dd>
                      </div>
                    ) : null}
                    {outs.length ? (
                      <div>
                        <dt>
                          {L.to} <ArrowIcon />
                        </dt>
                        <dd>{who(outs)}</dd>
                      </div>
                    ) : null}
                  </dl>
                ) : null}
                {waiting && (onApprove || onReject) ? (
                  <div className="ui-hsc__card-actions">
                    {onReject ? (
                      <button type="button" className="ui-hsc__btn" onClick={() => {
                          onReject(openNode.t);
                          close(true);
                        }}>
                        {L.reject}
                      </button>
                    ) : null}
                    {onApprove ? (
                      <button type="button" className="ui-hsc__btn ui-hsc__btn--primary" onClick={() => {
                          onApprove(openNode.t);
                          close(true);
                        }}>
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

      {/* A lane's card */}
      {openLane && open ? (
        <Card anchor={open.el} bounds={root} clip={scroller} label={openLane.name} onClose={close}>
          {(() => {
            const mine = all.filter((n) => n.t.lane === openLane.id);
            const handIn = layout.edges.filter((e) => e.to.t.lane === openLane.id && e.from.t.lane !== openLane.id).length;
            const handOut = layout.edges.filter((e) => e.from.t.lane === openLane.id && e.to.t.lane !== openLane.id).length;
            const kind = openLane.kind ?? "agent";
            return (
              <>
                <div className="ui-hsc__card-top">
                  <Mark lane={openLane} busy={busyLanes.has(openLane.id)} color={colors.get(openLane.id)!} />
                  <p className="ui-hsc__card-name" dir="auto">
                    {openLane.name}
                  </p>
                  <button type="button" className="ui-hsc__card-close" aria-label={L.close} onClick={() => close(true)}>
                    <CloseIcon />
                  </button>
                </div>
                <p className="ui-hsc__card-tags">
                  <span className="ui-hsc__chip">{kindMap[kind]}</span>
                  {openLane.role ? <span className="ui-hsc__chip">{openLane.role}</span> : null}
                  {kind !== "person" ? (
                    <span className="ui-hsc__chip" data-status={busyLanes.has(openLane.id) ? "active" : undefined}>
                      {busyLanes.has(openLane.id) ? L.working : L.idle}
                    </span>
                  ) : null}
                </p>
                {openLane.description ? (
                  <p className="ui-hsc__card-text" dir="auto">
                    {openLane.description}
                  </p>
                ) : null}
                <dl className="ui-hsc__card-stats">
                  <div>
                    <dt>{L.tasks}</dt>
                    <dd>{mine.length}</dd>
                  </div>
                  <div>
                    <dt>{L.done}</dt>
                    <dd>{mine.filter((n) => n.status === "done").length}</dd>
                  </div>
                  <div>
                    <dt>{L.handedIn}</dt>
                    <dd>{handIn}</dd>
                  </div>
                  <div>
                    <dt>{L.handedOut}</dt>
                    <dd>{handOut}</dd>
                  </div>
                </dl>
              </>
            );
          })()}
        </Card>
      ) : null}
    </section>
  );
}

export default HandoffSwimlanes;

/* ---------- Styles ---------- */

const css = /* css */ `
/* Colors and motion as variables – override them on .ui-hsc */
.ui-hsc {
  --ui-hsc-card: var(--aui-surface, #ffffff);
  --ui-hsc-strong: var(--aui-ink, #000000);
  --ui-hsc-ink: var(--aui-ink, rgba(0, 0, 0, 0.88));
  --ui-hsc-text: var(--aui-muted, rgba(0, 0, 0, 0.61));
  --ui-hsc-muted: var(--aui-muted, rgba(0, 0, 0, 0.45));
  --ui-hsc-faint: rgba(0, 0, 0, 0.27);
  --ui-hsc-line: var(--aui-border, rgba(0, 0, 0, 0.06));
  --ui-hsc-tag: rgba(0, 0, 0, 0.04);
  --ui-hsc-box: #ffffff;
  --ui-hsc-edge: rgba(0, 0, 0, 0.3);
  --ui-hsc-edge-next: rgba(0, 0, 0, 0.16);
  --ui-hsc-blue: rgba(0, 96, 226, 0.78);
  --ui-hsc-person: rgba(0, 0, 0, 0.88);
  --ui-hsc-tool: rgba(0, 0, 0, 0.45);
  --ui-hsc-run-fg: #006dcbf2;
  --ui-hsc-run-bg: rgba(0, 96, 226, 0.08);
  --ui-hsc-ok-fg: #007d2ee0;
  --ui-hsc-ok-bg: #00a43319;
  --ui-hsc-warn: #e8a200;
  --ui-hsc-warn-fg: var(--aui-warning, #b25e00);
  --ui-hsc-warn-bg: #ff9c0029;
  --ui-hsc-bad: #e5484d;
  --ui-hsc-bad-fg: #d72400da;
  --ui-hsc-bad-bg: #f52b0018;
  --ui-hsc-focus: rgba(0, 96, 226, 0.7);
  --ui-hsc-shadow: 0 0 0 0.5px var(--aui-border, rgba(0, 0, 0, 0.06)), 0 1px 1px -1px rgba(0, 0, 0, 0.1), 0 1px 2px 0 rgba(0, 0, 0, 0.05);
  --ui-hsc-shadow-on: 0 0 0 0.5px rgba(0, 0, 0, 0.14), 0 1px 1px -1px rgba(0, 0, 0, 0.12), 0 2px 4px 0 rgba(0, 0, 0, 0.06);
  --ui-hsc-pop: 0 0 0 0.5px rgba(0, 0, 0, 0.08), 0 12px 28px -10px rgba(0, 0, 0, 0.18), 0 1px 2px rgba(0, 0, 0, 0.05);
  --ui-hsc-ease: cubic-bezier(0.32, 0.72, 0.24, 1);
  position: relative;
  box-sizing: border-box;
  display: grid;
  gap: 12px;
  width: 100%;
  padding: 16px 18px 14px;
  border-radius: calc(var(--aui-radius-lg, 10px) + 4px);
  background: var(--aui-surface, var(--ui-hsc-card));
  box-shadow: var(--aui-shadow-card, var(--ui-hsc-shadow));
  font-family: var(--aui-font, "Inter", "InterVariable", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif);
  font-size: 13px;
  line-height: 20px;
  letter-spacing: -0.15px;
  color: var(--ui-hsc-text);
  text-align: left;
  -webkit-font-smoothing: antialiased;
}
.ui-hsc *, .ui-hsc *::before, .ui-hsc *::after { box-sizing: border-box; }
.ui-hsc p { margin: 0; }
.ui-hsc svg { display: block; flex: none; }
.ui-hsc b { font-weight: 500; color: var(--ui-hsc-strong); }
/* A light reset – :where keeps it below every class, so the buttons' own fills always win */
:where(.ui-hsc, .ui-hsc__card) button { margin: 0; padding: 0; border: 0; background: none; font: inherit; letter-spacing: inherit; color: inherit; cursor: pointer; -webkit-tap-highlight-color: transparent; }

/* ----- The header: title, how far, and the run's state ----- */
.ui-hsc__head { display: flex; flex-wrap: wrap; align-items: center; gap: 4px 12px; min-width: 0; }
.ui-hsc__title { flex: 1 1 0; min-width: min(140px, 100%); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__sum { display: inline-flex; align-items: center; gap: 10px; margin-left: auto; font-size: 12px; line-height: 16px; }
.ui-hsc__count { color: var(--ui-hsc-muted); font-variant-numeric: tabular-nums; white-space: nowrap; }
.ui-hsc__state { display: inline-flex; align-items: center; gap: 5px; height: 20px; padding: 0 7px; border-radius: 5px; background: var(--ui-hsc-tag); color: var(--ui-hsc-text); font-weight: 500; white-space: nowrap; }
.ui-hsc__state[data-state="active"] { background: var(--ui-hsc-run-bg); color: var(--ui-hsc-run-fg); }
.ui-hsc__state[data-state="waiting"] { background: var(--ui-hsc-warn-bg); color: var(--ui-hsc-warn-fg); }
.ui-hsc__state[data-state="done"] { background: var(--ui-hsc-ok-bg); color: var(--ui-hsc-ok-fg); }
.ui-hsc__state[data-state="failed"] { background: var(--ui-hsc-bad-bg); color: var(--ui-hsc-bad-fg); }
.ui-hsc__pulse { width: 6px; height: 6px; border-radius: 50%; background: currentColor; animation: ui-hsc-pulse 1.6s ease-in-out infinite; }

/* ----- The track: never scrolls – the columns narrow, then the whole diagram scales down to fit ----- */
.ui-hsc__scroll { min-width: 0; margin: 0 -18px; padding: 0 18px; overflow: hidden; }
.ui-hsc__scroll[data-pan] { overflow-x: auto; overscroll-behavior-x: contain; }
.ui-hsc__canvas { position: relative; direction: ltr; }
.ui-hsc__empty { padding: 24px 0; font-size: 13px; color: var(--ui-hsc-muted); text-align: center; }
.ui-hsc__empty--over { position: absolute; top: 50%; right: 0; left: var(--ui-hsc-label); z-index: 1; padding: 0; transform: translateY(-50%); }

/* A lane: a hairline between lanes, its name on the left, kept in view while the track scrolls */
.ui-hsc__lane { position: relative; border-top: 0.5px solid var(--ui-hsc-line); }
.ui-hsc__lane-btn { position: sticky; left: 0; z-index: 4; display: flex; align-items: center; gap: 8px; width: var(--ui-hsc-label); height: 100%; padding: 0 8px 0 2px; background: linear-gradient(to right, var(--ui-hsc-card) 88%, transparent); text-align: left; border-radius: 6px; }
.ui-hsc__lane-btn:focus-visible { outline: 2px solid var(--ui-hsc-focus); outline-offset: -2px; }
.ui-hsc__lane-text { display: grid; min-width: 0; }
.ui-hsc__lane-name { overflow: hidden; color: var(--ui-hsc-ink); font-weight: 500; white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__lane-btn:hover .ui-hsc__lane-name { color: var(--ui-hsc-strong); }
.ui-hsc__lane-role { overflow: hidden; color: var(--ui-hsc-muted); font-size: 12px; line-height: 16px; white-space: nowrap; text-overflow: ellipsis; }

/* The marks */
.ui-hsc__mark { display: grid; grid-template-columns: repeat(3, 3px); grid-auto-rows: 3px; gap: 1.5px; place-content: center; width: 16px; height: 16px; flex: none; }
.ui-hsc__mark i { border-radius: 0.75px; background: var(--ui-hsc-c); opacity: 0; }
.ui-hsc__mark i[data-on] { opacity: 1; }
.ui-hsc__mark[data-busy] i { animation: ui-hsc-pixel 1.2s ease-in-out infinite both; }
.ui-hsc__mark[data-busy] i:not([data-on]) { opacity: 0.16; }
.ui-hsc__logo { display: grid; place-items: center; width: 16px; height: 16px; flex: none; }
.ui-hsc__logo > svg, .ui-hsc__logo > img { width: 14px; height: 14px; }

/* ----- The handoffs ----- */
.ui-hsc__edges { position: absolute; inset: 0; z-index: 1; overflow: visible; pointer-events: none; }
.ui-hsc__dots { z-index: 3; }
.ui-hsc__dot { fill: var(--ui-hsc-box); stroke: var(--ui-hsc-edge); stroke-width: 1.5; transition: stroke 300ms ease; animation: ui-hsc-fade 240ms ease calc(80ms + var(--ui-hsc-i) * 70ms) backwards; }
.ui-hsc__dot[data-state="next"] { stroke: var(--ui-hsc-edge-next); }
.ui-hsc__dot[data-state="live"] { stroke: color-mix(in srgb, var(--ui-hsc-c) 70%, transparent); }
.ui-hsc__edge { color: var(--ui-hsc-edge); transition: color 300ms ease; }
.ui-hsc__edge path { fill: none; stroke: currentColor; stroke-width: 1.5; stroke-linecap: round; stroke-linejoin: round; }
.ui-hsc__edge path.ui-hsc__head { fill: currentColor; stroke: none; animation: ui-hsc-fade 240ms ease calc(520ms + var(--ui-hsc-i) * 70ms) backwards; }
.ui-hsc__edge path.ui-hsc__knock { fill: var(--ui-hsc-card); stroke: var(--ui-hsc-card); stroke-width: 3; stroke-linejoin: round; animation: ui-hsc-fade 240ms ease calc(520ms + var(--ui-hsc-i) * 70ms) backwards; }
.ui-hsc__edge:not(.ui-hsc__edge--head) > path:first-child { stroke-dasharray: 1; animation: ui-hsc-draw 520ms var(--ui-hsc-ease) calc(120ms + var(--ui-hsc-i) * 70ms) backwards; }
.ui-hsc__edge[data-state="next"] { color: var(--ui-hsc-edge-next); }
.ui-hsc__edge[data-state="next"]:not(.ui-hsc__edge--head) > path:first-child { stroke-dasharray: 0.012 0.018; animation: none; }
.ui-hsc__edge[data-state="live"] { color: color-mix(in srgb, var(--ui-hsc-c) 70%, transparent); }
/* The light running along a handoff that's happening now – fading in, full in the middle, fading out */
.ui-hsc__edge .ui-hsc__light path { stroke: var(--ui-hsc-c); stroke-width: 1.5; stroke-linecap: butt; stroke-opacity: 0.24; stroke-dasharray: 0 1000; filter: drop-shadow(0 0 1.5px color-mix(in srgb, var(--ui-hsc-c) 35%, transparent)); }

/* ----- A task, an approval, the start and the end ----- */
.ui-hsc__node { position: absolute; z-index: 2; transform: translateY(-50%); animation: ui-hsc-in 360ms var(--ui-hsc-ease) calc(80ms + var(--ui-hsc-i) * 70ms) backwards; }
.ui-hsc__node:focus-visible { outline: 2px solid var(--ui-hsc-focus); outline-offset: 2px; }
.ui-hsc__node[data-kind="task"] { display: flex; align-items: center; height: 40px; padding: 0 10px; border-radius: 8px; background: var(--ui-hsc-box); box-shadow: var(--ui-hsc-shadow); color: var(--ui-hsc-ink); font-size: 12px; line-height: 15px; transition: box-shadow 200ms ease, background-color 300ms ease, color 300ms ease; overflow: hidden; }
.ui-hsc__node[data-kind="task"]:hover, .ui-hsc__node[data-kind="task"][data-open] { box-shadow: var(--ui-hsc-shadow-on); }
/* Each box carries a soft, blurred wash of its agent's color – stronger from the top left, a hint at the bottom right */
.ui-hsc__node[data-kind="task"]:is([data-status="done"], [data-status="active"]) {
  background:
    radial-gradient(90% 130% at 0% 0%, color-mix(in srgb, var(--ui-hsc-c) var(--ui-hsc-wash, 13%), transparent), transparent 70%),
    radial-gradient(70% 120% at 100% 100%, color-mix(in srgb, var(--ui-hsc-c) calc(var(--ui-hsc-wash, 13%) * 0.6), transparent), transparent 70%),
    var(--ui-hsc-box);
}
.ui-hsc__node[data-kind="task"][data-status="active"] { --ui-hsc-wash: 18%; }
.ui-hsc__box-text { display: -webkit-box; min-width: 0; overflow: hidden; -webkit-box-orient: vertical; -webkit-line-clamp: 2; overflow-wrap: anywhere; text-align: left; }
.ui-hsc__box-text > .ui-hsc__mark, .ui-hsc__box-text > .ui-hsc__glyph, .ui-hsc__box-text > .ui-hsc__logo { display: inline-grid; width: 12px; height: 12px; margin: 1.5px 5px 0 0; vertical-align: top; }
.ui-hsc__box-text > .ui-hsc__mark { grid-template-columns: repeat(3, 2.5px); grid-auto-rows: 2.5px; gap: 1px; }
.ui-hsc__box-text > .ui-hsc__logo > svg { width: 12px; height: 12px; }
.ui-hsc__glyph { display: inline-block; }
/* Done is quiet; the running one shimmers with an edge in its agent's color; waiting amber, failed red, queued dashed */
.ui-hsc__node[data-status="done"] { color: var(--ui-hsc-text); }
.ui-hsc__node[data-status="done"] .ui-hsc__glyph { color: var(--ui-hsc-c); }
.ui-hsc__node[data-kind="task"][data-status="active"] { box-shadow: 0 0 0 1px color-mix(in srgb, var(--ui-hsc-c) 55%, transparent), 0 2px 8px -2px color-mix(in srgb, var(--ui-hsc-c) 35%, transparent); color: var(--ui-hsc-strong); }
.ui-hsc__node[data-kind="task"][data-status="active"]::after { content: ""; position: absolute; inset: 0; border-radius: inherit; background: linear-gradient(100deg, transparent 30%, color-mix(in srgb, var(--ui-hsc-c) 14%, transparent) 50%, transparent 70%); background-size: 250% 100%; animation: ui-hsc-sheen 1.8s ease-in-out infinite; pointer-events: none; }
.ui-hsc__node[data-kind="task"][data-status="waiting"] { background: linear-gradient(var(--ui-hsc-warn-bg), var(--ui-hsc-warn-bg)), var(--ui-hsc-box); color: var(--ui-hsc-warn-fg); }
.ui-hsc__node[data-kind="task"][data-status="failed"] { background: linear-gradient(var(--ui-hsc-bad-bg), var(--ui-hsc-bad-bg)), var(--ui-hsc-box); color: var(--ui-hsc-bad-fg); }
/* Not yet started: the same white card, its text quieter */
.ui-hsc__node[data-kind="task"]:is([data-status="queued"], [data-status="skipped"]) { color: var(--ui-hsc-muted); }
.ui-hsc__node[data-status="skipped"] .ui-hsc__box-text { text-decoration: line-through; text-decoration-color: var(--ui-hsc-faint); }

/* An approval: a diamond with its name under it */
.ui-hsc__node[data-kind="gate"] { display: grid; justify-items: center; width: 26px; height: 26px; border-radius: 4px; }
.ui-hsc__diamond { position: relative; display: grid; place-items: center; width: 26px; height: 26px; }
.ui-hsc__diamond::before { content: ""; position: absolute; width: 18px; height: 18px; border-radius: 3px; background: var(--ui-hsc-box); box-shadow: var(--ui-hsc-shadow); transform: rotate(45deg); transition: background-color 300ms ease, box-shadow 200ms ease; }
.ui-hsc__diamond > .ui-hsc__glyph { position: relative; color: var(--ui-hsc-muted); }
.ui-hsc__node[data-kind="gate"]:hover .ui-hsc__diamond::before, .ui-hsc__node[data-kind="gate"][data-open] .ui-hsc__diamond::before { box-shadow: var(--ui-hsc-shadow-on); }
.ui-hsc__node[data-kind="gate"][data-status="waiting"] .ui-hsc__diamond::before { background: linear-gradient(var(--ui-hsc-warn-bg), var(--ui-hsc-warn-bg)), var(--ui-hsc-box); box-shadow: 0 0 0 1px color-mix(in srgb, var(--ui-hsc-warn) 55%, transparent); animation: ui-hsc-ask 2s ease-in-out infinite; }
.ui-hsc__node[data-kind="gate"][data-status="waiting"] .ui-hsc__glyph { color: var(--ui-hsc-warn-fg); }
.ui-hsc__node[data-kind="gate"][data-status="failed"] .ui-hsc__diamond::before { background: linear-gradient(var(--ui-hsc-bad-bg), var(--ui-hsc-bad-bg)), var(--ui-hsc-box); }
.ui-hsc__node[data-kind="gate"][data-status="failed"] .ui-hsc__glyph { color: var(--ui-hsc-bad-fg); }
.ui-hsc__gate-text { position: absolute; top: calc(100% + 4px); left: 50%; max-width: 96px; height: 18px; padding: 1px 6px; border-radius: 5px; background: var(--ui-hsc-box); box-shadow: var(--ui-hsc-shadow); color: var(--ui-hsc-text); font-weight: 500; overflow: hidden; transform: translateX(-50%); font-size: 11px; line-height: 16px; white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__node[data-kind="gate"][data-status="waiting"] .ui-hsc__gate-text { background: linear-gradient(var(--ui-hsc-warn-bg), var(--ui-hsc-warn-bg)), var(--ui-hsc-box); box-shadow: none; color: var(--ui-hsc-warn-fg); }
.ui-hsc__node[data-kind="gate"][data-status="failed"] .ui-hsc__gate-text { background: linear-gradient(var(--ui-hsc-bad-bg), var(--ui-hsc-bad-bg)), var(--ui-hsc-box); box-shadow: none; color: var(--ui-hsc-bad-fg); }
.ui-hsc__node[data-kind="gate"][data-status="queued"] .ui-hsc__gate-text { color: var(--ui-hsc-muted); }

/* The start – a thin circle – and the end – a thick one, filled in once the run is through */
.ui-hsc__node[data-kind="start"], .ui-hsc__node[data-kind="end"] { display: grid; place-items: center; width: 18px; height: 18px; border-radius: 50%; }
.ui-hsc__event { width: 18px; height: 18px; border-radius: 50%; background: var(--ui-hsc-box); box-shadow: inset 0 0 0 1.5px var(--ui-hsc-edge); transition: box-shadow 300ms ease; }
.ui-hsc__node[data-kind="end"] .ui-hsc__event { box-shadow: inset 0 0 0 3px var(--ui-hsc-edge-next); }
.ui-hsc__node[data-kind="end"][data-status="done"] .ui-hsc__event { box-shadow: inset 0 0 0 3px var(--ui-hsc-ink); }
.ui-hsc__node[data-kind="start"]:hover .ui-hsc__event, .ui-hsc__node[data-kind="end"]:hover .ui-hsc__event { box-shadow: inset 0 0 0 1.5px var(--ui-hsc-ink); }
.ui-hsc__node[data-kind="end"]:hover .ui-hsc__event { box-shadow: inset 0 0 0 3px var(--ui-hsc-ink); }

/* ----- The card ----- */
.ui-hsc__card { position: fixed; inset: auto; margin: 0; border: 0; overflow: visible; display: grid; gap: 8px; width: min(256px, calc(100vw - 24px)); padding: 10px 10px 11px; border-radius: calc(var(--aui-radius-lg, 10px) - 2px); background: var(--aui-overlay, var(--ui-hsc-card)); box-shadow: var(--aui-shadow-popover, var(--ui-hsc-pop)); color: var(--ui-hsc-text); font-family: var(--aui-font, "Inter", "InterVariable", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif); font-size: 12px; line-height: 16px; letter-spacing: -0.15px; text-align: left; -webkit-font-smoothing: antialiased; animation: ui-hsc-pop 180ms var(--ui-hsc-ease) both; }
.ui-hsc__card:not(:popover-open) { display: none; }
.ui-hsc__card[data-side="above"] { animation-name: ui-hsc-pop-up; }
.ui-hsc__card *, .ui-hsc__card *::before, .ui-hsc__card *::after { box-sizing: border-box; }
.ui-hsc__card p { margin: 0; }
.ui-hsc__card-top { display: flex; align-items: center; gap: 6px; min-width: 0; min-height: 20px; }
.ui-hsc__card-name { flex: 1 1 auto; min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; font-size: 13px; line-height: 20px; font-weight: 500; color: var(--ui-hsc-strong); }
.ui-hsc__card-time { color: var(--ui-hsc-muted); font-variant-numeric: tabular-nums; white-space: nowrap; }
.ui-hsc__card-close { display: grid; place-items: center; flex: none; width: 22px; height: 22px; margin: -2px -4px -2px auto; padding: 0; border: 0; border-radius: 5px; background: none; color: var(--ui-hsc-muted); cursor: pointer; outline: none; }
.ui-hsc__card-close:hover { background: var(--ui-hsc-tag); color: var(--ui-hsc-ink); }
.ui-hsc__card-close:focus-visible { outline: 2px solid var(--ui-hsc-focus); outline-offset: 2px; }
.ui-hsc__card-title { overflow-wrap: anywhere; font-size: 13px; line-height: 18px; font-weight: 500; color: var(--ui-hsc-strong); }
.ui-hsc__card-row { display: flex; align-items: center; gap: 8px; min-width: 0; }
.ui-hsc__card-who { display: inline-flex; align-items: center; gap: 5px; min-width: 0; color: var(--ui-hsc-ink); font-weight: 500; }
.ui-hsc__card-who > span[dir] { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__card-muted { min-width: 0; overflow: hidden; color: var(--ui-hsc-muted); white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__card-text { display: -webkit-box; -webkit-line-clamp: 4; -webkit-box-orient: vertical; overflow: hidden; overflow-wrap: anywhere; color: var(--ui-hsc-text); }
.ui-hsc__card-tags { display: flex; flex-wrap: wrap; gap: 4px; min-width: 0; }
.ui-hsc__chip { max-width: 100%; overflow: hidden; padding: 1px 6px; border-radius: 5px; background: var(--ui-hsc-tag); color: var(--ui-hsc-text); font-size: 11px; line-height: 16px; white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__chip[data-status="active"] { background: var(--ui-hsc-run-bg); color: var(--ui-hsc-run-fg); }
.ui-hsc__chip[data-status="done"] { background: var(--ui-hsc-ok-bg); color: var(--ui-hsc-ok-fg); }
.ui-hsc__chip[data-status="waiting"] { background: var(--ui-hsc-warn-bg); color: var(--ui-hsc-warn-fg); }
.ui-hsc__chip[data-status="failed"] { background: var(--ui-hsc-bad-bg); color: var(--ui-hsc-bad-fg); }
.ui-hsc__card-flow, .ui-hsc__card-stats { display: grid; gap: 6px; margin: 0; padding-top: 8px; border-top: 0.5px solid var(--ui-hsc-line); }
.ui-hsc__card-flow > div { display: grid; grid-template-columns: 40px minmax(0, 1fr); align-items: start; gap: 6px; }
.ui-hsc__card-flow dt { display: inline-flex; align-items: center; gap: 3px; height: 18px; color: var(--ui-hsc-muted); }
.ui-hsc__card-flow dd { display: flex; flex-wrap: wrap; gap: 2px 10px; min-width: 0; margin: 0; }
.ui-hsc__card-flow .ui-hsc__mark, .ui-hsc__card-row .ui-hsc__mark { width: 14px; height: 14px; grid-template-columns: repeat(3, 2.5px); grid-auto-rows: 2.5px; gap: 1.25px; }
.ui-hsc__card-stats { grid-template-columns: repeat(2, minmax(0, 1fr)); }
.ui-hsc__card-stats div { min-width: 0; }
.ui-hsc__card-stats dt { overflow: hidden; color: var(--ui-hsc-muted); font-size: 11px; line-height: 14px; white-space: nowrap; text-overflow: ellipsis; }
.ui-hsc__card-stats dd { margin: 0; color: var(--ui-hsc-ink); font-weight: 500; font-variant-numeric: tabular-nums; }
.ui-hsc__card-actions { display: flex; justify-content: flex-end; gap: 6px; padding-top: 8px; border-top: 0.5px solid var(--ui-hsc-line); }
.ui-hsc__btn { display: inline-flex; align-items: center; height: 28px; margin: 0; padding: 0 10px; border: 0; border-radius: 6px; background: var(--ui-hsc-box); box-shadow: var(--ui-hsc-shadow); color: var(--ui-hsc-strong); font: inherit; font-size: 13px; font-weight: 500; cursor: pointer; transition: box-shadow 160ms ease; }
.ui-hsc__btn:hover { box-shadow: var(--ui-hsc-shadow-on); }
.ui-hsc__btn--primary { background: var(--ui-hsc-strong); box-shadow: none; color: var(--ui-hsc-card); }
.ui-hsc__btn--primary:hover { box-shadow: none; opacity: 0.88; }
.ui-hsc__btn:focus-visible { outline: 2px solid var(--ui-hsc-focus); outline-offset: 2px; }

@keyframes ui-hsc-in { from { opacity: 0; transform: translateY(-50%) scale(0.94); } }
@keyframes ui-hsc-fade { from { opacity: 0; } }
@keyframes ui-hsc-draw { from { stroke-dashoffset: 1; } to { stroke-dashoffset: 0; } }
@keyframes ui-hsc-sheen { from { background-position: 150% 0; } to { background-position: -50% 0; } }
@keyframes ui-hsc-pixel { 0%, 100% { opacity: 1; } 50% { opacity: 0.2; } }
@keyframes ui-hsc-pulse { 0%, 100% { opacity: 1; } 50% { opacity: 0.35; } }
@keyframes ui-hsc-ask { 0%, 100% { box-shadow: 0 0 0 1px color-mix(in srgb, var(--ui-hsc-warn) 55%, transparent); } 50% { box-shadow: 0 0 0 4px color-mix(in srgb, var(--ui-hsc-warn) 0%, transparent), 0 0 0 1px color-mix(in srgb, var(--ui-hsc-warn) 55%, transparent); } }
@keyframes ui-hsc-pop { from { opacity: 0; transform: translateY(-3px) scale(0.98); } }
@keyframes ui-hsc-pop-up { from { opacity: 0; transform: translateY(3px) scale(0.98); } }

@media (prefers-reduced-motion: reduce) {
  .ui-hsc *, .ui-hsc *::before, .ui-hsc *::after, .ui-hsc__card { animation: none !important; transition: none !important; }
  .ui-hsc__light { display: none; }
}

/* Dark mode: follows a .dark class or data-theme="dark" on any ancestor, e.g. <html> */
:where(.dark, [data-theme="dark"]) .ui-hsc, :where(.dark, [data-theme="dark"]) .ui-hsc__card {
  --ui-hsc-card: var(--aui-surface, #1c1c1e);
  --ui-hsc-strong: var(--aui-ink, #ffffff);
  --ui-hsc-ink: var(--aui-ink, rgba(255, 255, 255, 0.9));
  --ui-hsc-text: var(--aui-muted, rgba(255, 255, 255, 0.62));
  --ui-hsc-muted: var(--aui-muted, rgba(255, 255, 255, 0.46));
  --ui-hsc-faint: rgba(255, 255, 255, 0.28);
  --ui-hsc-line: var(--aui-border, rgba(255, 255, 255, 0.08));
  --ui-hsc-tag: rgba(255, 255, 255, 0.07);
  --ui-hsc-box: #2c2c2f;
  --ui-hsc-edge: rgba(255, 255, 255, 0.32);
  --ui-hsc-edge-next: rgba(255, 255, 255, 0.16);
  --ui-hsc-blue: rgba(77, 141, 255, 0.85);
  --ui-hsc-person: rgba(255, 255, 255, 0.9);
  --ui-hsc-tool: rgba(255, 255, 255, 0.5);
  --ui-hsc-run-fg: #7fb0ff;
  --ui-hsc-run-bg: rgba(77, 141, 255, 0.14);
  --ui-hsc-ok-fg: #6fd398;
  --ui-hsc-ok-bg: rgba(70, 200, 120, 0.14);
  --ui-hsc-warn: #e6c24d;
  --ui-hsc-warn-fg: #ffb35c;
  --ui-hsc-warn-bg: rgba(255, 170, 60, 0.16);
  --ui-hsc-bad: #ff6369;
  --ui-hsc-bad-fg: #ff8f8a;
  --ui-hsc-bad-bg: rgba(255, 90, 80, 0.16);
  --ui-hsc-focus: rgba(77, 141, 255, 0.8);
  --ui-hsc-shadow: 0 0 0 0.5px rgba(255, 255, 255, 0.08), 0 1px 2px rgba(0, 0, 0, 0.4);
  --ui-hsc-shadow-on: 0 0 0 0.5px rgba(255, 255, 255, 0.2), 0 1px 3px rgba(0, 0, 0, 0.5);
  --ui-hsc-pop: 0 0 0 0.5px rgba(255, 255, 255, 0.1), 0 12px 28px -10px rgba(0, 0, 0, 0.6);
}
`;
