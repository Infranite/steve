/**
 * Named layout, timing, truncation, and diagram constants for the Item ↔ Session workbench.
 * Breakpoints intentionally track Tailwind's `lg` (1024px, matching chat2 split layout)
 * and `xl` (1280px, matching SessionView's right rail).
 */

/** Desktop split threshold for ItemView (Tailwind `lg` breakpoint). */
export const DESKTOP_LG_BREAKPOINT_PX = 1024

/** Desktop split threshold for SessionView side rail (Tailwind `xl` breakpoint). */
export const DESKTOP_XL_BREAKPOINT_PX = 1280

/** Fixed width of the collapsed quiet Item summary rail on desktop. */
export const SUMMARY_RAIL_WIDTH_PX = 304

/** Fixed width of the collapsed Session info rail on desktop (matches `PANEL_W` in `ui.tsx`). */
export const SESSION_RAIL_WIDTH_PX = 320

/** Default / min / max split ratios (%) for the left conversation stream vs right workbench. */
export const WORKBENCH_STREAM_DEFAULT_PCT = 54
export const WORKBENCH_STREAM_MIN_PCT = 34
export const WORKBENCH_STREAM_MAX_PCT = 72
export const WORKBENCH_PANE_DEFAULT_PCT = 46
export const WORKBENCH_PANE_MIN_PCT = 28
export const WORKBENCH_PANE_MAX_PCT = 66

/** Brief post-navigation focus delays (ms) so tab/sheet transitions settle before focusing composer. */
export const COMPOSER_REF_FOCUS_DELAY_MS = 60
export const SHEET_CLOSE_FOCUS_DELAY_MS = 120
export const REVIEW_CLOSE_FOCUS_DELAY_MS = 180

/** Duration (ms) to display transient "Copied" feedback on branch copy buttons. */
export const COPY_FEEDBACK_RESET_MS = 1500

/** The live mascot beside the item's status line: present enough to read as the Bot at work, small enough to stay a
 * face beside a sentence rather than a card of its own. */
export const MUSE_MASCOT_PX = 40
export const MUSE_MASCOT_PHONE_PX = 36

/** Duration (ms) before a mascot poke speech bubble auto-dismisses. */
export const MUSE_POKE_DISMISS_MS = 3200

/** Debounce windows (ms) for SSE-triggered refetches of workbench endpoints. */
export const WORKFLOW_QUERY_DEBOUNCE_MS = 300
export const GIT_QUERY_DEBOUNCE_MS = 500

/**
 * Client-side freshness window (ms) for on-demand single-file diffs keyed by `(item, path, oldPath, head)`.
 * Avoids redundant Hub/Node RPCs when switching back to a recently viewed file while `head` is unchanged.
 */
export const ITEM_GIT_DIFF_STALE_TIME_MS = 30_000

/** Character limits keeping affectUI diagram nodes legible without overflowing compact panes. */
export const WORKFLOW_CALL_LABEL_MAX_CHARS = 26
export const WORKFLOW_CALL_LABEL_CLIP_CHARS = 25
export const WORKFLOW_SUBTASK_TITLE_MAX_CHARS = 64
export const WORKFLOW_SUBTASK_DEFAULT_RUNNING_PROGRESS = 0.45
export const WORKFLOW_SUBTASK_MIN_PLAN_PROGRESS = 0.12
export const WORKFLOW_SUBTASK_MAX_PLAN_PROGRESS = 0.95
export const WORKFLOW_SUBTASK_SETTLED_FALLBACK_PROGRESS = 0.75
export const METRO_STATION_LABEL_MAX_CHARS = 10
export const SWIMLANE_ROLE_MAX_CHARS = 12
export const SWIMLANE_TASK_TITLE_MAX_CHARS = 18

/** Compact lane height (px) for dependency swimlanes (affectUI default is 60px). */
export const DEPS_SWIMLANE_HEIGHT_PX = 52

/** Number of recent outputs shown in the collapsed summary rail before expanding Outputs tab. */
export const SUMMARY_RAIL_MAX_OUTPUTS = 3
