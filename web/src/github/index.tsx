/* GitHub 页（github.md §10）：接入（GitHub App 推荐，个人令牌备选）、关联的仓库、建议关联、添加仓库。
 * 拿不到这些接口时显示“还没有接入”的占位，不显示示例数据。 */
import { useHubEvents } from "@/store"
import { useCallback, useEffect, useLayoutEffect, useState } from "react"
import { ChevronRightIcon, KeyRoundIcon, PlusIcon, RefreshCwIcon, SparklesIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group"
import { Spinner } from "@/components/ui/spinner"
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { st, toast } from "@/store"
import { Unauthenticated } from "@/api"
import { go, Page, Group, Row, SectionLabel, Meta, Empty, StatusDot, ConnectPrompt } from "@/ui"
import { SettingsFrame } from "@/settings-shell"
import { HoverCard } from "@/components/affect/hover-card-clean"
import { Select } from "@/view-shared"
import { connStatusOf } from "@/api/accounts"
import { cn } from "cn"
import { gh, submitManifest, type GhApp, type GhOverview, type GhRepo, type GhAvailable } from "@/api/github"
import { RepoView } from "@/github/repo"
import { Trans } from "react-i18next"
import { t, useT } from "@/i18n"

/* ── shared ── */
type GhSuggestion = GhOverview["suggestions"][number]
function applySuggestion(s: GhSuggestion): Promise<GhRepo> {
  return s.repo_id
    ? gh.patch(s.repo_id, { project_id: s.project_id })
    : gh.link({ connection_id: s.connection_id, gh_id: s.gh_id, project_id: s.project_id })
}
function mergeLinkedRepo(repos: GhRepo[], repo: GhRepo): GhRepo[] {
  return repos.some((x) => x.id === repo.id)
    ? repos.map((x) => (x.id === repo.id ? repo : x))
    : [...repos, repo]
}
export type Load<T> = { s: "loading" } | { s: "error"; msg: string } | { s: "ok"; v: T }
export const errMsg = (e: unknown) => (e instanceof Error ? e.message : String(e))
export const GH_CONFIG_EVENTS = ["gh_config", "connection"] as const

/** GET /github, re-read on config-plane `gh_config` / `connection` stream notices and when the tab comes back into view */
export function useOverview(events: readonly string[] = GH_CONFIG_EVENTS) {
  const [ov, setOv] = useState<Load<GhOverview>>({ s: "loading" })
  const load = useCallback(() => gh.overview().then((v) => setOv({ s: "ok", v })).catch((e) => {
    if (e instanceof Unauthenticated) { location.reload(); return }
    setOv({ s: "error", msg: errMsg(e) })
  }), [])
  useEffect(() => {
    void load()
    const h = () => { if (document.visibilityState === "visible") void load() }
    document.addEventListener("visibilitychange", h); return () => document.removeEventListener("visibilitychange", h)
  }, [load])
  useHubEvents(events, () => void load())
  return [ov, load] as const
}
/** how a repository's events arrive (r.ingest, a backend value) as a label; unknown kinds show as they are */
export const ingestLabel = (k: string) =>
  k === "app" ? t("github:ingest.app") : k === "repo_hook" ? t("github:ingest.repoHook") : k === "poll" ? t("github:ingest.poll") : k
export function Health({ r }: { r: GhRepo }) {
  const t = useT()
  const [s, l] = !r.enabled ? ["idle", r.problem ?? t("github:shared.disabled")] : r.healthy ? ["done", t("github:shared.ok")] : ["fail", r.problem ?? t("github:shared.problem")]
  return <span className="inline-flex items-center gap-1.5" data-gh-health={s}><StatusDot s={s} />{t("github:shared.health", { ingest: ingestLabel(r.ingest), state: l })}</span>
}
export function Loading() { const t = useT(); return <div className="flex justify-center py-16" role="status" aria-label={t("github:shared.loading")}><Spinner className="size-5 text-muted-foreground" /></div> }
export function Failed({ msg, retry }: { msg: string; retry: () => void }) {
  const t = useT()
  return <div className="flex flex-col items-center gap-3 py-16 text-center" role="alert"><div className="type-headline">{t("github:shared.failed")}</div><div className="type-callout text-muted-foreground">{msg}</div><Button size="sm" variant="outline" onClick={retry}><RefreshCwIcon />{t("common:action.retry")}</Button></div>
}
const ICO = "flex size-8 shrink-0 items-center justify-center rounded-lg bg-muted text-muted-foreground"
function GhMark({ className }: { className?: string }) {
  /* the GitHub mark (lucide dropped brand icons) */
  return <svg viewBox="0 0 16 16" aria-hidden className={className} fill="currentColor"><path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0016 8c0-4.42-3.58-8-8-8z" /></svg>
}
export const GhIcon = () => <span className={ICO}><GhMark className="size-4" /></span>
const projectName = (id: string) => st.projects.find((p) => p.id === id)?.name ?? id

/* one-shot query of #/settings/connections/github?error=…|app=created|link=<project>: read, then the hash is cleaned (which remounts the page) */
let flash: { error?: string; errorCode?: string; app?: string; link?: string } | null = null
function takeQuery() {
  if (!location.hash.includes("?")) return // StrictMode runs the effect twice; the first run already took it
  const [base, query = ""] = location.hash.split("?")
  const p = new URLSearchParams(query)
  flash = { error: p.get("error") ?? undefined, errorCode: p.get("error_code") ?? undefined, app: p.get("app") ?? undefined, link: p.get("link") ?? undefined }
  go(base || "#/settings/connections/github")
}

export function GitHubView({ repo, embedded = false }: { repo?: string; embedded?: boolean }) {
  const q = !repo && location.hash.includes("?")
  useLayoutEffect(() => { if (q) takeQuery() }, [q])
  if (q) return null
  return repo ? <RepoView id={repo} embedded={embedded} /> : <IndexView embedded={embedded} />
}

/** Compact linked repositories & suggestions section embedded under 代码托管 in 设置 · 连接与账号 (settings-conn-1512-full.png). */
export function GitHubReposSection() {
  const t = useT()
  // Default config-plane subscription (`gh_config`, `connection`) refreshes when GitHub repos/links change while ignoring `gh` sync frames.
  const [ov, load] = useOverview()
  const [adding, setAdding] = useState<{ project?: string; connection?: string; gh_id?: number } | null>(null)
  if (ov.s === "loading") return null
  if (ov.s === "error") {
    return (
      <div className="mt-3 flex items-center justify-between gap-2 rounded-lg border border-border/60 px-3 py-2 type-footnote text-muted-foreground" role="status" data-gh-repos-embed-error>
        <span>{ov.msg || t("manage:connections.embedLoadFailed")}</span>
        <Button size="xs" variant="ghost" onClick={() => void load()}>{t("common:action.retry")}</Button>
      </div>
    )
  }
  const v = ov.v
  if (!v || !Array.isArray(v.repos) || !Array.isArray(v.suggestions) || !Array.isArray(v.connections)) {
    return (
      <div className="mt-3 flex items-center justify-between gap-2 rounded-lg border border-border/60 px-3 py-2 type-footnote text-muted-foreground" role="status" data-gh-repos-embed-error>
        <span>{t("manage:connections.embedLoadFailed")}</span>
        <Button size="xs" variant="ghost" onClick={() => void load()}>{t("common:action.retry")}</Button>
      </div>
    )
  }
  const hasAny = v.repos.length > 0 || v.suggestions.length > 0 || v.connections.length > 0 || (v.apps?.length ?? 0) > 0
  if (!hasAny) return null
  return (
    <div className="mt-3 flex flex-col gap-2" data-gh-repos-embed>
      <div className="flex items-center justify-between gap-2 px-1">
        <SectionLabel className="mb-0">{t("github:index.repos", { n: v.repos.length })}</SectionLabel>
        <div className="flex items-center gap-1">
          {v.connections.length > 0 && (
            <Button size="xs" variant="ghost" className="text-muted-foreground hover:text-foreground" onClick={() => setAdding({})} data-gh-embed-add>
              <PlusIcon className="size-3.5" />
              {t("github:index.addRepo")}
            </Button>
          )}
          <Button size="xs" variant="ghost" className="text-muted-foreground hover:text-foreground" onClick={() => go("#/settings/connections/github")} data-gh-embed-manage>
            {t("manage:connections.manageGithub")}
          </Button>
        </div>
      </div>
      {(v.repos.length > 0 || v.suggestions.length > 0) && (
        <Group>
          {v.repos.map((r) => (
            <Row
              key={r.id}
              icon={<GhIcon />}
              onClick={() => go("#/settings/connections/github/" + r.id)}
              data-gh-repo={r.full_name}
              title={<span className="type-code">{r.full_name}</span>}
              sub={<Meta><span>{r.project ? t("github:index.project", { name: r.project.name }) : t("github:index.noProject")}</span><Health r={r} /><span>{t("github:shared.openPrs", { count: r.open_prs })}</span></Meta>}
            >
              <ChevronRightIcon className="size-4 text-tertiary" />
            </Row>
          ))}
          {v.suggestions.map((s) => (
            <Row
              key={s.project_id}
              icon={<span className={cn(ICO, "bg-blue/10 text-blue")}><SparklesIcon className="size-4" strokeWidth={1.5} /></span>}
              title={<span><Trans t={t} i18nKey="github:index.suggestTitle" values={{ repo: s.full_name, project: projectName(s.project_id) }} components={{ mono: <span className="type-code font-medium" /> }} /></span>}
              sub={t("github:shared.linkHint")}
              data-gh-suggest={s.full_name}
            >
              <Button size="xs" variant="outline" onClick={() => void applySuggestion(s).then(() => { toast(t("github:shared.linked", { name: s.full_name })); void load() }, (e) => toast(errMsg(e)))}>
                {t("github:shared.link")}
              </Button>
            </Row>
          ))}
        </Group>
      )}
      {adding && <AddRepoDialog ov={v} init={adding} onClose={() => setAdding(null)} onDone={(r) => { setAdding(null); void load(); go("#/settings/connections/github/" + r.id) }} />}
    </div>
  )
}

/* ── #/settings/connections/github ── */
function IndexView({ embedded = false }: { embedded?: boolean }) {
  const t = useT()
  const [ov, load] = useOverview()
  const [note] = useState(() => flash)
  useEffect(() => { flash = null }, [])
  const [adding, setAdding] = useState<{ project?: string; connection?: string; gh_id?: number } | null>(note?.link ? { project: note.link } : null)
  const [pat, setPat] = useState(false)
  const [createApp, setCreateApp] = useState<{ forOrg?: boolean } | null>(null)
  const v = ov.s === "ok" ? ov.v : null
  const connected = !!v?.connections.length
  const hasUninstalledApp = !!v?.apps.some((a) => !a.installed)
  const personalOnlyOwnerOf = (a: GhApp) =>
    a.private && a.installed && a.account_type === "User" ? (a.owner || a.installed_account || "") : ""
  const personalOnlyApps = (v?.apps ?? [])
    .map((a) => ({ app: a, owner: personalOnlyOwnerOf(a) }))
    .filter((x) => x.owner)
  const repoBase = "#/settings/connections/github/"
  const actionsNode = connected ? <Button size="sm" onClick={() => setAdding({})} data-gh-add><PlusIcon />{t("github:index.addRepo")}</Button> : undefined
  const body = (
    <>
      <div className="flex flex-col gap-8">
        {/* note.error is the Hub's message in the browser's language (a redirect from GitHub carries no UI language);
            a known note.errorCode is rendered from the web's own catalog instead */}
        {note?.error && <div role="alert" className="rounded-xl bg-destructive/8 px-4 py-3 type-callout anim-in" data-gh-error><div className="type-headline text-destructive">{t("github:index.notDone")}</div><div className="mt-0.5 text-muted-foreground">{note.errorCode === "vault_needed" ? t("github:index.vaultNeeded") : note.error}</div>{note.errorCode === "vault_needed" && <a href="#/settings/vault" className="mt-1 inline-block steve-link">{t("github:index.enableVault")}</a>}</div>}
        {note?.app === "created" && hasUninstalledApp && <div role="status" className="rounded-xl bg-muted/60 px-4 py-3 type-callout anim-in" data-gh-created><div className="type-headline">{t("github:index.appCreated")}</div><div className="mt-0.5 text-muted-foreground">{t("github:index.appCreatedSub")}</div></div>}
        {ov.s === "loading" ? <Loading /> : ov.s === "error" ? <Failed msg={ov.msg} retry={load} /> : v && <>
          {!connected && !v.apps.length && <ConnectCard onPat={() => setPat(true)} />}
          {(v.apps.length > 0 || connected) && <section><SectionLabel right={<Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => setCreateApp({})} data-gh-new-app><PlusIcon />{t("github:index.newApp")}</Button>}>GitHub App</SectionLabel>
            {v.apps.length > 0 ? <>
              <Group>{v.apps.map((a) => {
                const installed = a.installed
                const personalOnlyOwner = personalOnlyOwnerOf(a)
                const installBtn = (
                  <Button size="sm" variant={installed ? "ghost" : "default"} className="max-sm:px-2" nativeButton={false}
                    render={<a href={a.html_url.replace(/\/$/, "") + "/installations/new"} />}
                    aria-label={installed ? t("github:index.installMore") : t("github:index.install")}
                    data-gh-install data-gh-install-scope={personalOnlyOwner ? "personal" : undefined}>
                    <PlusIcon className="sm:hidden" /><span className={cn(installed && "max-sm:hidden")}>{installed ? t("github:index.installMore") : t("github:index.install")}</span>
                  </Button>
                )
                return (
                  <Row key={a.app_id} icon={<GhIcon />} title={a.slug} sub={<Meta><span>{a.owner || t("github:index.personalAccount")}</span><span>{t("github:index.botIdentity", { slug: a.slug })}</span></Meta>} data-gh-app={a.slug}>
                    {personalOnlyOwner
                      ? <HoverCard side="bottom" align="end" openDelay={150} width={300} content={
                          <div className="flex flex-col gap-2" data-gh-personal-hover={a.slug}>
                            <p className="type-footnote text-foreground">{t("github:index.personalOnlyHint", { owner: personalOnlyOwner })}</p>
                            <div><Button size="xs" variant="outline" onClick={() => setCreateApp({ forOrg: true })} data-gh-personal-new-org><PlusIcon />{t("github:index.newOrgApp")}</Button></div>
                          </div>
                        }>{installBtn}</HoverCard>
                      : installBtn}
                  </Row>
                )
              })}</Group>
              {personalOnlyApps.map(({ app, owner }) => (
                <p key={app.app_id} className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 px-1 type-footnote text-muted-foreground" data-gh-personal-note={app.slug}>
                  <span>{t(v.apps.length > 1 ? "github:index.personalOnlyNamed" : "github:index.personalOnlyHint", { slug: app.slug, owner })}</span>
                  <button type="button" className="steve-link" onClick={() => setCreateApp({ forOrg: true })} data-gh-personal-note-action>{t("github:index.newOrgApp")}</button>
                </p>
              ))}
            </> : <Group>
              <Row icon={<GhIcon />} title={t("github:index.newApp")} sub={t("github:index.noAppSub")} onClick={() => setCreateApp({})} data-gh-new-app-row>
                <ChevronRightIcon className="size-4 text-tertiary" />
              </Row>
            </Group>}
          </section>}
          {connected && <section><SectionLabel right={!v.connections.some((c) => c.kind === "pat") ? <Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => setPat(true)} data-gh-pat-open><KeyRoundIcon />{t("github:shared.usePat")}</Button> : undefined}>{t("github:index.connections")}</SectionLabel>
            <Group>{v.connections.map((c) => (
              <Row key={c.id} icon={<GhIcon />} title={c.account || c.id} sub={<Meta><span>{c.kind === "app" ? (c.target ? t("github:index.connAppTarget", { target: c.target }) : t("github:index.connApp")) : t("github:index.connPat")}</span><span className="inline-flex items-center gap-1.5"><StatusDot s={c.status === "ok" ? "done" : "fail"} />{c.status === "ok" ? t("github:shared.ok") : connStatusOf(c)[0]}</span></Meta>} data-gh-conn={c.kind} />))}</Group></section>}
          {v.suggestions.length > 0 && <section><SectionLabel>{t("github:index.suggestions")}</SectionLabel>
            <Group>{v.suggestions.map((s) => (
              <Row key={s.project_id} icon={<span className={ICO}><SparklesIcon className="size-4" strokeWidth={1.5} /></span>} title={<span><Trans t={t} i18nKey="github:index.suggestTitle" values={{ repo: s.full_name, project: projectName(s.project_id) }} components={{ mono: <span className="font-medium" /> }} /></span>} sub={t("github:shared.linkHint")} data-gh-suggest={s.full_name}>
                <Button size="sm" variant="outline" onClick={() => void applySuggestion(s).then(() => { toast(t("github:shared.linked", { name: s.full_name })); void load() }, (e) => toast(errMsg(e)))}>{t("github:shared.link")}</Button>
              </Row>))}</Group></section>}
          {connected && <section><SectionLabel>{t("github:index.repos", { n: v.repos.length })}</SectionLabel>
            {v.repos.length ? <Group>{v.repos.map((r) => (
              <Row key={r.id} icon={<GhIcon />} onClick={() => go(repoBase + r.id)} data-gh-repo={r.full_name}
                title={r.full_name}
                sub={<Meta><span>{r.project ? t("github:index.project", { name: r.project.name }) : t("github:index.noProject")}</span><Health r={r} /><span>{t("github:shared.openPrs", { count: r.open_prs })}</span></Meta>}>
                <ChevronRightIcon className="size-4 text-tertiary" /></Row>))}</Group>
              : <Empty title={t("github:index.noRepoYet")} sub={t("github:index.noRepoSub")} />}</section>}
        </>}
      </div>
      {createApp && <CreateAppDialog forOrg={createApp.forOrg} onClose={() => setCreateApp(null)} />}
      {pat && <PatDialog onClose={() => setPat(false)} onDone={() => { setPat(false); void load() }} />}
      {adding && v && <AddRepoDialog ov={v} init={adding} onClose={() => setAdding(null)} onDone={(r) => { setAdding(null); void load(); go(repoBase + r.id) }} />}
    </>
  )
  return embedded
    ? <SettingsFrame title="GitHub" sub={t("github:index.sub")} back={["#/settings/connections", t("manage:settings.catConnections")]} actions={actionsNode} wide paneId="connections">{body}</SettingsFrame>
    : <Page title="GitHub" sub={t("github:index.sub")} max={720} actions={actionsNode}>{body}</Page>
}

function CreateAppDialog({ forOrg, onClose }: { forOrg?: boolean; onClose: () => void }) {
  const t = useT()
  const [owner, setOwner] = useState(""), [busy, setBusy] = useState(false)
  const trimmed = owner.trim()
  const canSubmit = !busy && (!forOrg || trimmed.length > 0)
  const create = async () => {
    if (!canSubmit) return
    setBusy(true)
    try { submitManifest(await gh.manifest(trimmed || undefined)) } catch (e) { setBusy(false); toast(errMsg(e)) }
  }
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="gap-4 rounded-2xl sm:max-w-[480px]" data-gh-create-app-dialog>
        <DialogHeader><DialogTitle className="type-headline">{forOrg ? t("github:createApp.orgTitle") : t("github:createApp.title")}</DialogTitle>
          <DialogDescription className="type-callout">{t("github:createApp.desc")}</DialogDescription></DialogHeader>
        <Field className="gap-1.5"><FieldLabel htmlFor="gh-new-app-owner">{forOrg ? t("github:createApp.orgLabel") : t("github:connect.owner")}</FieldLabel>
          <Input id="gh-new-app-owner" autoFocus className="rounded-lg font-mono" value={owner} onChange={(e) => setOwner(e.target.value)}
            placeholder={forOrg ? t("github:createApp.orgPlaceholder") : t("github:connect.ownerPlaceholder")} autoComplete="off" spellCheck={false}
            onKeyDown={(e) => { if (e.key === "Enter" && canSubmit) void create() }} />
          <FieldDescription className="type-footnote">{t("github:connect.ownerHint")}</FieldDescription></Field>
        <DialogFooter className="gap-2"><Button variant="outline" onClick={onClose}>{t("common:action.cancel")}</Button><Button disabled={!canSubmit} onClick={() => void create()} data-gh-create-app-go>{busy && <Spinner className="size-3.5" />}{t("github:createApp.submit")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function ConnectCard({ onPat }: { onPat: () => void }) {
  const t = useT()
  const [owner, setOwner] = useState(""), [busy, setBusy] = useState(false)
  const create = async () => {
    setBusy(true)
    try { submitManifest(await gh.manifest(owner.trim() || undefined)) } catch (e) { setBusy(false); toast(errMsg(e)) }
  }
  return (
    <ConnectPrompt icon={<GhMark />} title={t("github:connect.title")} sub={t("github:connect.intro")} data-gh-connect
      action={<>
        <Button onClick={() => void create()} disabled={busy} data-gh-create-app>{busy ? <Spinner className="size-3.5" /> : <GhMark className="size-4" />}{t("github:connect.createApp")}</Button>
        <Button variant="outline" onClick={onPat} data-gh-pat-open><KeyRoundIcon />{t("github:shared.usePat")}</Button>
      </>}>
      <FieldGroup className="gap-3 pt-1">
        <Field className="gap-1.5"><FieldLabel htmlFor="gh-owner">{t("github:connect.owner")}</FieldLabel>
          <Input id="gh-owner" className="max-w-xs rounded-lg font-mono" value={owner} onChange={(e) => setOwner(e.target.value)} placeholder={t("github:connect.ownerPlaceholder")} autoComplete="off" spellCheck={false} />
          <FieldDescription className="type-footnote">{t("github:connect.ownerHint")}</FieldDescription></Field>
      </FieldGroup>
    </ConnectPrompt>
  )
}

function PatDialog({ onClose, onDone }: { onClose: () => void; onDone: () => void }) {
  const t = useT()
  const [token, setToken] = useState(""), [busy, setBusy] = useState(false)
  const save = async () => {
    setBusy(true)
    try { await gh.connectPat(token.trim()); toast(t("github:pat.done")); onDone() } catch (e) { toast(errMsg(e)) } finally { setBusy(false) }
  }
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="gap-4 rounded-2xl sm:max-w-[480px]" data-gh-pat-dialog>
        <DialogHeader><DialogTitle className="type-headline">{t("github:pat.title")}</DialogTitle>
          <DialogDescription className="type-callout">{t("github:pat.desc")}</DialogDescription></DialogHeader>
        <Field className="gap-1.5"><FieldLabel htmlFor="gh-token">{t("github:pat.token")}</FieldLabel>
          <Input id="gh-token" type="password" autoFocus className="rounded-lg font-mono" value={token} onChange={(e) => setToken(e.target.value)} placeholder="github_pat_…" autoComplete="off" spellCheck={false} onKeyDown={(e) => { if (e.key === "Enter" && token.trim() && !busy) void save() }} />
          <FieldDescription className="type-footnote">{t("github:pat.hint")}</FieldDescription></Field>
        <DialogFooter className="gap-2"><Button variant="outline" onClick={onClose}>{t("common:action.cancel")}</Button><Button disabled={!token.trim() || busy} onClick={() => void save()} data-gh-pat-go>{busy && <Spinner className="size-3.5" />}{t("github:pat.connect")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/* 添加仓库：选连接 → 连接能看到的仓库 → 可选的项目 */
function AddRepoDialog({ ov, init, onClose, onDone }: { ov: GhOverview; init: { project?: string; connection?: string; gh_id?: number }; onClose: () => void; onDone: (r: GhRepo) => void }) {
  const t = useT()
  const [conn, setConn] = useState(init.connection ?? ov.connections.find((c) => c.status === "ok")?.id ?? ov.connections[0]?.id ?? "")
  const [list, setList] = useState<GhAvailable[] | null>(null), [err, setErr] = useState("")
  const [pick, setPick] = useState<number | null>(init.gh_id ?? null), [busy, setBusy] = useState(false)
  const taken = new Set(ov.repos.map((r) => r.project?.id).filter(Boolean))
  const projects = st.projects.filter((p) => !p.archived && (!taken.has(p.id) || p.id === init.project))
  const [project, setProject] = useState(init.project && projects.some((p) => p.id === init.project) ? init.project : "none")
  useEffect(() => {
    if (!conn) return
    setList(null); setErr("")
    gh.available(conn).then(setList, (e) => setErr(errMsg(e)))
  }, [conn])
  const go_ = async () => {
    if (pick == null) return
    setBusy(true)
    try { const r = await gh.link({ connection_id: conn, gh_id: pick, project_id: project === "none" ? null : project }); toast(t("github:shared.linked", { name: r.full_name })); onDone(r) } catch (e) { toast(errMsg(e)) } finally { setBusy(false) }
  }
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="gap-4 rounded-2xl sm:max-w-[520px]" data-gh-add-dialog>
        <DialogHeader><DialogTitle className="type-headline">{t("github:index.addRepo")}</DialogTitle>
          <DialogDescription className="type-callout">{t("github:add.desc")}</DialogDescription></DialogHeader>
        <FieldGroup className="gap-4">
          {ov.connections.length > 1 && <Field orientation="horizontal" className="justify-between"><FieldLabel>{t("github:add.connection")}</FieldLabel>
            <Select align="end" testId="gh-conn" value={conn} onChange={(x) => { setConn(x); setPick(null) }} options={ov.connections.map((c) => ({ v: c.id, l: c.kind === "app" && c.target ? t("github:add.connAppOption", { target: c.target, account: c.account }) : t("github:add.connOption", { account: c.account, kind: c.kind === "app" ? t("github:add.app") : t("github:shared.pat") }) }))} /></Field>}
          <div className="flex flex-col gap-1.5"><div className="type-label text-muted-foreground" id="gh-avail-label">{t("github:add.repo")}</div>
            {err ? <div role="alert" className="type-callout text-destructive">{err}</div> : !list ? <Loading /> : !list.length ? <div className="py-4 type-callout text-muted-foreground">{t("github:add.noneVisible")}</div> :
              <RadioGroup value={pick ?? ""} onValueChange={(v) => setPick(v as number)} aria-labelledby="gh-avail-label" className="flex max-h-64 flex-col gap-0 overflow-y-auto rounded-xl bg-muted/60 p-1">
                {list.map((a) => (
                  <label key={a.gh_id} className={"flex cursor-pointer items-center gap-3 rounded-lg px-3 py-2.5 transition-colors has-[[data-disabled]]:cursor-default has-[[data-disabled]]:opacity-60 " + (pick === a.gh_id ? "bg-primary/10" : "hover:bg-accent")} data-gh-avail={a.full_name}>
                    <RadioGroupItem value={a.gh_id} disabled={a.linked} />
                    <span className="min-w-0 flex-1 truncate type-callout">{a.full_name}</span>
                    <span className="type-footnote text-muted-foreground">{a.linked ? t("github:add.alreadyLinked") : a.private ? t("github:repo.private") : t("github:repo.public")}</span>
                  </label>))}
              </RadioGroup>}
          </div>
          <Field orientation="horizontal" className="justify-between"><div><FieldLabel>{t("github:add.project")}</FieldLabel><FieldDescription className="type-footnote">{t("github:add.projectHint")}</FieldDescription></div>
            <Select align="end" testId="gh-project" value={project} onChange={setProject} options={[{ v: "none", l: t("github:add.notYet") }, ...projects.map((p) => ({ v: p.id, l: p.name }))]} /></Field>
        </FieldGroup>
        <DialogFooter className="gap-2"><Button variant="outline" onClick={onClose}>{t("common:action.cancel")}</Button><Button disabled={pick == null || busy} onClick={() => void go_()} data-gh-add-go>{busy && <Spinner className="size-3.5" />}{t("github:shared.link")}</Button></DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/* ── 项目页的 GitHub：概览里一行“关联的仓库”，设置里一行关联或接入 ── */
/** Load repository links for a Git project. */
export function useProjectGitHub(project: string | undefined) {
  const [ov, setOv] = useState<GhOverview | null>(null)
  const [error, setError] = useState("")
  useEffect(() => {
    setOv(null); setError("")
    if (!project) return
    let live = true
    gh.overview().then((v) => { if (live) setOv(v) }, (e) => { if (live) setError(errMsg(e)) })
    return () => { live = false }
  }, [project])
  return [ov, setOv, error] as const
}
export const projectRepo = (ov: GhOverview, project: string) => ov.repos.find((x) => x.project?.id === project)

/** the settings row: the linked repository, the suggested one to link, or the way to link one */
export function GitHubLine({ project, ov, onOv }: { project: string; ov: GhOverview; onOv: (v: GhOverview) => void }) {
  const t = useT()
  const r = projectRepo(ov, project), s = ov.suggestions.find((x) => x.project_id === project)
  return r
    ? <Row icon={<GhIcon />} onClick={() => go("#/settings/connections/github/" + r.id)} title={r.full_name} sub={<Meta><Health r={r} /><span>{t("github:shared.openPrs", { count: r.open_prs })}</span></Meta>} data-gh-line><ChevronRightIcon className="size-4 text-tertiary" /></Row>
    : s ? <Row icon={<GhIcon />} title={<span><Trans t={t} i18nKey="github:line.suggestTitle" values={{ repo: s.full_name }} components={{ mono: <span className="font-medium" /> }} /></span>} sub={t("github:shared.linkHint")} data-gh-line>
        <Button size="sm" variant="outline" onClick={() => void applySuggestion(s).then((x) => { toast(t("github:shared.linked", { name: x.full_name })); onOv({ ...ov, repos: mergeLinkedRepo(ov.repos, x), suggestions: ov.suggestions.filter((y) => y !== s) }) }, (e) => toast(errMsg(e)))} data-gh-line-suggest>{t("github:shared.link")}</Button></Row>
    : <Row icon={<GhIcon />} title={t("github:shared.noRepo")} sub={ov.connections.length ? t("github:line.linkedSub") : t("github:line.connectFirst")} data-gh-line>
        <Button size="sm" variant="outline" onClick={() => go(ov.connections.length ? "#/settings/connections/github?link=" + encodeURIComponent(project) : "#/settings/connections/github")} data-gh-line-link>{ov.connections.length ? t("github:line.linkRepo") : t("github:shared.connectGithub")}</Button></Row>
}

