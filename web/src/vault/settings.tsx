/* Vault security sections:
 * - PasskeysSection: local verification (Touch ID / passkeys) — sole home is 设置 · 我的 · 我的设备 (Appendix D).
 * - VaultMasterKeySections: master key status, rotation, and recovery code — rendered inside unified 设置 · 保险箱.
 * - VaultSettingsPane: kept as a wrapper around VaultMasterKeySections + cross-link to 我的设备. */
import { useState } from "react"
import { FingerprintIcon, LockKeyholeIcon, TrashIcon, VaultIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { TextField } from "@/components/ui/input"
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Chevron, Empty, FieldRow, Loading, Notice, Panel, Row, Section, Tile, go } from "@/ui"
import { ScopeHint } from "@/settings-shell"
import { isWorkspaceOwner, tm, useShellStore } from "@/store"
import { keyStoreState, vaultApi, type RVaultStatus } from "@/api/vault"
import { useBusy } from "@/accounts/load"
import { useHubQuery } from "@/data/use-hub-query"
import { RegisterPasskey } from "@/vault/reveal"
import { EnableVault, RecoveryCode } from "@/vault/index"
import { lazy } from "@/api/accounts"
import { t as tr, useT } from "@/i18n"

/** the settings category: [id, label, icon, description] */
export const VAULT_CAT: [string, string, any, string] = lazy<[string, string, any, string]>([
  () => "vault",
  () => tr("vault:settings.cat"),
  () => VaultIcon,
  () => tr("vault:settings.catSub"),
])

/** Local verification (Touch ID / passkeys), living exclusively in 设置 · 我的 · 我的设备 (Appendix D). */
export function PasskeysSection() {
  const t = useT()
  useShellStore()
  const wsOwner = isWorkspaceOwner()
  const L = useHubQuery(
    ["vault", "passkeys-section"],
    async () => {
      const status = await vaultApi.status()
      if (!status.initialized) return { status, keys: [] as Awaited<ReturnType<typeof vaultApi.passkeys>>, error: null as string | null }
      return vaultApi.passkeys().then(
        (keys) => ({ status, keys, error: null as string | null }),
        (e: Error) => ({ status, keys: [] as Awaited<ReturnType<typeof vaultApi.passkeys>>, error: e.message }),
      )
    },
    { events: ["vault_config"] },
  )
  const [, act] = useBusy()
  const [rm, setRm] = useState<{ id: string; name: string } | null>(null)

  const count = L.data?.status.initialized ? L.data.keys.length : null
  const label = count !== null ? `${t("vault:settings.localVerify")} · ${count}` : t("vault:settings.localVerify")

  return (
    <Section label={label} note={t("vault:settings.passkeyNote")} data-passkeys-section>
      <AlertDialog open={!!rm} onOpenChange={(o) => !o && setRm(null)}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("vault:settings.deletePasskeyTitle", { name: rm?.name })}</AlertDialogTitle>
            <AlertDialogDescription>{t("vault:settings.deletePasskeyBody")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={async () => {
                if (rm && (await act(() => vaultApi.deletePasskey(rm.id), t("vault:item.deleted")))) void L.reload()
              }}
            >
              {t("common:action.delete")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <Panel>
        {L.loading ? (
          <div className="px-4 py-4">
            <Loading />
          </div>
        ) : L.error ? (
          <Row
            icon={<Tile I={FingerprintIcon} />}
            title={t("vault:settings.notEnabled")}
            sub={L.error.message}
          >
            <Button size="xs" variant="outline" onClick={() => void L.reload()}>
              {t("common:action.retry")}
            </Button>
          </Row>
        ) : !L.data?.status.initialized ? (
          wsOwner ? (
            <Row
              icon={<Tile I={FingerprintIcon} />}
              title={t("vault:settings.notEnabled")}
              sub={t("vault:settings.notEnabledSub")}
              onClick={() => go("#/settings/vault")}
            >
              <span className="type-footnote text-muted-foreground">{t("vault:settings.goEnable")}</span>
              <Chevron />
            </Row>
          ) : (
            <Row
              icon={<Tile I={FingerprintIcon} />}
              title={t("vault:settings.notEnabled")}
              sub={t("vault:settings.notEnabledOwnerOnly")}
              data-vault-owner-only
            />
          )
        ) : (
          <>
            {L.data.error ? (
              <Notice
                role="alert"
                tone="destructive"
                action={
                  <Button size="xs" variant="outline" onClick={() => void L.reload()}>
                    {t("common:action.retry")}
                  </Button>
                }
              >
                {L.data.error}
              </Notice>
            ) : L.data.keys.length ? (
              L.data.keys.map((p) => (
                <Row
                  key={p.id}
                  icon={<Tile I={FingerprintIcon} />}
                  title={p.name}
                  sub={
                    p.last_used
                      ? t("vault:settings.passkeySubUsed", { rp: p.rp_id, created: tm(p.created), used: tm(p.last_used) })
                      : t("vault:settings.passkeySub", { rp: p.rp_id, created: tm(p.created) })
                  }
                  data-passkey={p.name}
                >
                  <Button
                    variant="ghost"
                    size="icon-xs"
                    aria-label={t("vault:settings.deletePasskey", { name: p.name })}
                    className="text-muted-foreground"
                    onClick={() => setRm(p)}
                  >
                    <TrashIcon />
                  </Button>
                </Row>
              ))
            ) : (
              <div className="px-3 py-3 type-callout text-muted-foreground">{t("vault:settings.noPasskeys")}</div>
            )}
            <RegisterPasskey row onDone={() => void L.reload()} />
          </>
        )}
      </Panel>
    </Section>
  )
}

/** Master key, key rotation and recovery code sections embedded in unified 设置 · 保险箱. */
export function VaultMasterKeySections({ status: s, onReload }: { status: RVaultStatus; onReload: () => void }) {
  const t = useT()
  useShellStore()
  const wsOwner = isWorkspaceOwner()
  const [busy, act] = useBusy()
  const [code, setCode] = useState("")
  const [rotated, setRotated] = useState<string | null>(null)
  const [ask, setAsk] = useState(false)

  if (rotated) {
    return (
      <RecoveryCode
        title={t("vault:recovery.newTitle")}
        code={rotated}
        onDone={() => {
          setRotated(null)
          onReload()
        }}
      />
    )
  }

  const bad = s.keychain !== "ok"
  const recover = (
    <Section label={t("vault:settings.recoverSection")} note={t("vault:settings.recoverNote")} data-vault-recover>
      <Panel>
        {wsOwner ? (
          <FieldRow
            autoComplete="off"
            onSubmit={async (e) => {
              e.preventDefault()
              const r = await act(() => vaultApi.recover(code.trim()), t("vault:settings.recovered"))
              setCode("")
              if (r) onReload()
            }}
          >
            <TextField
              size="sm"
              className="min-w-0 flex-1"
              inputClassName="font-mono"
              aria-label={t("vault:recovery.label")}
              type="password"
              autoComplete="off"
              spellCheck={false}
              value={code}
              onChange={(e) => setCode(e.target.value)}
              placeholder={t("vault:settings.recoverPlaceholder")}
              data-recover-code
            />
            <Button size="sm" variant={bad ? "default" : "outline"} type="submit" disabled={busy || !code.trim()} data-recover>
              {t("vault:settings.recover")}
            </Button>
          </FieldRow>
        ) : (
          <Row
            title={t("vault:settings.recover")}
            sub={<ScopeHint kind="owner">{t("vault:settings.ownerOnly")}</ScopeHint>}
            data-vault-recover-owner-only
          >
            <Button size="sm" variant="outline" disabled title={t("vault:settings.ownerOnly")} data-recover>
              {t("vault:settings.recover")}
            </Button>
          </Row>
        )}
      </Panel>
    </Section>
  )

  return (
    <div className="flex flex-col gap-8" data-vault-settings-pane>
      <AlertDialog open={wsOwner && ask} onOpenChange={setAsk}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("vault:settings.rotateTitle")}</AlertDialogTitle>
            <AlertDialogDescription>{t("vault:settings.rotateBody")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("common:action.cancel")}</AlertDialogCancel>
            <AlertDialogAction
              onClick={async () => {
                const r = await act(() => vaultApi.rotate())
                if (r) setRotated(r.recovery_code)
              }}
              data-rotate-confirm
            >
              {t("vault:settings.rotate")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      {bad && (
        <Notice tone="attention" role="alert" data-vault-key-problem>
          {keyStoreState(s)}
        </Notice>
      )}
      {bad && recover}

      <Section label={t("vault:settings.masterKey")} note={t("vault:settings.rotateRowSub")}>
        <Panel>
          <Row
            icon={<Tile I={LockKeyholeIcon} />}
            title={s.keystore?.label ?? t("vault:settings.macKeychain")}
            sub={
              <span className="flex flex-col gap-1">
                <span>{s.rotating ? t("vault:settings.rotating") : t("vault:settings.keySub", { v: s.kek_version })}</span>
                {!wsOwner && <ScopeHint kind="owner" data-vault-rotate-owner-only>{t("vault:settings.ownerOnly")}</ScopeHint>}
              </span>
            }
            data-keystore={s.keystore?.kind ?? "keychain"}
            data-keychain-state={s.keychain}
          >
            <Button
              size="sm"
              variant="outline"
              disabled={!wsOwner || busy || s.rotating || bad}
              onClick={wsOwner ? () => setAsk(true) : undefined}
              title={!wsOwner ? t("vault:settings.ownerOnly") : undefined}
              data-rotate
            >
              {t("vault:settings.rotate")}
            </Button>
          </Row>
        </Panel>
      </Section>
      {!bad && recover}
    </div>
  )
}

export function VaultSettingsPane() {
  const L = useHubQuery(["vault", "settings"], () => vaultApi.status(), { events: ["vault_config"] })
  if (L.loading) return <Loading />
  if (L.error || !L.data) return <Empty title={L.error?.message ?? ""} />
  if (!L.data.initialized) {
    return <EnableVault onDone={() => void L.reload()} />
  }
  return <VaultMasterKeySections status={L.data} onReload={() => void L.reload()} />
}
