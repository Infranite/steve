/* 接入账号 (channels-personas.md §2.2, §8; prototype channels.tsx AccountView): health, who it speaks as, the default
 * response rules, your trigger words, the permission check, “授权你本人”, and its groups and DMs. Route #/channels/acc/:id
 * (connection or account id). Re-authorizing and removing the account live on the accounts page; connecting on 接入. */
import { useEffect, useState } from "react"
import { ChevronRightIcon, RefreshCwIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Switch } from "@/components/ui/switch"
import { Spinner } from "@/components/ui/spinner"
import { go, Page, Group, Row, SectionLabel, Meta, Empty, StatusDot, Notice, Note, Blank } from "@/ui"
import { Clamp } from "@/auto/common"
import { Select } from "@/view-shared"
import { tm, toast } from "@/store"
import { useBusy } from "@/accounts/load"
import { fetchSharedPersonas } from "@/data/personas"
import { matchesConfigSpaceEvent } from "@/channels/space-events"
import { useHubQuery } from "@/data/use-hub-query"
import { accountsApi, CONN_STATUS } from "@/api/accounts"
import { channelsApi, type ChannelAccount, type Rule, type Space, type Trigger } from "@/api/channels"
import { GroupedSpaces } from "@/channels/space-groups"
import { Rules, ruleOk } from "@/channels/rules"
import { ActorAvatar } from "@/components/actor-avatar"
import { PermissionList } from "@/integrations/feishu"
import { integrationsApi, type IAdapter } from "@/api/integrations"
import { receiveNote, selfSidesFor } from "@/integrations/sides"
import { SEND_DELAY_OPTIONS_S } from "@/channels/trigger-model"
import { ScopePicker, TriggerAdvancedControls, TriggerWordsEditor } from "@/channels/trigger-controls"
import { useT } from "@/i18n"

export { ScopePicker }

export function AccountView({ id }: { id: string }) {
  const t = useT()
  const L = useHubQuery(["channels", "account", id], async () => {
    const ig = await integrationsApi.all()
    const [a, personas] = await Promise.all([channelsApi.account(id, ig), fetchSharedPersonas()])
    /* “你本人” through this bot: a side acting as you that pairs with this bot's adapter, and its connections */
    const adapters: IAdapter[] = ig.providers.flatMap((p) => p.adapters)
    const sides = a && a.mode === "bot" ? selfSidesFor(adapters, a.connection.adapter) : []
    const all = sides.length ? await accountsApi.connections() : []
    const self = all.filter((c) => sides.some((x) => x.id === c.adapter))
    const side = (sides[0] as IAdapter | undefined) ?? null
    return { a, personas, self, side }
  }, { events: ["connection", "account_config", "space", "space_cleanup", "persona", "channel"], filter: matchesConfigSpaceEvent })
  const [busy, act] = useBusy(), [rules, setRules] = useState<Rule[] | null>(null)
  const back: [string, string] = ["#/channels", t("channels:list.title")]
  if (L.loading) return <Page title={t("channels:account.title")} back={back}><div className="flex justify-center py-16"><Spinner className="size-5 text-muted-foreground" /></div></Page>
  if (L.error || !L.data) return <Page title={t("channels:account.title")} back={back}><Empty title={L.error?.message ?? ""} /></Page>
  const { a, personas, self, side } = L.data
  if (!a) return <Page title={t("channels:account.title")} back={back}><Empty title={t("channels:account.notFound")} sub={t("channels:account.notFoundSub")} /></Page>
  const me = a.mode === "self", c = a.connection
  const [st, dot] = CONN_STATUS[c.status] ?? [c.status, "idle"]
  const patch = async (b: Parameters<typeof channelsApi.patchAccount>[1], ok: string) => { const r = await act(() => channelsApi.patchAccount(c.id, b), ok); if (r) await L.reload(); return !!r }
  const rulesNow = rules ?? a.rules
  const recv = (() => { const n = receiveNote(a.receive); return n ? t(`channels:account.${n}`) : "" })()
  const bad = c.status !== "ok"
  const test = () => void act(() => accountsApi.test(c.id)).then((r) => { if (r) { toast(t(r.status === "ok" ? "channels:account.testOk" : "channels:account.testFailed")); void L.reload() } })
  return (
    <Page title={a.name} back={back} max={700}
      sub={<Meta><span>{a.provider.name}</span><span>{t(me ? "channels:word.you" : "channels:word.bot")}</span>{!bad && <span className="inline-flex items-center gap-1" data-conn-state><StatusDot s={dot} />{[st, recv].filter(Boolean).join(t("channels:account.sep"))}</span>}</Meta>}
      actions={<div className="flex items-center gap-1"><Button size="sm" variant="ghost" className="text-muted-foreground" disabled={busy} onClick={test} data-conn-test aria-label={t("channels:account.test")}><RefreshCwIcon /><span className="max-sm:hidden">{t("channels:account.test")}</span></Button>
        <Button size="sm" variant="ghost" className="text-muted-foreground" onClick={() => go(me ? `#/settings/myconn/connections/${encodeURIComponent(c.id)}` : `#/settings/connections/connections/${encodeURIComponent(c.id)}`)} data-open-account>{t("channels:account.accountAuth")}</Button></div>}>
      <div className="flex flex-col gap-8" data-channel-account={c.id}>
        {bad && <Notice tone={c.status === "reauth" ? "attention" : "destructive"} data-conn-state
          action={(c.status === "reauth" || c.status === "error") && <Button size="sm" variant="outline" onClick={() => go(`#/settings/connections/accounts/${a.account.id}/reauth`)}>{t("channels:account.reauth")}</Button>}>
          <div className="font-medium">{t("channels:account.badTitle", { status: st })}</div>
          <div className="type-footnote text-muted-foreground">{[c.health.last_error ? <Clamp key="e" text={c.health.last_error} lines={2} /> : null, c.health.last_ok ? t("channels:account.lastOk", { time: tm(c.health.last_ok) }) : ""].filter(Boolean).map((x, n) => <div key={n}>{x}</div>)}</div>
        </Notice>}
        <section><SectionLabel>{t("channels:account.spacesLabel", { n: a.spaces.length })}</SectionLabel>
          <GroupedSpaces a={a} empty={t(me ? "channels:account.noSessions" : "channels:account.noGroups")} onChanged={() => void L.reload()} />
        </section>
        <section><SectionLabel>{t("channels:account.defaultRules")}</SectionLabel>
          {!me && <Group className="mb-2"><Row icon={<ActorAvatar actorId={a.personaBot ?? "me"} size={32} />} title={t("channels:account.defaultPersona", { name: a.persona?.name ?? "—" })} sub={t("channels:account.defaultPersonaSub")}>
              <Select align="end" testId="acc-default-persona" value={a.persona?.id ?? ""} onChange={(v) => void patch({ persona_id: v }, t("channels:account.personaChanged"))} options={personas.map((p) => ({ v: p.id, l: p.name }))} /></Row></Group>}
          {me && <div className="mb-2 type-footnote text-muted-foreground">{t("channels:account.selfSub")}</div>}
          <Rules rules={rulesNow} self={me} onChange={setRules} note={t("channels:account.rulesNote")} />
          {rules && <div className="mt-2 flex gap-2"><Button size="sm" disabled={busy || !rules.every(ruleOk)} onClick={() => void patch({ rules }, t("channels:word.rulesSaved")).then((ok) => ok && setRules(null))} data-acc-rules-save>{t("channels:word.saveRules")}</Button><Button size="sm" variant="ghost" onClick={() => setRules(null)}>{t("channels:word.revert")}</Button></div>}
          <Group className="mt-2">
            {me && <Row title={t("channels:account.aiMarkTitle")} sub={t("channels:account.aiMarkSub")}>
              <Switch aria-label={t("channels:account.aiMarkTitle")} checked={a.aiMark} disabled={busy}
                onCheckedChange={(v) => void patch({ ai_mark: v }, t(v ? "channels:account.aiMarkOn" : "channels:account.aiMarkOff"))} data-acc-ai-mark /></Row>}
            <Row title={t("channels:account.sendDelayTitle")} sub={t("channels:account.sendDelaySub")}>
            <Select align="end" testId="acc-send-delay" disabled={busy} value={a.sendDelay.set === null ? "default" : String(a.sendDelay.set)}
              onChange={(v) => void patch({ send_delay_s: v === "default" ? null : Number(v) }, t("channels:account.sendDelaySaved"))}
              options={[{ v: "default", l: t("channels:account.sendDelayDefault", { n: a.sendDelay.def }) }, ...SEND_DELAY_OPTIONS_S.map((n) => ({ v: String(n), l: t("channels:account.sendDelaySeconds", { n }) }))]} /></Row></Group>
        </section>
        {me && <TriggerSection a={a} onSave={(x) => patch({ trigger: x }, t("channels:account.triggerSaved"))} busy={busy} />}
        {side && <section><SectionLabel>{t("channels:word.you")}</SectionLabel>
          {self.length ? <Group>{self.map((s) => <Row key={s.id} icon={<ActorAvatar actorId="me" size={28} />} title={t("channels:account.selfAuthorized")} sub={t("channels:account.selfAuthorizedSub", { status: CONN_STATUS[s.status]?.[0] ?? s.status })} onClick={() => go(`#/settings/myconn/connections/${encodeURIComponent(s.id)}`)} data-channel-self-link><span className="type-footnote text-muted-foreground">{t("manage:settings.goSettings")}</span><ChevronRightIcon className="size-4 text-tertiary" /></Row>)}</Group>
            : <Group><Row icon={<ActorAvatar actorId="me" size={28} />} title={t("manage:settings.catMyConn")} sub={t("channels:account.selfAuthHint")} onClick={() => go("#/settings/myconn")} data-self-auth data-channel-self-link><span className="type-footnote text-muted-foreground">{t("manage:settings.goSettings")}</span><ChevronRightIcon className="size-4 text-tertiary" /></Row></Group>}</section>}
        {!me && <section><SectionLabel>{t("channels:account.permissions")}</SectionLabel>{a.permissions ? <PermissionList checks={a.permissions} /> : <Blank data-permissions="none">{t("channels:account.permissionsNone")}</Blank>}</section>}
      </div>
    </Page>
  )
}

export function TriggerSection({ a, onSave, busy }: { a: { connection: Pick<ChannelAccount["connection"], "id">; trigger: Trigger | null; spaces: Space[] }; onSave: (t: Partial<Trigger>) => Promise<boolean>; busy: boolean }) {
  const t = useT()
  /* `/bot` is your command anywhere: every space you can see, not only this account's */
  const [all, setAll] = useState<Space[] | null>(null)
  useEffect(() => { let live = true; channelsApi.spaces().then((x) => live && setAll(x), () => live && setAll(a.spaces)); return () => { live = false } }, [a.connection.id])
  const tr = a.trigger
  if (!tr) return <section><SectionLabel>{t("channels:trigger.label")}</SectionLabel>
    <div className="rounded-xl bg-muted/60 px-4 py-3.5 type-callout text-muted-foreground">{t("channels:trigger.unsupported")}</div></section>
  const spaces = all ?? a.spaces
  return (
    <section data-trigger><SectionLabel>{t("channels:trigger.label")}</SectionLabel>
      <Group>
        <Row title={t("channels:trigger.enable")} sub={t("channels:trigger.enableSub")}><Switch aria-label={t("channels:trigger.enable")} checked={tr.on} disabled={busy} onCheckedChange={(v) => void onSave({ on: v })} data-trigger-on /></Row>
        <Row title={t("channels:trigger.words")} sub={t("channels:trigger.wordsSub")}>
          <TriggerWordsEditor words={tr.words} busy={busy} onSave={onSave} />
        </Row>
        {tr.on && <TriggerAdvancedControls trigger={tr} spaces={spaces} busy={busy} onSave={onSave} verbose />}
      </Group>
      {tr.on && <Note>{t("channels:trigger.note")}</Note>}
    </section>
  )
}
