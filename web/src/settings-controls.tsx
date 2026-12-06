/* The controls of the settings pages: affectUI's Select and Switch (web/src/components/affect), wrapped once so every
 * pane passes Steve's options and keeps the test hooks (`data-select`, on the combobox itself) the rest of the app uses. Below 640px a select in a
 * settings row drops under its label (affectui-theme.css, `data-set-select`). */
import { Select } from "@/components/affect/select-clean"
import { Switch } from "@/components/affect/switch-clean"
import type { WorkspaceSettingKey } from "@/gen/settings-schema"
import { useT } from "@/i18n"
import { settingEditAccess } from "@/settings-access"
import { ScopeHint, type ScopeKind } from "@/settings-shell"
import { isWorkspaceOwner, setSetting } from "@/store"
import { Segmented } from "@/ui"
import { cn } from "cn"
import type { ReactNode } from "react"

/** a choice in a settings row; an option's `icon` (a harness's mark) shows before its name, in the list and the field. `wide` for a field that fills its column (a sheet), otherwise a fixed width so the
 *  selects down one card line up on their right edge */
export function SetSelect({ value, options, onChange, testId, label, placeholder, wide, disabled, title, className, data }: { value: string; options: [string, string][] | { v: string; l: string; icon?: ReactNode; disabled?: boolean; description?: string }[]; onChange: (v: string) => void; testId?: string; label?: string; placeholder?: string; wide?: boolean; disabled?: boolean; title?: string; className?: string; data?: Record<`data-${string}`, string | undefined> }) {
  const t = useT()
  const os = options.map((o) => (Array.isArray(o) ? { value: o[0], label: o[1] } : { value: o.v, label: o.l, icon: o.icon, disabled: o.disabled, description: o.description }))
  return (
    <div data-set-select={wide ? undefined : ""} title={title} {...data} className={cn("min-w-0", wide ? "w-full" : "w-40 max-w-full", className)}>
      <Select size={wide ? "md" : "sm"} value={value} options={os} placeholder={placeholder ?? t("common:picker.choose")} onChange={(v) => onChange(v)} aria-label={label} disabled={disabled} data-select={testId} />
    </div>
  )
}

/** Derives UI editability, lock tooltip, and scope hint kind/copy strictly from the Hub settings schema. */
export function useSettingAccess(settingKey: WorkspaceSettingKey) {
  const t = useT()
  const access = settingEditAccess(settingKey, { wsOwner: isWorkspaceOwner() })
  const disabled = !access.editable
  const hintKind: ScopeKind = access.scope === "member" ? "user" : disabled ? "owner" : "ws"
  const hintText = t(
    access.scope === "member"
      ? "manage:settings.scopeMemberWs"
      : disabled
        ? "manage:settings.scopeWsOwnerOnly"
        : "manage:settings.scopeWsShared",
  )
  return {
    ...access,
    disabled,
    title: disabled ? t("manage:settings.scopeWsOwnerOnly") : undefined,
    hintKind,
    hintText,
  }
}

/** Renders a setting description with schema-derived `<ScopeHint>` when per-member, owner-locked, or `alwaysShowHint`. */
export function SchemaSettingSub({
  settingKey,
  description,
  alwaysShowHint = false,
  editableHintText,
  lockedHintText,
  lockedDataAttr,
}: {
  settingKey: WorkspaceSettingKey
  description: ReactNode
  alwaysShowHint?: boolean
  editableHintText?: string
  lockedHintText?: string
  lockedDataAttr?: `data-${string}`
}) {
  const access = useSettingAccess(settingKey)
  const showHint = access.scope === "member" || access.disabled || alwaysShowHint
  if (!showHint) return <>{description}</>
  const hint = access.disabled ? (lockedHintText ?? access.hintText) : (editableHintText ?? access.hintText)
  const dataProps = access.disabled && lockedDataAttr ? { [lockedDataAttr]: "" } : {}
  return (
    <span className="flex flex-col gap-1">
      <span>{description}</span>
      <ScopeHint kind={access.hintKind} {...dataProps}>{hint}</ScopeHint>
    </span>
  )
}

/** Schema-gated select control for a workspace/member setting key: checks `settingEditAccess` on render and write. */
export function SchemaSettingSelect({
  settingKey,
  value,
  options,
  testId,
  label,
  wide,
  className,
}: {
  settingKey: WorkspaceSettingKey
  value: string
  options: [string, string][] | { v: string; l: string; icon?: ReactNode; disabled?: boolean; description?: string }[]
  testId?: string
  label?: string
  wide?: boolean
  className?: string
}) {
  const access = useSettingAccess(settingKey)
  return (
    <SetSelect
      testId={testId}
      label={label}
      value={value}
      options={options}
      wide={wide}
      disabled={access.disabled}
      title={access.title}
      className={className}
      data={{ "data-setting-key": settingKey, "data-setting-editable": String(access.editable) }}
      onChange={(v) => { if (access.editable) setSetting({ [settingKey]: v }) }}
    />
  )
}

/** Schema-gated segmented control for a workspace/member setting key: checks `settingEditAccess` on render and write. */
export function SchemaSettingSegmented<T extends string>({
  settingKey,
  value,
  options,
  size = "sm",
  label,
  className,
}: {
  settingKey: WorkspaceSettingKey
  value: T
  options: readonly (T | readonly [T, ReactNode, string?])[]
  size?: "default" | "sm"
  label?: string
  className?: string
}) {
  const access = useSettingAccess(settingKey)
  return (
    <div className="min-w-0 max-w-full" title={access.title} data-setting-key={settingKey} data-setting-editable={String(access.editable)}>
      <Segmented
        size={size}
        value={value}
        options={options}
        label={label}
        className={className}
        disabled={access.disabled}
        onChange={(v) => { if (access.editable) setSetting({ [settingKey]: v }) }}
      />
    </div>
  )
}

/** on or off, taking effect at once; the row around it carries the words, so the switch only needs a name */
export function SetSwitch({ checked, onChange, label, testId }: { checked: boolean; onChange: (v: boolean) => void; label: string; testId?: string }) {
  return <Switch checked={checked} onChange={(e) => onChange(e.currentTarget.checked)} aria-label={label} data-switch={testId} />
}

