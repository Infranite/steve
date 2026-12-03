/* Shared Hub-managed plugin dialogs:
 * - CompanionConfigDialog: owner-only setup/reconfiguration of a shared bundled companion daemon
 *   (PUT /api/plugins/installed/{store}/{plugin}/companion), used from both Settings -> Plugins
 *   and Connections (#/integrations).
 * - PluginConnectDialog: account/connection creation for an installed Hub-managed provider plugin
 *   (POST /api/plugins/installed/{store}/{plugin}/connect), used strictly from Connections
 *   (#/integrations) so Settings -> Plugins stays focused on software lifecycle. */
import { useEffect, useState } from "react"
import { CpuIcon, LockIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { SegmentedControl, type SegmentOption } from "@/components/affect/segmented-control-clean"
import { go, Notice } from "@/ui"
import { Unauthenticated } from "@/api"
import { pluginsApi, type PluginConfigField, type PluginText } from "@/api/plugins"
import { vaultApi } from "@/api/vault"
import { report } from "@/accounts/load"
import { toast } from "@/store"
import { lang, useT } from "@/i18n"
import {
  arePluginFieldsSatisfied,
  defaultPluginIdentity,
  isSharedCompanionUnconfigured,
  perInstanceCompanionFields,
  pluginConnectFields,
  resolvePluginText,
  serializePluginConfig,
  type PluginEntry,
} from "@/plugins-model"

const say = (text: PluginText | null | undefined) => resolvePluginText(text, lang())

function PluginFieldList({
  fields,
  values,
  onChange,
  disabled,
  idPrefix,
  dataAttr,
}: {
  fields: readonly PluginConfigField[]
  values: Record<string, string>
  onChange: (next: Record<string, string>) => void
  disabled: boolean
  idPrefix: string
  dataAttr: "data-companion-field" | "data-plugin-field" | "data-plugin-companion-field"
}) {
  const t = useT()
  return (
    <FieldGroup className="gap-4">
      {fields.map((f) => {
        const inputData = { [dataAttr]: f.key }
        return (
          <Field key={f.key}>
            <FieldLabel htmlFor={idPrefix + f.key}>
              {say(f.label) || f.key}
              {f.secret && (
                <LockIcon
                  className="ml-1 inline size-3 text-muted-foreground"
                  aria-label={t("accounts:connect.secret")}
                />
              )}
              {!f.required && (
                <span className="ml-1 font-normal text-muted-foreground">{t("accounts:connect.optional")}</span>
              )}
            </FieldLabel>
            <Input
              id={idPrefix + f.key}
              className="font-mono"
              type={f.secret ? "password" : "text"}
              autoComplete="off"
              spellCheck={false}
              required={f.required}
              disabled={disabled}
              value={values[f.key] ?? ""}
              onChange={(ev) => onChange({ ...values, [f.key]: ev.target.value })}
              {...inputData}
            />
            {f.hint && <FieldDescription>{say(f.hint)}</FieldDescription>}
          </Field>
        )
      })}
    </FieldGroup>
  )
}

export function CompanionConfigDialog({
  entry,
  onClose,
  onDone,
}: {
  entry: PluginEntry
  onClose: () => void
  onDone: () => Promise<void>
}) {
  const t = useT()
  const { store: s, plugin: p } = entry
  const comp = p.installed?.companion
  const fields = comp?.config ?? []
  const [vals, setVals] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")
  const [noVault, setNoVault] = useState(false)

  useEffect(() => {
    let active = true
    vaultApi.status().then(
      (x) => {
        if (active) setNoVault(!x.initialized)
      },
      () => {},
    )
    return () => {
      active = false
    }
  }, [])

  if (!comp) return null
  const name = say(p.name) || p.id
  const title = t(comp.configured ? "pages:plugins.companionConfigTitle" : "pages:plugins.companionEnableTitle", {
    name,
  })
  const filled = arePluginFieldsSatisfied(fields, vals)

  const submit = async () => {
    setBusy(true)
    setErr("")
    const config = serializePluginConfig(fields, vals)
    try {
      await pluginsApi.configureCompanion(s.id, p.id, config)
      setVals({})
      toast(t(comp.configured ? "pages:plugins.companionConfigured" : "pages:plugins.companionEnabled", { name }))
      await onDone()
    } catch (e) {
      if (e instanceof Unauthenticated) report(e)
      else setErr((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  if (noVault) {
    return (
      <Dialog open onOpenChange={(o) => !o && onClose()}>
        <DialogContent className="sm:max-w-[440px]" data-plugin-companion-dialog="no-vault">
          <DialogHeader>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription>{t("accounts:connect.noVault")}</DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={onClose}>
              {t("common:action.cancel")}
            </Button>
            <Button
              onClick={() => {
                onClose()
                go("#/vault")
              }}
              data-go-enable-vault
            >
              {t("accounts:connect.enableVault")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    )
  }

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="sm:max-w-[480px]" data-plugin-companion-dialog={comp.id}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{t("pages:plugins.companionConfigSub", { id: comp.id })}</DialogDescription>
        </DialogHeader>
        <form
          className="contents"
          autoComplete="off"
          onSubmit={(ev) => {
            ev.preventDefault()
            if (!busy && filled) void submit()
          }}
        >
          {fields.length > 0 ? (
            <PluginFieldList
              fields={fields}
              values={vals}
              onChange={setVals}
              disabled={busy}
              idPrefix="cf-"
              dataAttr="data-companion-field"
            />
          ) : (
            <p
              className="rounded-lg bg-muted/50 px-3.5 py-2.5 type-callout text-muted-foreground"
              data-companion-no-fields
            >
              {t("pages:plugins.companionDialogNoFields")}
            </p>
          )}
          <button type="submit" hidden />
        </form>
        {busy && <p className="type-footnote text-muted-foreground">{t("pages:plugins.companionStarting")}</p>}
        {err && (
          <pre
            className="max-h-56 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-mono type-footnote text-destructive"
            role="alert"
            data-plugin-companion-error
          >
            {err}
          </pre>
        )}
        <DialogFooter>
          <Button variant="outline" disabled={busy} onClick={onClose}>
            {t("common:action.cancel")}
          </Button>
          <Button disabled={busy || !filled} onClick={() => void submit()} data-plugin-companion-save>
            {busy && <Spinner />}
            {t(comp.configured ? "pages:plugins.companionSaveAndStart" : "pages:plugins.companionEnableAndStart")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function PluginConnectDialog({
  entry,
  owner,
  onClose,
  onConfigureCompanion,
  onConnected,
}: {
  entry: PluginEntry
  owner: boolean
  onClose: () => void
  onConfigureCompanion: () => void
  onConnected: (connectionId: string) => Promise<void>
}) {
  const t = useT()
  const { store: s, plugin: p } = entry
  const comp = p.installed?.companion ?? null
  const needsCompanion = isSharedCompanionUnconfigured(p)
  const fields = pluginConnectFields(p)
  const compFields = perInstanceCompanionFields(p)
  const identities = p.identities ?? []
  const [identity, setIdentity] = useState<"self" | "bot" | undefined>(() => defaultPluginIdentity(p))
  const [vals, setVals] = useState<Record<string, string>>({})
  const [compVals, setCompVals] = useState<Record<string, string>>({})
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState("")
  const [noVault, setNoVault] = useState(false)

  useEffect(() => {
    if (needsCompanion) return
    let active = true
    vaultApi.status().then(
      (x) => {
        if (active) setNoVault(!x.initialized)
      },
      () => {},
    )
    return () => {
      active = false
    }
  }, [needsCompanion])

  const name = say(p.name) || p.id
  const title = t("integrations:plugins.connectTitle", { name })

  if (needsCompanion) {
    return (
      <Dialog open onOpenChange={(o) => !o && onClose()}>
        <DialogContent className="sm:max-w-[460px]" data-plugin-connect-dialog="companion-required">
          <DialogHeader>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription>
              {t(
                owner ? "integrations:plugins.companionRequiredOwner" : "integrations:plugins.companionRequiredOther",
                { name, id: comp?.id ?? "" },
              )}
            </DialogDescription>
          </DialogHeader>
          <DialogFooter className="gap-2">
            <Button variant="outline" onClick={onClose}>
              {t("common:action.cancel")}
            </Button>
            {owner && (
              <>
                <Button
                  variant="ghost"
                  onClick={() => {
                    onClose()
                    go("#/settings/plugins")
                  }}
                >
                  {t("integrations:plugins.openPluginSettings")}
                </Button>
                <Button onClick={onConfigureCompanion} data-plugin-connect-enable-companion>
                  {t("integrations:plugins.enableSharedCompanion")}
                </Button>
              </>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>
    )
  }

  if (noVault) {
    return (
      <Dialog open onOpenChange={(o) => !o && onClose()}>
        <DialogContent className="sm:max-w-[440px]" data-plugin-connect-dialog="no-vault">
          <DialogHeader>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription>{t("accounts:connect.noVault")}</DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="outline" onClick={onClose}>
              {t("common:action.cancel")}
            </Button>
            <Button
              onClick={() => {
                onClose()
                go("#/vault")
              }}
              data-go-enable-vault
            >
              {t("accounts:connect.enableVault")}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    )
  }

  const filled = arePluginFieldsSatisfied(fields, vals) && arePluginFieldsSatisfied(compFields, compVals)
  const hasOptionalFields = fields.some((f) => !f.required)
  const sharedCompanionUnhealthy =
    comp?.scope === "shared" &&
    comp.configured &&
    (comp.status?.state === "waiting" || comp.status?.state === "stopped")

  const identityOptions: SegmentOption<"self" | "bot">[] = identities.map((id) => ({
    value: id,
    label: t(id === "self" ? "pages:plugins.identitySelf" : "pages:plugins.identityBot"),
    data: { "data-plugin-identity-opt": id },
  }))

  const submit = async () => {
    setBusy(true)
    setErr("")
    const config = serializePluginConfig(fields, vals)
    const companionConfig = compFields.length > 0 ? serializePluginConfig(compFields, compVals) : undefined
    try {
      const res = await pluginsApi.connect(s.id, p.id, config, identity, companionConfig)
      setVals({})
      setCompVals({})
      toast(t("integrations:plugins.connected", { name }))
      await onConnected(res.connection)
    } catch (e) {
      if (e instanceof Unauthenticated) report(e)
      else setErr((e as Error).message)
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(o) => !o && !busy && onClose()}>
      <DialogContent className="sm:max-w-[480px]" data-plugin-connect-dialog={p.id}>
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{t("integrations:plugins.connectDesc", { name })}</DialogDescription>
        </DialogHeader>

        {sharedCompanionUnhealthy && comp && (
          <Notice
            tone="attention"
            data-plugin-connect-companion-warn
            action={
              owner ? (
                <Button size="xs" variant="ghost" onClick={onConfigureCompanion}>
                  {t("pages:plugins.reconfigure")}
                </Button>
              ) : undefined
            }
          >
            {t("integrations:plugins.companionNotRunning", { id: comp.id })}
          </Notice>
        )}

        {comp?.scope === "shared" && comp.configured && !sharedCompanionUnhealthy && (
          <div
            className="flex flex-wrap items-center gap-1.5 rounded-lg bg-muted/40 px-3 py-2 type-footnote text-muted-foreground"
            data-plugin-connect-companion-ready
          >
            <CpuIcon className="size-3.5 shrink-0" aria-hidden />
            <span>{t("integrations:plugins.companionReadyNote", { id: comp.id })}</span>
            {comp.endpoint && <span className="break-all font-mono text-tertiary">{comp.endpoint}</span>}
          </div>
        )}

        <form
          className="contents"
          autoComplete="off"
          onSubmit={(ev) => {
            ev.preventDefault()
            if (!busy && filled) void submit()
          }}
        >
          <div className="flex flex-col gap-4">
            {identities.length > 1 && identity && (
              <Field>
                <FieldLabel>{t("integrations:plugins.identityLabel")}</FieldLabel>
                <SegmentedControl
                  variant="tray"
                  size="sm"
                  value={identity}
                  onChange={setIdentity}
                  options={identityOptions}
                  aria-label={t("integrations:plugins.identityLabel")}
                  data={{ "data-plugin-connect-identity": "" }}
                />
              </Field>
            )}

            {fields.length > 0 && (
              <PluginFieldList
                fields={fields}
                values={vals}
                onChange={setVals}
                disabled={busy}
                idPrefix="pf-"
                dataAttr="data-plugin-field"
              />
            )}

            {hasOptionalFields && (
              <p className="type-footnote text-muted-foreground" data-plugin-optional-hint>
                {t("integrations:plugins.optionalFieldsNote")}
              </p>
            )}

            {compFields.length > 0 && (
              <div className="flex flex-col gap-3 border-t border-border/60 pt-3">
                <p className="type-footnote font-medium text-muted-foreground">
                  {t("integrations:plugins.perInstanceCompanionFields", { id: comp?.id ?? "" })}
                </p>
                <PluginFieldList
                  fields={compFields}
                  values={compVals}
                  onChange={setCompVals}
                  disabled={busy}
                  idPrefix="pcf-"
                  dataAttr="data-plugin-companion-field"
                />
              </div>
            )}

            {fields.length === 0 && compFields.length === 0 && (
              <p
                className="rounded-lg bg-muted/50 px-3.5 py-2.5 type-callout text-muted-foreground"
                data-plugin-connect-no-fields
              >
                {t("integrations:plugins.noFieldsNote")}
              </p>
            )}
          </div>
          <button type="submit" hidden />
        </form>

        {busy && <p className="type-footnote text-muted-foreground">{t("integrations:plugins.connecting")}</p>}
        {err && (
          <pre
            className="max-h-56 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-destructive/10 px-3 py-2 font-mono type-footnote text-destructive"
            role="alert"
            data-plugin-connect-error
          >
            {err}
          </pre>
        )}

        <DialogFooter>
          <Button variant="outline" disabled={busy} onClick={onClose}>
            {t("common:action.cancel")}
          </Button>
          <Button disabled={busy || !filled} onClick={() => void submit()} data-plugin-connect-submit>
            {busy && <Spinner />}
            {t("integrations:plugins.connectAction")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
