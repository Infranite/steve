/* Settings shell & navigation chrome (Phase 1 A2, compare-settings.png / mobile-settings-390-full.png).
 *
 * - SettingsSidebar replaces the main app Sidebar while viewing any `#/settings/*` route (never two sidebars).
 * - Tracks the last non-settings hash in memory so `‹ 返回` and `Esc` return to where the user came from.
 * - `Esc` does NOT leave Settings while typing in an editable control, editing inline forms, or while any
 *   dialog / alertdialog / sheet / dropdown / listbox / inline danger confirmation is open.
 * - SettingsFrame renders the centered 720px / 880px column with consistent title, subtitle, optional
 *   workspace-scope hint, optional top-right toolbar, and mobile `< 设置` breadcrumb. */
import { useEffect, useRef, useState, type ComponentPropsWithoutRef, type ReactNode } from "react"
import {
  ActivityIcon,
  BellIcon,
  BlocksIcon,
  ChevronLeftIcon,
  ClipboardCheckIcon,
  CpuIcon,
  DatabaseIcon,
  HardDriveIcon,
  HistoryIcon,
  HourglassIcon,
  InfoIcon,
  LayersIcon,
  LightbulbIcon,
  LinkIcon,
  MonitorSmartphoneIcon,
  NetworkIcon,
  PlugIcon,
  PuzzleIcon,
  ServerIcon,
  ShieldAlertIcon,
  ShieldCheckIcon,
  SlidersHorizontalIcon,
  SunMoonIcon,
  TagIcon,
  UserRoundIcon,
  VaultIcon,
  type LucideIcon,
} from "lucide-react"
import { cn } from "cn"
import { useT } from "@/i18n"
import { shouldShowUpdateIndicator } from "@/settings-access"
import { st, useShellSelector } from "@/store"
import { isEditableKeyboardTarget, keyboardTargetElement } from "@/lib/keyboard"
import { getSheet, go, textOf, useScrollMore } from "@/ui"
import {
  SETTINGS_BODY_GROUPS,
  SETTINGS_DEFAULT_CAT,
  SETTINGS_DEFAULT_WIDTH_PX,
  SETTINGS_WIDE_WIDTH_PX,
  settingsHref,
  visibleSettingsGroups,
  type SettingsCatId,
} from "@/settings-nav"
import { Breadcrumb } from "@/components/affect/breadcrumb-clean"
import { Button } from "@/components/ui/button"
import { Kbd } from "@/components/ui/kbd"
import {
  Sidebar as UISidebar,
  SidebarContent,
  SidebarFooter,
  SidebarGroup,
  SidebarGroupContent,
  SidebarGroupLabel,
  SidebarHeader,
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
} from "@/components/ui/sidebar"

export const SETTINGS_ICONS: Record<SettingsCatId, LucideIcon> = {
  profile: UserRoundIcon,
  general: SlidersHorizontalIcon,
  notify: BellIcon,
  look: SunMoonIcon,
  myconn: LinkIcon,
  mydevices: MonitorSmartphoneIcon,
  workspace: LayersIcon,
  permissions: ShieldCheckIcon,
  items: ClipboardCheckIcon,
  proposals: LightbulbIcon,
  tags: TagIcon,
  models: CpuIcon,
  connections: PlugIcon,
  caps: BlocksIcon,
  vault: VaultIcon,
  retention: HourglassIcon,
  audit: HistoryIcon,
  devices: NetworkIcon,
  health: ActivityIcon,
  plugins: PuzzleIcon,
  storage: DatabaseIcon,
  about: InfoIcon,
}

type T = ReturnType<typeof useT>

/** Localized title and summary for one Settings category (single lookup for sidebar, header, mobile list). */
export function settingsCategoryCopy(t: T, id: SettingsCatId): { label: string; sub: string; subPhone?: string } {
  switch (id) {
    case "profile": return { label: t("manage:settings.catProfile"), sub: t("manage:settings.catProfileSub") }
    case "general": return st.owner
      ? { label: t("manage:settings.catGeneral"), sub: t("manage:settings.catGeneralSub"), subPhone: t("manage:settings.catGeneralSubPhone") }
      : { label: t("manage:settings.catGeneral"), sub: t("manage:settings.catGeneralSubMember"), subPhone: t("manage:settings.catGeneralSubMemberPhone") }
    case "notify": return { label: t("manage:settings.catNotify"), sub: t("manage:settings.catNotifySub") }
    case "look": return { label: t("manage:settings.catLook"), sub: t("manage:settings.catLookSub") }
    case "myconn": return { label: t("manage:settings.catMyConn"), sub: t("manage:settings.catMyConnSub") }
    case "mydevices": return { label: t("core:settingsEntry.myDevices"), sub: t("core:settingsEntry.myDevicesSub") }
    case "workspace": return { label: t("manage:settings.catWorkspace"), sub: t("manage:settings.catWorkspaceSub") }
    case "permissions": return { label: t("manage:settings.catPermissions"), sub: t("manage:settings.catPermissionsSub") }
    case "items": return { label: t("manage:settings.catItems"), sub: t("manage:settings.catItemsSub") }
    case "proposals": return { label: t("manage:settings.catProposals"), sub: t("manage:settings.catProposalsSub") }
    case "tags": return { label: t("manage:settings.catTags"), sub: t("manage:settings.catTagsSub") }
    case "models": return { label: t("pages:models.cat.title"), sub: t("pages:models.cat.desc") }
    case "connections": return { label: t("manage:settings.catConnections"), sub: t("manage:settings.catConnectionsSub") }
    case "caps": return { label: t("core:nav.capabilities"), sub: t("manage:settings.catCapsSub") }
    case "vault": return { label: t("vault:settings.cat"), sub: t("vault:settings.catSub") }
    case "retention": return { label: t("manage:settings.catRetention"), sub: t("manage:settings.catRetentionSub") }
    case "audit": return { label: t("manage:audit.title"), sub: t("manage:audit.sub") }
    case "devices": return { label: t("core:settingsEntry.hubDevices"), sub: t("core:settingsEntry.hubDevicesSub") }
    case "health": return { label: t("core:settingsEntry.health"), sub: t("core:settingsEntry.healthSub") }
    case "plugins": return { label: t("manage:settings.catPlugins"), sub: t("manage:settings.catPluginsSub") }
    case "storage": return { label: t("manage:settings.catStorage"), sub: t("manage:settings.catStorageSub") }
    case "about": return { label: t("manage:settings.catAbout"), sub: t("manage:settings.catAboutSub") }
  }
}

/* ── Last non-settings route tracking ── */

let lastNonSettingsHash = "#/"

/** Remember the last non-settings route so `‹ 返回` and `Esc` return the user right where they left off. */
export function rememberNonSettingsHash(hash: string) {
  const clean = hash.startsWith("#") ? hash : `#${hash}`
  const root = clean.replace(/^#\/?/, "").split(/[/?]/)[0]
  if (root === "settings") return
  lastNonSettingsHash = clean || "#/"
}

export function getLastNonSettingsHash(): string {
  return lastNonSettingsHash || "#/"
}

export function leaveSettings() {
  go(getLastNonSettingsHash())
}

const OPEN_OVERLAY_SELECTOR = [
  '[role="dialog"]',
  '[role="alertdialog"]',
  '[role="menu"]',
  '[role="listbox"]',
  '[data-slot="dialog-content"]',
  '[data-slot="alert-dialog-content"]',
  '[data-slot="sheet-content"]',
  '[data-slot="dropdown-menu-content"]',
  '[data-slot="popover-content"]',
  '[data-state="open"][data-slot]',
  '[data-open][data-slot]',
  "[data-danger-open]",
  "[data-hub-editor]",
  "[data-fact-input]",
].join(", ")

/** True when pressing Escape should be consumed by an input/popover/dialog rather than leaving Settings. */
export function isEscapeBlockedInSettings(target: EventTarget | null): boolean {
  if (getSheet()) return true
  if (isEditableKeyboardTarget(target)) return true
  const el = keyboardTargetElement(target)
  if (el?.closest(OPEN_OVERLAY_SELECTOR)) return true
  if (typeof document !== "undefined" && document.querySelector(OPEN_OVERLAY_SELECTOR)) {
    return true
  }
  return false
}

/** Leaves Settings on `Esc` when focus is not inside an editable control or open overlay. */
export function useSettingsEscape(enabled: boolean) {
  useEffect(() => {
    if (!enabled) return
    const onKeyDown = (event: KeyboardEvent) => {
      if (
        event.key !== "Escape" ||
        event.defaultPrevented ||
        event.isComposing ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey ||
        event.shiftKey
      ) {
        return
      }
      if (isEscapeBlockedInSettings(event.target)) return
      event.preventDefault()
      leaveSettings()
    }
    window.addEventListener("keydown", onKeyDown)
    return () => window.removeEventListener("keydown", onKeyDown)
  }, [enabled])
}

/* ── Quiet scope badge/hint under settings rows (Appendix A / E icons) ── */

export type ScopeKind = "device" | "ws" | "user" | "hub" | "owner"

const SCOPE_ICON: Record<ScopeKind, LucideIcon> = {
  device: HardDriveIcon,
  ws: LayersIcon,
  user: UserRoundIcon,
  hub: ServerIcon,
  owner: ShieldCheckIcon,
}

export function ScopeHint({
  kind,
  children,
  className,
  ...rest
}: { kind: ScopeKind; children: ReactNode; className?: string } & Omit<ComponentPropsWithoutRef<"span">, "children">) {
  const Icon = SCOPE_ICON[kind]
  return (
    <span className={cn("inline-flex items-center gap-1 type-footnote text-tertiary", className)} data-scope-hint={kind} {...rest}>
      <Icon className="size-3 shrink-0" strokeWidth={1.6} aria-hidden />
      <span>{children}</span>
    </span>
  )
}

/* ── Desktop Settings Sidebar (replaces main Sidebar inside #/settings) ── */

const ROW =
  "h-[30px] gap-2 rounded-lg px-1.5! type-callout text-foreground/80 hover:text-foreground data-active:font-medium data-active:text-foreground data-active:[&>svg]:text-primary"
const KBD =
  "h-4.5 bg-transparent px-1 type-label text-tertiary shadow-[inset_0_0_0_1px_var(--border)]"

export function SettingsSidebar({ activeCat }: { activeCat: SettingsCatId | null }) {
  const t = useT()
  const hubAdmin = useShellSelector(() => st.owner)
  const update = useShellSelector(() => st.update)
  const groups = visibleSettingsGroups({ hubAdmin })
  const bodyGroups = groups.filter((g) => (SETTINGS_BODY_GROUPS as readonly string[]).includes(g.id))
  const aboutSpec = groups.find((g) => g.id === "end")?.items[0]
  const [nav, more] = useScrollMore<HTMLDivElement>("y")

  useSettingsEscape(true)

  useEffect(() => {
    const el = nav.current
    const on = el?.querySelector('[aria-current="page"]')
    if (!el || !on) return
    const b = el.getBoundingClientRect()
    const r = on.getBoundingClientRect()
    const fade = 32
    if (r.top < b.top + fade || r.bottom > b.bottom - fade) {
      el.scrollTop += r.top - b.top - (b.height - r.height) / 2
    }
  }, [activeCat, nav])

  return (
    <UISidebar
      collapsible="icon"
      className="border-r border-sidebar-border [&_[data-slot=sidebar-inner]]:backdrop-blur-2xl"
      data-settings-sidebar
    >
      <SidebarHeader className="px-2 pt-2.5 pb-1">
        <SidebarMenu>
          <SidebarMenuItem>
            <SidebarMenuButton
              onClick={leaveSettings}
              aria-keyshortcuts="Escape"
              className="h-8 gap-1.5 rounded-lg px-1.5! type-callout text-muted-foreground hover:text-foreground"
              data-settings-back
            >
              <ChevronLeftIcon className="size-4! shrink-0" strokeWidth={1.75} />
              <span className="flex-1 truncate">{t("common:action.back")}</span>
              <Kbd className={KBD}>Esc</Kbd>
            </SidebarMenuButton>
          </SidebarMenuItem>
        </SidebarMenu>
      </SidebarHeader>

      <SidebarContent
        ref={nav}
        className="gap-0 [scrollbar-width:thin]! data-[more~=end]:mask-b-from-[calc(100%-2rem)] data-[more~=start]:mask-t-from-[calc(100%-2rem)]"
        data-settings-nav
        data-more={more}
      >
        {bodyGroups.map((group, idx) => (
          <SidebarGroup
            key={group.id}
            data-settings-group={group.id}
            className={cn("px-2", idx === 0 ? "pt-1.5 pb-1" : "py-1")}
          >
            <SidebarGroupLabel className="h-6 px-1.5 type-footnote font-medium text-tertiary">
              {t(`manage:settings.group.${group.id as "mine" | "workspace" | "hub"}`)}
            </SidebarGroupLabel>
            <SidebarGroupContent>
              <SidebarMenu className="gap-px">
                {group.items.map((spec) => {
                  const Icon = SETTINGS_ICONS[spec.id]
                  const copy = settingsCategoryCopy(t, spec.id)
                  const on = activeCat === spec.id
                  return (
                    <SidebarMenuItem key={spec.id}>
                      <SidebarMenuButton
                        isActive={on}
                        render={
                          <a
                            href={settingsHref(spec.id)}
                            data-settings-cat={spec.id}
                            aria-current={on ? "page" : undefined}
                          />
                        }
                        className={ROW}
                      >
                        <Icon className="size-4! text-muted-foreground transition-colors" strokeWidth={1.75} />
                        <span className="truncate">{copy.label}</span>
                      </SidebarMenuButton>
                    </SidebarMenuItem>
                  )
                })}
              </SidebarMenu>
            </SidebarGroupContent>
          </SidebarGroup>
        ))}
      </SidebarContent>

      {aboutSpec && (
        <SidebarFooter className="border-t border-sidebar-border px-2 pt-1.5 pb-2" data-settings-group="end">
          <SidebarMenu className="gap-px">
            <SidebarMenuItem>
              <SidebarMenuButton
                isActive={activeCat === "about"}
                render={
                  <a
                    href={settingsHref("about")}
                    data-settings-cat="about"
                    aria-current={activeCat === "about" ? "page" : undefined}
                  />
                }
                className={ROW}
              >
                <InfoIcon className="size-4! text-muted-foreground transition-colors" strokeWidth={1.75} />
                <span className="flex min-w-0 flex-1 items-center gap-1.5">
                  <span className="truncate">{settingsCategoryCopy(t, "about").label}</span>
                  {shouldShowUpdateIndicator(update) && (
                    <span className="size-1.5 shrink-0 rounded-full bg-blue" aria-label={t("core:sidebar.updateDotAria")} data-settings-update-dot />
                  )}
                </span>
              </SidebarMenuButton>
            </SidebarMenuItem>
          </SidebarMenu>
        </SidebarFooter>
      )}
    </UISidebar>
  )
}

/* ── Centered Settings content column ── */

export function SettingsFrame({
  title,
  sub,
  wsScope,
  back,
  mobileBack = true,
  actions,
  toolbar,
  lead,
  wide = false,
  paneId,
  children,
}: {
  title: ReactNode
  sub?: ReactNode
  /** Workspace name when this personal setting is stored per workspace. */
  wsScope?: string | null
  /** Explicit breadcrumb shown on both desktop & mobile (for nested detail pages). */
  back?: [string, string]
  /** When `back` is absent, show `< 设置` breadcrumb on mobile viewports (`< md`). */
  mobileBack?: boolean
  actions?: ReactNode
  toolbar?: ReactNode
  lead?: ReactNode
  wide?: boolean
  paneId?: string
  children: ReactNode
}) {
  const t = useT()
  const [scrolled, setScrolled] = useState(false)
  const scrollRef = useRef<HTMLDivElement>(null)
  const contentMax = wide ? SETTINGS_WIDE_WIDTH_PX : SETTINGS_DEFAULT_WIDTH_PX
  const titleText = textOf(title)
  const mobileCrumb: [string, string] | undefined = !back && mobileBack ? ["#/settings", t("manage:settings.title")] : undefined
  const showDesktopBar = Boolean(back || actions || scrolled)

  return (
    <div className="flex h-full min-h-0 flex-col bg-background">
      <header
        className={cn(
          "relative z-10 flex h-12 shrink-0 items-center gap-2 px-3 transition-[border-color,background-color] duration-180 sm:px-5",
          scrolled ? "border-b bg-background/80 backdrop-blur-xl" : "border-b border-transparent",
          !showDesktopBar && "md:h-6",
        )}
        data-page-bar
      >
        {back ? (
          <Breadcrumb
            aria-label={t("core:sidebar.breadcrumb")}
            moreLabel={(count) => t("core:sidebar.crumbsMore", { count })}
            menuLabel={t("core:sidebar.crumbsMenu")}
            separator="chevron"
            currentLast={!!titleText}
            data-quiet={scrolled ? undefined : ""}
            className="steve-crumbs min-w-0 type-callout"
            items={[
              { label: back[1], href: back[0], icon: <ChevronLeftIcon className="size-4" />, data: { "data-back": "" } },
              ...(titleText ? [{ label: titleText }] : []),
            ]}
          />
        ) : mobileCrumb ? (
          <>
            <div className="min-w-0 md:hidden">
              <Breadcrumb
                aria-label={t("core:sidebar.breadcrumb")}
                moreLabel={(count) => t("core:sidebar.crumbsMore", { count })}
                menuLabel={t("core:sidebar.crumbsMenu")}
                separator="chevron"
                currentLast={!!titleText}
                data-quiet={scrolled ? undefined : ""}
                className="steve-crumbs min-w-0 type-callout"
                items={[
                  { label: mobileCrumb[1], href: mobileCrumb[0], icon: <ChevronLeftIcon className="size-4" />, data: { "data-back": "" } },
                  ...(titleText ? [{ label: titleText }] : []),
                ]}
              />
            </div>
            <span
              className={cn(
                "hidden min-w-0 truncate type-headline transition-opacity duration-180 md:inline",
                scrolled ? "opacity-100" : "opacity-0",
              )}
            >
              {title}
            </span>
          </>
        ) : (
          <span
            className={cn(
              "min-w-0 truncate type-headline transition-opacity duration-180",
              scrolled ? "opacity-100" : "opacity-0",
            )}
          >
            {title}
          </span>
        )}
        <span className="flex-1" />
        {actions && <div className="flex shrink-0 items-center gap-1.5">{actions}</div>}
      </header>

      <div
        ref={scrollRef}
        onScroll={(e) => setScrolled(e.currentTarget.scrollTop > 36)}
        className="min-h-0 flex-1 overflow-y-auto"
      >
        <div
          className="mx-auto w-full px-4 pb-24 sm:px-8 md:pb-16"
          style={{ maxWidth: contentMax + 64 }}
        >
          <div
            className="min-w-0 anim-in [&_[data-slot=item-description]]:line-clamp-none"
            data-settings-pane={paneId}
          >
            <div className="flex flex-wrap items-end gap-x-4 gap-y-3 pt-3 pb-7 md:pt-5">
              <div className={cn("min-w-[min(100%,18rem)] flex-1", lead != null && "flex items-start gap-3 sm:gap-4")}>
                {lead != null && <div className="shrink-0" data-page-lead>{lead}</div>}
                <div className="min-w-0 flex-1">
                  <h1 className="type-display text-foreground">{title}</h1>
                  {sub && <div className="mt-1.5 type-callout text-muted-foreground">{sub}</div>}
                  {wsScope && (
                    <div className="mt-1.5">
                      <ScopeHint kind="ws">{t("manage:settings.wsScopedNote", { ws: wsScope })}</ScopeHint>
                    </div>
                  )}
                </div>
              </div>
              {toolbar && <div className="flex flex-wrap items-center gap-2">{toolbar}</div>}
            </div>
            {children}
          </div>
        </div>
      </div>
    </div>
  )
}

/** Friendly non-blank notice when navigating to an unknown or Hub-admin-only settings category. */
export function SettingsFallback({
  kind,
  name,
  isDesktop,
}: {
  kind: "unknown" | "forbidden"
  name: string
  isDesktop: boolean
}) {
  const t = useT()
  const title = kind === "forbidden"
    ? t("manage:settings.forbiddenTitle")
    : t("manage:settings.unknownTitle", { cat: name })
  const body = kind === "forbidden"
    ? t("manage:settings.forbiddenSub", { cat: name })
    : t("manage:settings.unknownSub")
  const target = isDesktop ? settingsHref(SETTINGS_DEFAULT_CAT) : "#/settings"
  const cta = isDesktop ? t("manage:settings.goGeneral") : t("manage:settings.goAll")
  return (
    <SettingsFrame title={t("manage:settings.title")} paneId={kind === "forbidden" ? "forbidden" : "unknown"}>
      <div
        className="flex flex-col items-start gap-4 rounded-xl bg-card p-6 shadow-[var(--lift)]"
        role="status"
        data-settings-fallback={kind}
      >
        <div className="flex items-start gap-3">
          <span className="flex size-9 shrink-0 items-center justify-center rounded-lg bg-muted text-muted-foreground" aria-hidden>
            <ShieldAlertIcon className="size-4" strokeWidth={1.75} />
          </span>
          <div className="min-w-0 space-y-1">
            <h2 className="type-headline text-foreground">{title}</h2>
            <p className="type-callout text-muted-foreground">{body}</p>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button size="sm" variant="outline" onClick={() => go(target)} data-settings-fallback-action>
            {cta}
          </Button>
          {kind === "forbidden" && (
            <Button size="sm" variant="ghost" onClick={() => go(settingsHref("about"))}>
              {t("manage:settings.catAbout")}
            </Button>
          )}
        </div>
      </div>
    </SettingsFrame>
  )
}
