/* 设置 · 保险箱 (accounts-vault.md §8): passkeys for local verification, the key store and its state, recovery and key rotation. */
import { useState } from "react"
import { LockIcon, TrashIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { TextField } from "@/components/ui/input"
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog"
import { Row, Empty, go, Panel, Section, Loading, FieldRow, Notice } from "@/ui"
import { st, tm, useShellStore } from "@/store"
import { vaultApi, keyStoreState } from "@/api/vault"
import { useBusy } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { RegisterPasskey } from "@/vault/reveal"
import { RecoveryCode } from "@/vault/index"
import { lazy } from "@/api/accounts"
import { t as tr, useT } from "@/i18n"

/** the settings category: [id, label, icon, description] like manage.tsx CATS; label and description are read at render time */
export const VAULT_CAT: [string, string, any, string] = lazy<[string, string, any, string]>([() => "vault", () => tr("vault:settings.cat"), () => LockIcon, () => tr("vault:settings.catSub")])

export function VaultSettingsPane() {
  const t = useT()
  useShellStore()
  const wsOwner = st.workspaces.find((w) => w.id === st.workspace?.id)?.role === "owner"
  const L = useHubQuery(["vault", "settings"], async () => {
    const status = await vaultApi.status()
    const passkeys = status.initialized ? await vaultApi.passkeys().then(
      (keys) => ({ keys, error: null }),
      (e: Error) => ({ keys: [], error: e.message }),
    ) : null
    return { status, passkeys }
  }, { events: ["vault"] })
  const [busy, act] = useBusy(), [code, setCode] = useState(""), [rotated, setRotated] = useState<string | null>(null), [ask, setAsk] = useState(false), [rm, setRm] = useState<{ id: string; name: string } | null>(null)
  if (L.loading) return <Loading />
  if (L.error || !L.data) return <Empty title={L.error?.message ?? ""} />
  const { status: s, passkeys } = L.data
  if (!s.initialized) return wsOwner
    ? <Panel><Row title={t("vault:settings.notEnabled")} sub={t("vault:settings.notEnabledSub")} onClick={() => go("#/vault")} controls><Button size="sm" variant="outline" onClick={() => go("#/vault")}>{t("vault:settings.goEnable")}</Button></Row></Panel>
    : <Panel><Row title={t("vault:settings.notEnabled")} sub={t("vault:settings.notEnabledOwnerOnly")} data-vault-owner-only /></Panel>
  if (rotated) return <RecoveryCode title={t("vault:recovery.newTitle")} code={rotated} onDone={() => { setRotated(null); void L.reload() }} />
  const bad = s.keychain !== "ok"
  const recover = <Section label={t("vault:settings.recoverSection")} note={t("vault:settings.recoverNote")} data-vault-recover>
    <Panel>{wsOwner ? <FieldRow autoComplete="off" onSubmit={async (e) => { e.preventDefault(); const r = await act(() => vaultApi.recover(code.trim()), t("vault:settings.recovered")); setCode(""); if (r) void L.reload() }}>
      <TextField size="sm" className="min-w-0 flex-1" inputClassName="font-mono" aria-label={t("vault:recovery.label")} type="password" autoComplete="off" spellCheck={false} value={code} onChange={(e) => setCode(e.target.value)} placeholder={t("vault:settings.recoverPlaceholder")} data-recover-code />
      <Button size="sm" variant={bad ? "default" : "outline"} type="submit" disabled={busy || !code.trim()} data-recover>{t("vault:settings.recover")}</Button>
    </FieldRow> : <div className="px-3 py-3 type-callout text-muted-foreground" data-vault-recover-owner-only>{t("vault:settings.ownerOnly")}</div>}</Panel>
  </Section>
  return (
    <div className="flex flex-col gap-8" data-vault-settings-pane>
      <AlertDialog open={!!rm} onOpenChange={(o) => !o && setRm(null)}><AlertDialogContent>
        <AlertDialogHeader><AlertDialogTitle>{t("vault:settings.deletePasskeyTitle", { name: rm?.name })}</AlertDialogTitle><AlertDialogDescription>{t("vault:settings.deletePasskeyBody")}</AlertDialogDescription></AlertDialogHeader>
        <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel><AlertDialogAction variant="destructive" onClick={async () => { if (rm && await act(() => vaultApi.deletePasskey(rm.id), t("vault:item.deleted"))) void L.reload() }}>{t("common:action.delete")}</AlertDialogAction></AlertDialogFooter>
      </AlertDialogContent></AlertDialog>
      <AlertDialog open={wsOwner && ask} onOpenChange={setAsk}><AlertDialogContent>
        <AlertDialogHeader><AlertDialogTitle>{t("vault:settings.rotateTitle")}</AlertDialogTitle><AlertDialogDescription>{t("vault:settings.rotateBody")}</AlertDialogDescription></AlertDialogHeader>
        <AlertDialogFooter><AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel><AlertDialogAction onClick={async () => { const r = await act(() => vaultApi.rotate()); if (r) setRotated(r.recovery_code) }} data-rotate-confirm>{t("vault:settings.rotate")}</AlertDialogAction></AlertDialogFooter>
      </AlertDialogContent></AlertDialog>
      {/* a master key its store cannot give is the one thing to fix here: said first, with the way to fix it under it */}
      {bad && <Notice tone="attention" role="alert" data-vault-key-problem>{keyStoreState(s)}</Notice>}
      {bad && recover}
      <Section label={t("vault:settings.localVerify")} note={t("vault:settings.passkeyNote")}>
        <Panel>
          {passkeys?.error ? <Notice role="alert" tone="destructive" action={<Button size="xs" variant="outline" onClick={() => void L.reload()}>{t("common:action.retry")}</Button>}>{passkeys.error}</Notice> : passkeys?.keys.length ? passkeys.keys.map((p) => <Row key={p.id} title={p.name} sub={p.last_used ? t("vault:settings.passkeySubUsed", { rp: p.rp_id, created: tm(p.created), used: tm(p.last_used) }) : t("vault:settings.passkeySub", { rp: p.rp_id, created: tm(p.created) })} data-passkey={p.name}>
            <Button variant="ghost" size="icon-xs" aria-label={t("vault:settings.deletePasskey", { name: p.name })} className="text-muted-foreground" onClick={() => setRm(p)}><TrashIcon /></Button></Row>)
            : <div className="px-3 py-3 type-callout text-muted-foreground">{t("vault:settings.noPasskeys")}</div>}
          <RegisterPasskey row onDone={() => void L.reload()} />
        </Panel>
      </Section>
      {/* where the key is, its version and the rotation: one row, not four that repeat the store's name */}
      <Section label={t("vault:settings.masterKey")} note={t("vault:settings.rotateRowSub")}><Panel>
        <Row title={s.keystore?.label ?? t("vault:settings.macKeychain")} sub={s.rotating ? t("vault:settings.rotating") : t("vault:settings.keySub", { v: s.kek_version })} data-keystore={s.keystore?.kind ?? "keychain"} data-keychain-state={s.keychain}>
          {wsOwner
            ? <Button size="sm" variant="outline" disabled={busy || s.rotating || bad} onClick={() => setAsk(true)} data-rotate>{t("vault:settings.rotate")}</Button>
            : <span className="type-footnote text-muted-foreground" data-vault-rotate-owner-only>{t("vault:settings.ownerOnly")}</span>}</Row>
      </Panel></Section>
      {!bad && recover}
    </div>
  )
}
