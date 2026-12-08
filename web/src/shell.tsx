/* The app's frame (Phase 1 A1): a gray sidebar beside the edge-to-edge page, split by one hairline.
 * Its head is the combined Workspace + Hub menu with the collapse button (⌘B); under it is search (⌘K);
 * then four nav groups totaling 15 items (unlabelled Today matching the phone bottom tab bar, Work, Messages & people,
 * Bots & automation); at the bottom a standalone 设置 row (⌘,, hidden in the Mac app) and the Account menu holding
 * profile, publications, settings, inline 3-way theme switch, keyboard shortcuts, sign out, and the Web/Hub versions.
 * Folded to the icon rail, groups are separated by hairlines and numeric badges stay visible on their icons. */
import { useEffect, useState } from "react"
import { cn } from "cn"
import { api } from "@/api"
import { nativeBridge } from "@/hub"
import { isMacNativeApp } from "@/native-shell"
import { useT } from "@/i18n"
import { isChatRoute, MOBILE_TAB_KEYS, SIDEBAR_NAV, SIDEBAR_SCROLL_GROUPS, type SidebarNavKey } from "@/nav"
import { useItemRunCounts } from "@/running-pill"
import { currentWorkspaceRole, isWorkspaceOwnerRole, LOADED_WEB_VERSION, st, useDecisionBadgeCount, useShellSelector } from "@/store"
import { memberActor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"
import { useMe } from "@/mine"
import { useMinute, useTodos } from "@/todos/data"
import { dueCount } from "@/todos/model"
import { useNextMeetingAt } from "@/calendar/data"
import { closeSheet, getTheme, go, openSheet, setTheme, useScrollMore, type ThemePref } from "@/ui"
import { formatSidebarVersionLines, PRE_ONLINE_CHANNEL } from "@/updates"
import { PlaceMenu } from "@/workspace-switcher"
import { SegmentedControl } from "@/components/affect/segmented-control-clean"
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import {
  DropdownMenu, DropdownMenuContent, DropdownMenuGroup, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuShortcut, DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Kbd } from "@/components/ui/kbd"
import {
  Sidebar as UISidebar, SidebarContent, SidebarFooter, SidebarGroup, SidebarGroupContent, SidebarGroupLabel, SidebarHeader, SidebarMenu,
  SidebarMenuBadge, SidebarMenuButton, SidebarMenuItem, SidebarRail, SidebarSeparator, useSidebar,
} from "@/components/ui/sidebar"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import {
  BookOpenIcon, BotIcon, CalendarIcon, ChartNoAxesColumnIcon, ChevronsUpDownIcon, ContactRoundIcon, FolderIcon, InboxIcon,
  KeyboardIcon, LightbulbIcon, ListChecksIcon, LogOutIcon, MailIcon, MessageCircleIcon, MessagesSquareIcon, MonitorIcon, MoonIcon, NewspaperIcon,
  PanelLeftIcon, SearchIcon, SettingsIcon, SquareKanbanIcon, SquareTerminalIcon, SunIcon, SunMoonIcon, UploadIcon, UserRoundIcon, WorkflowIcon,
} from "lucide-react"

const NAV_ICON: Record<SidebarNavKey, typeof SearchIcon> = {
  chat: MessageCircleIcon,
  inbox: InboxIcon,
  items: SquareKanbanIcon,
  proposals: LightbulbIcon,
  calendar: CalendarIcon,
  todos: ListChecksIcon,
  projects: FolderIcon,
  knowledge: BookOpenIcon,
  feed: NewspaperIcon,
  channels: MessagesSquareIcon,
  mail: MailIcon,
  contacts: ContactRoundIcon,
  bots: BotIcon,
  sessions: SquareTerminalIcon,
  auto: WorkflowIcon,
  stats: ChartNoAxesColumnIcon,
}
const NAV = SIDEBAR_NAV.map((x) => ({ ...x, I: NAV_ICON[x.l] }))

/** a sidebar row: 30px, name in body colour, open one on a quiet fill with its icon in the accent colour */
const ROW = "h-[30px] gap-2 rounded-lg px-1.5! type-callout text-foreground/80 hover:text-foreground data-active:font-medium data-active:text-foreground data-active:[&>svg]:text-primary"
/** the quiet key hint at the end of a row (⌘K, ⌘,) */
const KBD = "h-4.5 bg-transparent px-1 type-label text-tertiary shadow-[inset_0_0_0_1px_var(--border)] group-data-[collapsible=icon]:hidden"
/** blue update dot so it never competes with 待我决定's orange */
const UPDATE_DOT = "size-1.5 shrink-0 rounded-full bg-blue"

/** folds the sidebar to its rail and back (⌘B does the same); in the rail it waits under Steve's mark until hovered */
function SidebarToggle({ className }: { className?: string }) {
  const t = useT(), { state, toggleSidebar } = useSidebar()
  const label = state === "collapsed" ? t("core:sidebar.expand") : t("core:sidebar.collapse")
  return (
    <Tooltip>
      <TooltipTrigger
        render={<button type="button" aria-label={label} aria-keyshortcuts="Meta+B" onClick={toggleSidebar} data-sidebar-toggle={state} />}
        className={cn("flex size-7 shrink-0 items-center justify-center rounded-lg text-muted-foreground transition-[color,background-color,opacity] duration-120 ease-(--ease-out) hover:bg-sidebar-accent hover:text-foreground", className)}
      >
        <PanelLeftIcon className="size-4" strokeWidth={1.75} />
      </TooltipTrigger>
      <TooltipContent side="right">{label} <Kbd>⌘B</Kbd></TooltipContent>
    </Tooltip>
  )
}

/** builds the role summary under the signed-in user's name in the Account menu (Appendix E naming) */
function accountRolesLine(t: ReturnType<typeof useT>, hubAdmin: boolean, wsRole: string, wsName?: string, email?: string | null): string {
  const roles: string[] = []
  if (hubAdmin) roles.push(t("core:sidebar.role.hubAdmin"))
  if (isWorkspaceOwnerRole(wsRole)) {
    roles.push(wsName ? t("core:sidebar.role.wsOwner", { ws: wsName }) : t("core:sidebar.role.owner"))
  } else if (wsRole === "member") {
    roles.push(wsName ? t("core:sidebar.role.wsMember", { ws: wsName }) : t("core:sidebar.role.member"))
  } else if (wsRole) {
    roles.push(wsRole)
  }
  return roles.length ? roles.join(" · ") : (email || "")
}

/** Keyboard shortcuts reference dialog opened from the Account menu (hides ⌘, inside the macOS native app). */
export function ShortcutsDialog() {
  const t = useT()
  const macApp = isMacNativeApp(nativeBridge())
  const rows: [string, string][] = [
    ["⌘K", t("core:sidebar.shortcuts.search")],
    ["⌘B", t("core:sidebar.shortcuts.sidebar")],
    ...(!macApp ? [["⌘,", t("core:sidebar.shortcuts.settings")] as [string, string]] : []),
    ["G S", t("core:sidebar.shortcuts.settingsChord")],
    ["Esc", t("core:sidebar.shortcuts.leaveSettings")],
    ["#", t("core:sidebar.shortcuts.itemRef")],
    ["@", t("core:sidebar.shortcuts.mention")],
    ["/", t("core:sidebar.shortcuts.slash")],
  ]
  return (
    <Dialog open onOpenChange={(o) => !o && closeSheet()}>
      <DialogContent className="gap-4 rounded-2xl sm:max-w-[420px]" data-shortcuts-dialog>
        <DialogHeader>
          <DialogTitle className="type-headline">{t("core:sidebar.shortcuts.title")}</DialogTitle>
          <DialogDescription className="type-callout">{t("core:sidebar.shortcuts.desc")}</DialogDescription>
        </DialogHeader>
        <dl className="divide-y divide-border/60 rounded-xl bg-muted/40 px-3">
          {rows.map(([keys, desc]) => (
            <div key={keys} className="flex items-center justify-between gap-4 py-2.5 type-callout" data-shortcut-row={keys}>
              <dt className="text-foreground/90">{desc}</dt>
              <dd className="shrink-0"><Kbd className="h-5 min-w-6 justify-center bg-card px-1.5 type-footnote text-foreground shadow-[var(--lift)]">{keys}</Kbd></dd>
            </div>
          ))}
        </dl>
      </DialogContent>
    </Dialog>
  )
}

/** The account menu at the bottom of the sidebar (menus-1512.png): profile, publications, settings, inline 3-way
 *  appearance switch, keyboard shortcuts, sign out, and the Web/Hub version block (with owner-only upgrade notice). */
function Account({ route, meOn, macApp }: { route: string; meOn: boolean; macApp: boolean }) {
  const t = useT(), me = useMe(), { state, isMobile } = useSidebar()
  const [open, setOpen] = useState(false)
  const themePref = useShellSelector(getTheme)
  const hubAdmin = useShellSelector(() => st.owner)
  const update = useShellSelector(() => st.update)
  const version = useShellSelector(() => st.version)
  const webVersion = useShellSelector(() => st.webVersion)
  const buildChannel = useShellSelector(() => st.buildChannel)
  const buildCommit = useShellSelector(() => st.buildCommit)
  const leave = (h: string) => { setOpen(false); go(h) }
  const name = me?.name || t("core:sidebar.account")
  const actor = me ? memberActor(me, true) : { kind: "person" as const, name: "" }
  /* the role in the workspace open now (a workspace switch does not reload the page), the instance role until it is known */
  const r = currentWorkspaceRole()
  const rolesLine = accountRolesLine(t, hubAdmin, r, st.workspace?.name, me?.email)
  const tooltip = rolesLine ? `${name} · ${rolesLine}` : `${name} · ${t("common:actor.kind.person")}`
  const on = meOn || route === "publications"
  const sidebarVersions = formatSidebarVersionLines(
    LOADED_WEB_VERSION,
    version,
    { channel: buildChannel, commit: buildCommit },
    {
      combined: (web, hub) => t("core:sidebar.versions", { web, hub }),
      frontend: (web) => t("core:sidebar.versionFrontend", { web }),
      backend: (hub) => t("core:sidebar.versionBackend", { hub }),
      unknown: t("core:sidebar.versionUnknown"),
      fetching: t("pages:version.fetching"),
    },
  )
  const hasHubUpdate = Boolean(update?.owner)
  const hasWebUpdate = Boolean(webVersion && webVersion !== LOADED_WEB_VERSION)
  return (
    <SidebarMenuItem className="min-w-0 flex-1">
      <DropdownMenu open={open} onOpenChange={setOpen}>
        <DropdownMenuTrigger
          render={
            <SidebarMenuButton
              isActive={on}
              tooltip={open ? undefined : tooltip}
              className={cn(ROW, "h-8 font-medium")}
              data-account={me ? r : ""}
            />
          }
        >
          <ActorAvatar actor={actor} size={20} tooltip={false} account />
          <span className="min-w-0 flex-1 truncate">{name}</span>
          <ChevronsUpDownIcon className="size-3.5! text-tertiary" />
        </DropdownMenuTrigger>
        <DropdownMenuContent
          side={state === "collapsed" && !isMobile ? "right" : "top"}
          align="start"
          sideOffset={6}
          className="w-64"
          data-account-menu
        >
          <DropdownMenuGroup>
            <div className="flex items-center gap-2.5 px-2.5 pt-1.5 pb-2">
              <ActorAvatar actor={actor} size={32} tooltip={false} />
              <span className="grid min-w-0">
                <span className="truncate type-callout font-medium text-foreground">{name}</span>
                {rolesLine && <span className="truncate type-footnote text-muted-foreground" data-account-roles>{rolesLine}</span>}
              </span>
            </div>
          </DropdownMenuGroup>
          <DropdownMenuSeparator />
          <DropdownMenuItem onClick={() => leave("#/settings/profile")} data-nav="settings/profile">
            <UserRoundIcon />{t("core:sidebar.profile")}
          </DropdownMenuItem>
          <DropdownMenuItem onClick={() => leave("#/publications")} data-nav="publications">
            <UploadIcon />{t("core:nav.publications")}
          </DropdownMenuItem>
          <DropdownMenuItem onClick={() => leave("#/settings")} data-nav="settings">
            <SettingsIcon />{t("core:nav.settings")}
            {!macApp && <DropdownMenuShortcut data-account-settings-kbd>⌘,</DropdownMenuShortcut>}
          </DropdownMenuItem>
          <div
            className="ui-dmc__item relative cursor-default gap-2.5 [&>svg]:size-[15px] [&>svg]:text-(--ui-dmc-icon)"
            data-account-theme
            onClick={(e) => e.stopPropagation()}
            onPointerDown={(e) => e.stopPropagation()}
          >
            <SunMoonIcon />
            <span className="flex-1">{t("core:sidebar.appearance")}</span>
            <SegmentedControl
              size="sm"
              variant="tray"
              kind="radio"
              aria-label={t("core:sidebar.appearance")}
              value={themePref}
              onChange={(v) => setTheme(v as ThemePref)}
              className="steve-seg -mr-1"
              options={[
                { value: "light", icon: <SunIcon className="size-3.5" />, ariaLabel: t("core:theme.light"), title: t("core:theme.light") },
                { value: "dark", icon: <MoonIcon className="size-3.5" />, ariaLabel: t("core:theme.dark"), title: t("core:theme.dark") },
                { value: "system", icon: <MonitorIcon className="size-3.5" />, ariaLabel: t("core:theme.system"), title: t("core:theme.system") },
              ]}
            />
          </div>
          <DropdownMenuItem onClick={() => { setOpen(false); openSheet("shortcuts") }} data-account-shortcuts>
            <KeyboardIcon />{t("core:sidebar.shortcuts.menu")}
          </DropdownMenuItem>
          <DropdownMenuItem
            data-account-sign-out=""
            onClick={async () => {
              setOpen(false)
              await api.logout().catch((e) => console.warn("logout failed", e))
              location.reload()
            }}
          >
            <LogOutIcon />{t("pages:access.signOut")}
          </DropdownMenuItem>
          <DropdownMenuSeparator />
          <DropdownMenuItem
            className="min-h-0 flex-col items-start gap-0.5 py-1.5"
            onClick={() => leave("#/settings/about")}
            data-account-versions
          >
            <span
              title={sidebarVersions.title}
              className={cn("w-full type-footnote tabular-nums text-muted-foreground", sidebarVersions.stacked ? "leading-snug" : "truncate")}
              data-sidebar-versions
              data-build-channel={sidebarVersions.stacked ? PRE_ONLINE_CHANNEL : undefined}
            >
              {sidebarVersions.stacked
                ? <><span className="block truncate">{sidebarVersions.frontend}</span><span className="block break-words">{sidebarVersions.backend}</span></>
                : sidebarVersions.text}
            </span>
            {hasHubUpdate && update && (
              <span className="flex items-center gap-1.5 type-footnote font-medium text-blue" data-sidebar-hub-update={update.version}>
                <span className={UPDATE_DOT} aria-hidden />
                <span className="steve-link">{t("core:sidebar.hubUpdate", { version: update.version })}</span>
              </span>
            )}
            {hasWebUpdate && (
              <span className="type-footnote font-medium text-blue steve-link" data-sidebar-web-update>
                {t("core:sidebar.webUpdate")}
              </span>
            )}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </SidebarMenuItem>
  )
}

export function Sidebar({ route: full }: { route: string }) {
  const t = useT()
  const route = full.split("?")[0] // #/knowledge?mem=… still highlights 知识
  useShellSelector(() => st.workspace)
  useShellSelector(() => st.workspaces)
  const update = useShellSelector(() => st.update)
  const macApp = isMacNativeApp(nativeBridge())
  const n = useDecisionBadgeCount()
  const { running: runningItems, waiting: waitingItems } = useItemRunCounts()
  const now = useMinute(), todos = useTodos().todos, next = useNextMeetingAt(now)
  const todoDue = todos ? dueCount(todos, now) : 0
  const meOn = route === "contacts" && location.hash.startsWith("#/contacts/me")
  const hasHubUpdate = Boolean(update?.owner)
  const [nav, more] = useScrollMore<HTMLDivElement>("y")
  /* the page you are on stays in view when the groups scroll */
  useEffect(() => {
    const el = nav.current, on = el?.querySelector('[aria-current="page"]')
    if (!el || !on) return
    const b = el.getBoundingClientRect(), r = on.getBoundingClientRect(), fade = 32
    if (r.top < b.top + fade || r.bottom > b.bottom - fade) el.scrollTop += r.top - b.top - (b.height - r.height) / 2
  }, [route])

  const badgeInfo = (h: string): { text: string; tone: "attention" | "quiet"; title: string; numeric: boolean } | null => {
    if (h === "inbox" && n > 0) {
      return { text: String(n), tone: "attention", title: t("core:sidebar.inboxCount", { count: n }), numeric: true }
    }
    if (h === "items" && runningItems > 0) {
      const title = waitingItems > 0
        ? t("core:sidebar.itemRunningWithWait", { count: runningItems, wait: waitingItems })
        : t("core:sidebar.itemRunning", { count: runningItems })
      return { text: String(runningItems), tone: "quiet", title, numeric: true }
    }
    if (h === "todos" && todoDue > 0) {
      return { text: String(todoDue), tone: "quiet", title: t("core:sidebar.todoCount", { count: todoDue }), numeric: true }
    }
    if (h === "calendar" && next) {
      return { text: next.at, tone: "quiet", title: t("core:sidebar.nextMeeting", { time: next.at, title: next.title ?? "" }), numeric: false }
    }
    return null
  }

  const item = (h: string, l: string, I: typeof SearchIcon, on: boolean) => {
    const b = badgeInfo(h)
    return (
      <SidebarMenuItem key={h}>
        <SidebarMenuButton
          isActive={on}
          tooltip={b ? `${l} · ${b.title}` : l}
          render={<a href={"#/" + h} data-nav={h || "chat"} aria-current={on ? "page" : undefined} />}
          className={ROW}
        >
          <I className="size-4! text-muted-foreground transition-colors" strokeWidth={1.75} />
          <span>{l}</span>
        </SidebarMenuButton>
        {b && b.tone === "attention" && (
          <SidebarMenuBadge
            title={b.title}
            className="h-4.5 min-w-4.5 rounded-full bg-attention px-1.5 type-label font-semibold tabular-nums text-white! peer-hover/menu-button:text-white! group-data-[collapsible=icon]:flex group-data-[collapsible=icon]:top-0! group-data-[collapsible=icon]:-right-0.5 group-data-[collapsible=icon]:h-4 group-data-[collapsible=icon]:min-w-4 group-data-[collapsible=icon]:px-1 group-data-[collapsible=icon]:ring-2 group-data-[collapsible=icon]:ring-sidebar"
            data-inbox-badge
            data-nav-badge={h}
          >
            {b.text}
          </SidebarMenuBadge>
        )}
        {b && b.tone === "quiet" && (
          <SidebarMenuBadge
            title={b.title}
            className={cn(
              "type-footnote tabular-nums text-muted-foreground",
              b.numeric && "group-data-[collapsible=icon]:flex group-data-[collapsible=icon]:top-0! group-data-[collapsible=icon]:-right-0.5 group-data-[collapsible=icon]:h-4 group-data-[collapsible=icon]:min-w-4 group-data-[collapsible=icon]:rounded-full group-data-[collapsible=icon]:bg-card group-data-[collapsible=icon]:px-1 group-data-[collapsible=icon]:type-label group-data-[collapsible=icon]:text-foreground/70 group-data-[collapsible=icon]:shadow-[var(--lift)]",
            )}
            data-nav-count={b.numeric ? h : undefined}
            data-nav-next={!b.numeric && h === "calendar" ? "" : undefined}
          >
            {b.text}
          </SidebarMenuBadge>
        )}
      </SidebarMenuItem>
    )
  }

  const settingsOn = route === "settings"
  const settingsLabel = t("core:nav.settings")
  return (
    <UISidebar collapsible="icon" className="border-r border-sidebar-border [&_[data-slot=sidebar-inner]]:backdrop-blur-2xl">
      <SidebarHeader className="gap-1 px-2 pt-2.5 pb-1">
        <div className="group/head relative flex min-h-8 items-center gap-1" data-sidebar-head>
          <SidebarMenu className="min-w-0 flex-1"><PlaceMenu /></SidebarMenu>
          <SidebarToggle className="group-data-[collapsible=icon]:absolute group-data-[collapsible=icon]:inset-0.5 group-data-[collapsible=icon]:size-7 group-data-[collapsible=icon]:bg-sidebar group-data-[collapsible=icon]:opacity-0 group-data-[collapsible=icon]:group-hover/head:opacity-100 group-data-[collapsible=icon]:focus-visible:opacity-100" />
        </div>
        <SidebarMenu>
          {/* search as App Shell's field: a lifted card with its shortcut; in the rail only its icon */}
          <SidebarMenuItem className="mt-1.5 group-data-[collapsible=icon]:mt-0">
            <SidebarMenuButton
              tooltip={t("core:sidebar.searchTip")}
              onClick={() => openSheet("command")}
              aria-keyshortcuts="Meta+K"
              className="h-[30px] gap-2 rounded-lg bg-card px-2! type-callout text-muted-foreground shadow-[var(--lift)] transition-[box-shadow,color] duration-120 hover:bg-card hover:text-foreground hover:shadow-[var(--lift-hover)] group-data-[collapsible=icon]:bg-transparent group-data-[collapsible=icon]:shadow-none group-data-[collapsible=icon]:hover:bg-sidebar-accent"
              data-open-command
            >
              <SearchIcon className="size-4! text-tertiary" strokeWidth={1.75} />
              <span className="flex-1">{t("core:sidebar.search")}</span>
              <Kbd className={KBD}>⌘K</Kbd>
            </SidebarMenuButton>
          </SidebarMenuItem>
        </SidebarMenu>
      </SidebarHeader>
      {/* a short window gives the groups less room than they need: they scroll between header and footer */}
      <SidebarContent
        ref={nav}
        className="gap-0 [scrollbar-width:thin]! data-[more~=end]:mask-b-from-[calc(100%-2rem)] data-[more~=start]:mask-t-from-[calc(100%-2rem)]"
        data-sidebar-nav
        data-more={more}
      >
        {SIDEBAR_SCROLL_GROUPS.map((group, n) => (
          <SidebarGroup key={group} data-nav-group={group} className={cn("px-2", n === 0 ? "pt-1 pb-0.5" : "py-0.5")}>
            {/* in the collapsed icon rail, group labels fold away; a hairline separates each group */}
            {n > 0 && <SidebarSeparator className="mx-1.5 my-1.5 hidden w-auto group-data-[collapsible=icon]:block" data-rail-sep={group} />}
            {group !== "today" && (
              <SidebarGroupLabel className="h-6 px-1.5 type-footnote font-medium text-tertiary group-data-[collapsible=icon]:hidden">
                {t(`core:navGroup.${group}`)}
              </SidebarGroupLabel>
            )}
            <SidebarGroupContent>
              <SidebarMenu className="gap-px">
                {NAV.filter((x) => x.group === group).map((x) => {
                  const active =
                    x.h === ""
                      ? isChatRoute(route)
                      : (route === x.h && !(x.h === "contacts" && meOn)) || (x.h === "contacts" && (route === "orgs" || route === "teams"))
                  return item(x.h, t(`core:nav.${x.l}`), x.I, active)
                })}
              </SidebarMenu>
            </SidebarGroupContent>
          </SidebarGroup>
        ))}
      </SidebarContent>
      {/* footer: standalone 设置 row (⌘, hidden in Mac app), then the Account menu */}
      <SidebarFooter className="gap-0.5 border-t border-sidebar-border px-2 pt-1.5 pb-2">
        <SidebarMenu className="gap-px" data-sidebar-footer-nav>
          <SidebarMenuItem>
            <SidebarMenuButton
              isActive={settingsOn}
              tooltip={macApp ? settingsLabel : t("core:sidebar.settingsTip")}
              aria-keyshortcuts={macApp ? undefined : "Meta+,"}
              render={<a href="#/settings" data-nav="settings" aria-current={settingsOn ? "page" : undefined} />}
              className={ROW}
            >
              <SettingsIcon className="size-4! text-muted-foreground transition-colors" strokeWidth={1.75} />
              <span className="flex min-w-0 flex-1 items-center gap-1.5">
                <span className="truncate">{settingsLabel}</span>
                {hasHubUpdate && <span className={UPDATE_DOT} aria-label={t("core:sidebar.updateDotAria")} data-sidebar-settings-dot />}
              </span>
              {!macApp && <Kbd className={KBD} data-settings-kbd>⌘,</Kbd>}
            </SidebarMenuButton>
            {hasHubUpdate && (
              <span
                className={cn(UPDATE_DOT, "pointer-events-none absolute top-1.5 right-1.5 hidden ring-2 ring-sidebar group-data-[collapsible=icon]:block")}
                aria-hidden
                data-rail-settings-dot
              />
            )}
          </SidebarMenuItem>
          <Account route={route} meOn={meOn} macApp={macApp} />
        </SidebarMenu>
      </SidebarFooter>
      <SidebarRail />
    </UISidebar>
  )
}

/** A newer Steve release the Hub found on its own: leads to Settings · 关于, where it is installed (owner only). */
export function HubUpdateNotice() {
  const t = useT()
  const update = useShellSelector(() => st.update)
  if (!update?.owner) return null
  return (
    <a href="#/settings/about" className="group flex items-center gap-2 rounded-lg px-1.5 py-1 type-footnote font-medium text-blue hover:bg-sidebar-accent group-data-[collapsible=icon]:hidden" data-sidebar-hub-update={update.version}>
      <span className={UPDATE_DOT} aria-hidden />
      <span className="steve-link">{t("core:sidebar.hubUpdate", { version: update.version })}</span>
    </a>
  )
}

/** a phone's tab bar: 对话, 待我决定 with its count, 事项, 日历, 我的待办. 我的 (every other place) is the avatar at the top left
 *  of a top-level page; while one of its places is open, no tab is marked */
export function MobileTabs({ route: full }: { route: string }) {
  const tr = useT()
  const route = full.split("?")[0]
  const n = useDecisionBadgeCount()
  const tabs = MOBILE_TAB_KEYS.map((k) => {
    const entry = SIDEBAR_NAV.find((x) => x.l === k)!
    return { h: entry.h, l: tr(`core:nav.${k}`), I: NAV_ICON[k], b: k === "inbox" ? n : 0 }
  })
  return (
    <nav aria-label={tr("core:sidebar.tabs")} className="fixed inset-x-0 bottom-0 z-40 flex h-15 border-t border-sidebar-border bg-sidebar/95 pb-[env(safe-area-inset-bottom)] backdrop-blur-2xl backdrop-saturate-180 md:hidden" data-mobile-tabs>
      {tabs.map((t) => {
        const on = t.h === "" ? isChatRoute(route) : route === t.h
        return (
          <a key={t.h} href={"#/" + t.h} data-tab={t.h || "chat"} aria-current={on ? "page" : undefined} className={cn("relative flex min-w-0 flex-1 flex-col items-center justify-center gap-0.5 px-0.5 type-label transition-[color,transform] duration-120 active:scale-95", on ? "text-primary" : "text-muted-foreground")}>
            <t.I className="size-5.5 shrink-0" strokeWidth={on ? 1.9 : 1.5} /><span className="max-w-full truncate">{t.l}</span>
            {t.b ? <span className="absolute left-1/2 top-1.5 ml-2 flex h-4 min-w-4 items-center justify-center rounded-full bg-attention px-1 type-label leading-none font-semibold tabular-nums text-white ring-2 ring-sidebar">{t.b}</span> : null}
          </a>
        )
      })}
    </nav>
  )
}
