/* #/settings/connections/github/:repo —— 一个关联的仓库：设置（github.md §3.4）、PR、Issue、投递记录 */
import { useRef, useState, type ReactNode } from "react"
import { ExternalLinkIcon, RefreshCwIcon, UnlinkIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Badge } from "@/components/affect/badge-clean"
import { Button as AffectButton } from "@/components/affect/button-clean"
import { Select as AffectSelect } from "@/components/affect/select-clean"
import { Switch as AffectSwitch } from "@/components/affect/switch-clean"
import { TagInput } from "@/components/affect/tag-input-clean"
import { Switch } from "@/components/ui/switch"
import { Spinner } from "@/components/ui/spinner"
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog"
import { st, tm, toast } from "@/store"
import { go, Group, Row, SectionLabel, Meta, Empty, StatusDot, ItemNo, Segmented, Chips } from "@/ui"
import { SettingsFrame } from "@/settings-shell"
import { Select } from "@/view-shared"
import { gh, type GhRepo, type GhPr, type GhIssue, type GhDelivery, type GhRun, type GhTrace, type GhSettings } from "@/api/github"
import type { ChangeRequestPipelineView, ChangeRequestStage } from "@/gen"
import { useHubQuery, type HubQuery } from "@/data/use-hub-query"
import { useOverview, Health, Loading, Failed, errMsg } from "@/github/index"
import { t, useT } from "@/i18n"
import { Trans } from "react-i18next"

/* backend states → [status dot, label]; labels are looked up at render time so a language switch applies */
const checks = (k: string): [string, string] =>
  k === "success" ? ["done", t("github:checks.success")] : k === "failure" ? ["fail", t("github:checks.failure")] : k === "pending" ? ["run", t("github:checks.pending")] : ["idle", t("github:checks.none")]
const review = (k: string): string | undefined =>
  k === "requested" ? t("github:review.requested") : k === "approved" ? t("github:review.approved") : k === "changes_requested" ? t("github:review.changesRequested") : k === "commented" ? t("github:review.commented") : undefined
const delivery = (k: string): [string, string] =>
  k === "received" ? ["run", t("github:delivery.received")] : k === "ok" ? ["done", t("github:delivery.ok")] : k === "failed" ? ["fail", t("github:delivery.failed")] : ["idle", t("github:delivery.ignored")]

export function RepoView({ id }: { id: string }) {
  const t = useT()
  const [ov, load] = useOverview()
  const back: [string, string] = ["#/settings/connections/github", "GitHub"]
  const wrap = (children: ReactNode) =>
    <SettingsFrame title={t("github:repo.title")} back={back} wide paneId="connections">{children}</SettingsFrame>
  const r = ov.s === "ok" ? ov.v.repos.find((x) => x.id === id) : undefined
  if (ov.s === "ok" && !r) return wrap(<Empty title={t("github:repo.notFound")} sub={t("github:repo.notFoundSub")} />)
  return r ? <Repo key={r.id + ":" + r.revision} r={r} reload={load} /> : (
    wrap(ov.s === "error" ? <Failed msg={ov.msg} retry={load} /> : <Loading />)
  )
}

function Repo({ r: r0, reload }: { r: GhRepo; reload: () => void }) {
  const t = useT()
  const [r, setR] = useState(r0), [tab, setTab] = useState<"prs" | "issues" | "deliveries">("prs"), [syncing, setSyncing] = useState(false), [unlink, setUnlink] = useState(false)
  const saving = useRef(false), [settingsBusy, setSettingsBusy] = useState(false)
  const save = async (p: { project_id?: string | null; settings?: Partial<GhSettings>; enabled?: boolean }) => {
    if (saving.current) return
    saving.current = true
    setSettingsBusy(true)
    try { setR(await gh.patch(r.id, p)); toast(t("common:state.saved")) } catch (e) { toast(errMsg(e)) }
    finally { saving.current = false; setSettingsBusy(false) }
  }
  const set = <K extends keyof GhSettings>(k: K) => (v: GhSettings[K]) => void save({ settings: { [k]: v } as Partial<GhSettings> })
  const sync = async () => { setSyncing(true); try { await gh.sync(r.id); toast(t("github:repo.syncStarted")); setTimeout(reload, 2500) } catch (e) { toast(errMsg(e)) } finally { setSyncing(false) } }
  const s = r.settings
  const back: [string, string] = ["#/settings/connections/github", "GitHub"]
  const subNode = <Meta><span>{r.private ? t("github:repo.private") : t("github:repo.public")}</span><span><Trans t={t} i18nKey="github:repo.defaultBranch" values={{ branch: r.default_branch }} components={{ mono: <span className="font-mono" /> }} /></span><span>{t(r.connection.kind === "app" ? "github:repo.viaApp" : "github:repo.viaPat", { account: r.connection.account })}</span><Health r={r} />{r.last_delivery ? <span>{t("github:repo.lastDelivery", { time: tm(r.last_delivery) })}</span> : null}</Meta>
  const actionsNode = <>
    <Button size="sm" variant="ghost" className="text-muted-foreground" onClick={() => void sync()} disabled={syncing} data-gh-sync>{syncing ? <Spinner className="size-3.5" /> : <RefreshCwIcon />}{t("github:repo.syncNow")}</Button>
    <Button size="sm" variant="ghost" className="text-muted-foreground" nativeButton={false} render={<a href={"https://github.com/" + r.full_name} target="_blank" rel="noreferrer" aria-label={t("github:repo.openOnGithub")} />}><ExternalLinkIcon /><span className="hidden sm:inline">{t("github:repo.openOnGithub")}</span></Button>
  </>
  const content = (
    <>
      <div className="flex flex-col gap-8">
        {r.problem && <div role="alert" className="rounded-xl bg-destructive/8 px-4 py-3 type-callout text-destructive">{r.problem}</div>}
        <section><SectionLabel>{t("github:repo.settings")}</SectionLabel>
          <Group>
            <Row title={t("github:repo.project")} sub={t("github:repo.projectSub")}>
              <Select align="end" testId="gh-repo-project" value={r.project?.id ?? "none"} onChange={(v) => void save({ project_id: v === "none" ? null : v })}
                options={[{ v: "none", l: t("github:repo.noLink") }, ...st.projects.filter((p) => !p.archived || p.id === r.project?.id).map((p) => ({ v: p.id, l: p.name }))]} /></Row>
            <Row title={t("github:repo.mergeMethod")}><Segmented size="sm" value={s.merge_method} onChange={set("merge_method")} options={[["squash", "Squash"], ["merge", "Merge"], ["rebase", "Rebase"]] as const} /></Row>
            <Row title={t("github:repo.deleteBranch")} sub={t("github:repo.deleteBranchSub")}><Switch checked={s.delete_branch} onCheckedChange={set("delete_branch")} aria-label={t("github:repo.deleteBranch")} data-gh-delete-branch /></Row>
            <Row title={t("github:repo.ciFail")} sub={t("github:repo.ciFailSub")}><Select align="end" testId="gh-ci-fail" value={s.ci_fail} onChange={(v) => set("ci_fail")(v as GhSettings["ci_fail"])} options={[{ v: "supplement", l: t("github:repo.ciSupplement") }, { v: "signal", l: t("github:repo.ciSignal") }]} /></Row>
            <div className="flex flex-col gap-2 px-2 py-2.5" data-gh-required-checks>
              <div className="min-w-0">
                <div className="type-body font-normal">{t("github:repo.requiredChecks")}</div>
                <div className="type-footnote text-muted-foreground">{t("github:repo.requiredChecksSub")}</div>
              </div>
              <TagInput
                value={s.required_checks ?? []}
                onChange={(next) => set("required_checks")(next)}
                placeholder={t("github:repo.requiredChecksPh")}
                disabled={!r.enabled || settingsBusy}
                max={32}
                labels={{
                  more: t("github:repo.requiredChecksMore"),
                  remove: (tag) => t("github:repo.requiredChecksRemove", { tag }),
                  max: (n) => t("github:repo.requiredChecksMax", { n }),
                  added: (tags) => t("github:repo.requiredChecksAdded", { tags: tags.join(", ") }),
                }}
                aria-label={t("github:repo.requiredChecks")}
              />
            </div>
            <Row title={t("github:repo.enabled")} sub={r.enabled ? t("github:repo.enabledSub") : t("github:repo.disabledSub")}><Switch checked={r.enabled} onCheckedChange={(v) => void save({ enabled: v })} aria-label={t("github:repo.enabled")} data-gh-enabled /></Row>
          </Group>
        </section>
        <section>
          <SectionLabel>{t("github:automation.title")}</SectionLabel>
          <Group>
            <Row title={t("github:automation.autoReviewMerge")} sub={t("github:automation.autoReviewMergeSub")}>
              <AffectSwitch
                checked={s.auto_review_merge ?? false}
                disabled={!r.enabled || settingsBusy}
                onChange={(e) => set("auto_review_merge")(e.target.checked)}
                placement="end"
                aria-label={t("github:automation.autoReviewMerge")}
                data-gh-auto-review-merge=""
              />
            </Row>
            {s.auto_review_merge && (
              <>
                <Row title={t("github:automation.reviewerBot")} sub={t("github:automation.reviewerBotSub")}>
                  <AffectSelect
                    size="sm"
                    align="end"
                    aria-label={t("github:automation.reviewerBot")}
                    data-gh-reviewer-bot=""
                    disabled={!r.enabled || settingsBusy}
                    value={s.reviewer_bot_id ?? "__auto__"}
                    onChange={(v) => set("reviewer_bot_id")(v === "__auto__" ? null : v)}
                    options={[
                      { value: "__auto__", label: t("github:automation.reviewerBotAuto") },
                      ...Object.keys(st.bots)
                        .filter((k) => st.bots[k].on)
                        .map((k) => ({ value: k, label: st.bots[k].n || k })),
                    ]}
                  />
                </Row>
                <Row
                  title={t("github:automation.manageFlow")}
                  sub={t("github:automation.autoReviewMergeHint")}
                  onClick={() => go("#/auto/rules")}
                />
              </>
            )}
            <Row title={t("github:automation.pr_review")} sub={t("github:automation.prHint")}>
              <Switch checked={s.pr_review ?? false} disabled={!r.enabled || settingsBusy} onCheckedChange={set("pr_review")} aria-label={t("github:automation.pr_review")} data-gh-pr-review />
            </Row>
            <Row title={t("github:automation.issue_triage")} sub={t("github:automation.issueHint")}>
              <Switch checked={s.issue_triage ?? false} disabled={!r.enabled || settingsBusy} onCheckedChange={set("issue_triage")} aria-label={t("github:automation.issue_triage")} data-gh-issue-triage />
            </Row>
          </Group>
          <p className="mt-2 type-footnote text-muted-foreground">{t("github:automation.hint")}</p>
        </section>
        <section>
          <div className="mb-3"><Segmented value={tab} onChange={setTab} options={[["prs", t("github:repo.tabPrs", { n: r.open_prs })], ["issues", t("github:repo.tabIssues", { n: r.open_issues })], ["deliveries", t("github:repo.tabDeliveries")]] as const} /></div>
          <div key={tab} className="anim-in">{tab === "prs" ? <Prs repo={r.id} /> : tab === "issues" ? <Issues repo={r.id} /> : <Deliveries repo={r.id} />}</div>
        </section>
        <div><Button size="sm" variant="ghost" className="text-destructive" onClick={() => setUnlink(true)} data-gh-unlink><UnlinkIcon />{t("github:repo.unlink")}</Button></div>
      </div>
      <AlertDialog open={unlink} onOpenChange={setUnlink}>
        <AlertDialogContent>
          <AlertDialogHeader><AlertDialogTitle>{t("github:repo.unlinkTitle", { name: r.full_name })}</AlertDialogTitle>
            <AlertDialogDescription>{r.ingest === "repo_hook" ? t("github:repo.unlinkDescHook") : t("github:repo.unlinkDesc")}</AlertDialogDescription></AlertDialogHeader>
          <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel>
            <AlertDialogAction variant="destructive" onClick={() => void gh.unlink(r.id).then(() => { toast(t("github:repo.unlinked")); go(back[0]) }, (e) => toast(errMsg(e)))} data-gh-unlink-go>{t("github:repo.unlink")}</AlertDialogAction></AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  )
  return <SettingsFrame title={r.full_name} back={back} sub={subNode} actions={actionsNode} wide paneId="connections">{content}</SettingsFrame>
}

function ListOf<T>({ v, empty, row }: { v: HubQuery<T[]>; empty: [string, string]; row: (x: T) => ReactNode }) {
  if (v.loading) return <Loading />
  if (v.error || !v.data) return <Failed msg={v.error?.message ?? ""} retry={() => void v.reload()} />
  return v.data.length ? <Group>{v.data.map(row)}</Group> : <Empty title={empty[0]} sub={empty[1]} />
}
const Ext = ({ href, label }: { href: string; label: string }) => (
  <Button size="icon-sm" variant="ghost" className="text-muted-foreground" nativeButton={false} render={<a href={href} target="_blank" rel="noreferrer" aria-label={label} />}><ExternalLinkIcon /></Button>
)
const ItemLink = ({ item }: { item: GhPr["item"] }) => item ? <a href={"#/items/" + item.id} className="inline-flex items-center gap-1 hover:text-foreground" title={item.title} data-gh-item={item.id}><StatusDot s={item.status} /><ItemNo id={item.id} /></a> : null

/** the open / all filter: the state is the API value, the chips show its label */
function StateChips({ value, onChange }: { value: "open" | "all"; onChange: (v: "open" | "all") => void }) {
  const t = useT()
  const open = t("github:list.open"), all = t("github:list.all")
  return <Chips className="mb-2" value={value === "all" ? all : open} onChange={(l) => onChange(l === all ? "all" : "open")} options={[open, all]} />
}

const STAGE_TONE: Record<ChangeRequestStage, { tone: "neutral" | "info" | "success" | "warning" | "danger"; live: boolean }> = {
  waiting_ci: { tone: "neutral", live: false },
  reviewing: { tone: "info", live: true },
  updating_branch: { tone: "info", live: true },
  reworking: { tone: "warning", live: true },
  escalated: { tone: "danger", live: false },
  commented: { tone: "neutral", live: false },
  merged: { tone: "success", live: false },
  closed: { tone: "neutral", live: false },
}

function stageLabel(t: ReturnType<typeof useT>, pl: ChangeRequestPipelineView) {
  switch (pl.stage) {
    case "waiting_ci": return t("github:pr.stageWaitingCi")
    case "reviewing": return t("github:pr.stageReviewing")
    case "updating_branch": return t("github:pr.stageUpdatingBranch")
    case "reworking": return t("github:pr.stageReworking", { round: pl.rework_rounds, max: pl.max_rework_rounds })
    case "escalated": return t("github:pr.stageEscalated")
    case "commented": return t("github:pr.stageCommented")
    case "merged": return t("github:pr.stageMerged")
    case "closed": return t("github:pr.stageClosed")
  }
}

function PrTimeline({ prId, pipeline }: { prId: string; pipeline: ChangeRequestPipelineView }) {
  const t = useT()
  const q = useHubQuery(["gh", "pr-timeline", prId], () => gh.prTimeline(prId), { events: ["gh", "item"], debounceMs: 300 })
  const pl = q.data?.state ?? pipeline
  const entries = q.data?.timeline ?? []
  return (
    <div className="mb-2 ml-4 flex flex-col gap-2 border-l border-border pl-3 type-footnote text-muted-foreground" data-gh-pr-timeline={prId}>
      {(pl.review_item_id || pl.active_rework_item_id) && (
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          {pl.review_item_id && <a className="steve-link inline-flex items-center gap-1" href={"#/items/" + pl.review_item_id}>{t("github:pr.timelineReviewItem")} <ItemNo id={pl.review_item_id} /></a>}
          {pl.active_rework_item_id && <a className="steve-link inline-flex items-center gap-1" href={"#/items/" + pl.active_rework_item_id}>{t("github:pr.timelineReworkItem")} <ItemNo id={pl.active_rework_item_id} /></a>}
        </div>
      )}
      {pl.last_error && <div className="break-words text-destructive">{t("github:pr.timelineError", { error: pl.last_error })}</div>}
      {q.loading ? <span>{t("github:pr.timelineLoading")}</span>
        : q.error ? <span className="text-destructive">{q.error.message}</span>
        : entries.length === 0 ? <span>{t("github:pr.timelineEmpty")}</span>
        : <ul className="flex flex-col gap-1.5">
            {entries.map((e) => (
              <li key={e.id} className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                <span className="text-foreground">{e.summary}</span>
                {e.head_sha && <span className="font-mono" title={e.head_sha}>{e.head_sha.slice(0, 7)}</span>}
                <span className="tabular-nums">{tm(e.created)}</span>
              </li>
            ))}
          </ul>}
    </div>
  )
}

function PrRowItem({ p }: { p: GhPr }) {
  const t = useT()
  const [open, setOpen] = useState(false)
  const [dot, label] = checks(p.checks_state), rv = review(p.review_state), sep = t("github:shared.listSep")
  const failed = p.checks.filter((c) => c.state === "fail").map((c) => c.name)
  const pl = p.pipeline ?? null
  const stMeta = pl ? STAGE_TONE[pl.stage] : null
  return (
    <div>
      <Row data-gh-pr={p.number}
        title={<span className="flex min-w-0 items-baseline gap-2"><span className="shrink-0 font-mono tabular-nums text-muted-foreground">#{p.number}</span><span className="truncate">{p.title}</span></span>}
        sub={<Meta>
          {p.state !== "open" ? <span>{p.state === "merged" ? t("github:pr.merged") : t("github:pr.closed")}</span> : p.draft ? <span>{t("github:pr.draft")}</span> : null}
          {pl && stMeta && <Badge size="sm" dot live={stMeta.live} tone={stMeta.tone} data-gh-pr-stage={pl.stage}>{stageLabel(t, pl)}</Badge>}
          <span className="inline-flex items-center gap-1.5" title={failed.length ? t("github:checks.failedTitle", { names: failed.join(sep) }) : undefined}><StatusDot s={dot} />{failed.length ? t("github:checks.withNames", { label, names: failed.slice(0, 3).join(sep) }) : label}</span>
          {rv && <span>{rv}</span>}
          {p.mergeable === "dirty" && <span className="text-destructive">{t("github:pr.conflict")}</span>}
          <span className="font-mono">{p.head_ref}</span>
          {p.opened_by === "steve" && <span>{t("github:pr.bySteve")}</span>}
          <ItemLink item={p.item} />
          <span className="tabular-nums">{tm(p.updated)}</span>
        </Meta>}>
        <div className="flex flex-wrap items-center justify-end gap-1">
          {st.owner && p.state === "open" && !p.draft && p.checks_state === "success" && p.mergeable === "clean" && p.review_state !== "changes_requested" &&
            <Button size="sm" variant="ghost" onClick={() => void gh.requestMerge(p.id, p.head_sha).then(
              () => toast(t("github:pr.mergeRequested")), (e) => toast(errMsg(e)),
            )}>{t("github:pr.requestMerge")}</Button>}
          {pl && (
            <AffectButton size="sm" variant="ghost" onClick={() => setOpen((o) => !o)} data-gh-pr-timeline-toggle={p.id}>
              {open ? t("github:pr.timelineHide") : t("github:pr.timelineShow")}
            </AffectButton>
          )}
          <Ext href={p.url} label={t("github:pr.open", { number: p.number })} />
        </div>
      </Row>
      {open && pl && <PrTimeline prId={p.id} pipeline={pl} />}
    </div>
  )
}

function Prs({ repo }: { repo: string }) {
  const t = useT()
  const [state, setState] = useState<"open" | "all">("open")
  const v = useHubQuery(["gh", "prs", repo, state], () => gh.prs(repo, state), { events: ["gh"], debounceMs: 300 })
  return (<>
    <StateChips value={state} onChange={setState} />
    <ListOf v={v} empty={[t("github:pr.empty"), t("github:pr.emptySub")]} row={(p: GhPr) => <PrRowItem key={p.id} p={p} />} />
  </>)
}

function Issues({ repo }: { repo: string }) {
  const t = useT()
  const [state, setState] = useState<"open" | "all">("open")
  const v = useHubQuery(["gh", "issues", repo, state], () => gh.issues(repo, state), { events: ["gh"], debounceMs: 300 })
  return (<>
    <StateChips value={state} onChange={setState} />
    <ListOf v={v} empty={[t("github:issue.empty"), t("github:issue.emptySub")]} row={(i: GhIssue) => (
      <Row key={i.id} data-gh-issue={i.number}
        title={<span className="flex min-w-0 items-baseline gap-2"><span className="shrink-0 font-mono tabular-nums text-muted-foreground">#{i.number}</span><span className="truncate">{i.title}</span></span>}
        sub={<Meta>{i.state !== "open" && <span>{t("github:issue.closed")}</span>}{i.labels.length > 0 && <span>{i.labels.join(t("github:shared.listSep"))}</span>}<ItemLink item={i.item} /></Meta>}>
        <Ext href={i.url} label={t("github:issue.open", { number: i.number })} />
      </Row>)} />
  </>)
}

function RunTrace({ run }: { run: GhRun }) {
  const t = useT()
  const requesting = useRef(false), [busy, setBusy] = useState(false)
  const report = run.item_id
  const publish = run.publication
  const status = run.status
  const draft = async () => {
    if (!report || requesting.current) return
    requesting.current = true
    setBusy(true)
    try { await gh.commentDraft(report); go("#/items/" + report) }
    catch (e) { toast(errMsg(e)) }
    finally { requesting.current = false; setBusy(false) }
  }
  return <li className="flex min-w-0 flex-col gap-1 border-l border-border pl-3" data-gh-run={status}>
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
      <Badge dot live={status === "running"} tone={status === "failed" ? "danger" : status === "running" ? "info" : status === "done" ? "success" : "neutral"}>{t(`github:automation.run.${status}`, { defaultValue: status })}</Badge>
      {run.flow_deleted ? <span>{run.flow_name}</span> : <a className="steve-link" href={`#/auto/rule/${run.flow_id}?run=${encodeURIComponent(run.id)}`}>{run.flow_name}</a>}
      {report && <a className="steve-link" href={"#/items/" + report} data-gh-analysis-item={report}><ItemNo id={report} /></a>}
    </div>
    {(run.error || run.label) && <span className={run.error ? "break-words text-destructive" : "break-words"}>{run.error || run.label}</span>}
    {publish && <div className="flex flex-wrap items-center gap-x-3 gap-y-1" data-gh-publication={publish.state}>
      {publish.state === "available" ? <Button size="xs" variant="outline" disabled={busy} onClick={() => void draft()}>{t("github:automation.prepareComment")}</Button>
        : <span>{t(`github:automation.publish.${publish.state}`, { defaultValue: publish.state })}</span>}
      {publish.error && <span className="break-words text-destructive">{publish.error}</span>}
      {publish.url?.startsWith("https://github.com/") && <a className="steve-link" href={publish.url} target="_blank" rel="noreferrer">{t("github:automation.openComment")}</a>}
    </div>}
  </li>
}

function AutomationTrace({ trace }: { trace: GhTrace }) {
  const t = useT()
  return <div className="flex min-w-0 flex-col gap-2 text-muted-foreground" data-gh-trace={trace.reason}>
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
      <Badge tone={trace.state === "matched" ? "info" : trace.state === "failed" ? "danger" : "neutral"}>{t(`github:automation.receipt.${trace.state}`)}</Badge>
      <span>{t(`github:automation.${trace.kind}`)}{trace.number ? ` #${trace.number}` : ""}</span>
      {trace.head && <span className="font-mono" title={trace.head}>{trace.head.slice(0, 10)}</span>}
      {trace.state !== "matched" && <span>{t(`github:automation.reason.${trace.reason}`, { defaultValue: trace.reason })}</span>}
    </div>
    {trace.runs.length ? <ul className="flex min-w-0 flex-col gap-2">{trace.runs.map((run) => <RunTrace key={run.id} run={run} />)}</ul>
      : trace.state === "matched" && <span>{t("github:automation.runUnavailable")}</span>}
  </div>
}

function Deliveries({ repo }: { repo: string }) {
  const t = useT()
  const [only, setOnly] = useState(false)
  const v = useHubQuery(["gh", "deliveries", repo, only], () => gh.deliveries(repo, 50, only ? "only" : undefined), { events: ["gh", "run", "patch", "item"], filter: (e) => e.type !== "patch" || e.ops.some((op) => op.type === "item"), debounceMs: 300 })
  const all = t("github:automation.all"), analysis = t("github:automation.filter")
  return (<>
    <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
      <Chips value={only ? analysis : all} onChange={(label) => setOnly(label === analysis)} options={[all, analysis]} />
      <Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => void v.reload()}><RefreshCwIcon />{t("common:action.refresh")}</Button>
    </div>
    <p className="mb-2 type-footnote text-muted-foreground">{t("github:delivery.hint")}</p>
    <ListOf v={v} empty={[t("github:delivery.empty"), t("github:delivery.emptySub")]} row={(d: GhDelivery) => {
      const [dot, label] = delivery(d.status)
      return <Row key={d.id} data-gh-delivery={d.status} title={<span className="break-all font-mono" title={d.id}>{d.event}{d.action ? "." + d.action : ""}</span>}
        sub={<div className="flex min-w-0 flex-col gap-2">
          <Meta><span className="tabular-nums">{tm(d.received)}</span><span className="inline-flex items-center gap-1.5"><StatusDot s={dot} />{label}</span>{d.error && <span className="break-words text-destructive">{d.error}</span>}{d.id.startsWith("poll:") && <span>{t("github:delivery.poll")}</span>}</Meta>
          {d.automation && <AutomationTrace trace={d.automation} />}
        </div>} />
    }} />
  </>)
}
