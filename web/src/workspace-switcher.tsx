/* Combined Workspace + Hub menu (menus-1512.png): shared by the desktop sidebar head and the mobile 我的 page.
 * Inside the macOS native app (bridge present + platform === "macos"), the Hub group is hidden because the Mac
 * toolbar owns Hub switching. Do NOT check `nativeHubChrome`: Mac apps without `shell.chrome.hub` still manage Hubs
 * in their own chrome (Phase 1 A1, Appendix G). */
import { cn } from "cn"
import { ArrowLeftRightIcon, CheckIcon, ChevronDownIcon, LayersIcon, PlusIcon, ServerIcon, SettingsIcon } from "lucide-react"
import { ActorAvatar } from "@/components/actor-avatar"
import { DropdownMenu, DropdownMenuContent, DropdownMenuGroup, DropdownMenuItem, DropdownMenuLabel, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { SidebarMenuButton, SidebarMenuItem, useSidebar } from "@/components/ui/sidebar"
import { currentHub, nativeBridge, type HubEntry } from "@/hub"
import { hostOf, hubErrorText, hubSub, useHubs } from "@/hub-ui"
import { useT } from "@/i18n"
import { isMacNativeApp } from "@/native-shell"
import { st, switchWorkspace, toast } from "@/store"
import { go, openSheet } from "@/ui"

/** Menu body with Workspace group above and Hub group below (hidden inside the macOS native app). */
export function PlaceMenuItems({ hubs, onSwitchHub, macApp }: { hubs: HubEntry[] | null; onSwitchHub: (h: HubEntry) => void; macApp: boolean }) {
  const w = st.workspace
  const t = useT()
  if (!w) return null
  return (
    <>
      {/* a label must sit inside a group: outside one, Base UI throws and blanks the page */}
      <DropdownMenuGroup data-place-ws-group>
        <DropdownMenuLabel className="type-label text-tertiary">{t("shell:space.label")}</DropdownMenuLabel>
        {st.workspaces.map((x) => (
          <DropdownMenuItem key={x.id} onClick={() => x.id !== w.id && void switchWorkspace(x.id)} data-ws-opt={x.name}>
            <LayersIcon className="size-4 text-muted-foreground" strokeWidth={1.5} />
            <span className="min-w-0 flex-1 truncate">{x.name}</span>
            {x.id === w.id && <CheckIcon className="size-4 text-blue" />}
          </DropdownMenuItem>
        ))}
        <DropdownMenuItem onClick={() => openSheet("newWorkspace")} data-new-ws><PlusIcon />{t("shell:space.new")}</DropdownMenuItem>
        <DropdownMenuItem onClick={() => go("#/settings/workspace")} data-ws-settings><SettingsIcon />{t("shell:space.manage")}</DropdownMenuItem>
      </DropdownMenuGroup>
      {!macApp && (
        <>
          <DropdownMenuSeparator />
          <DropdownMenuGroup data-place-hub-group>
            <DropdownMenuLabel className="type-label text-tertiary">Hub</DropdownMenuLabel>
            {(hubs ?? []).map((h) => (
              <DropdownMenuItem key={h.id} className="py-1.5" onClick={() => onSwitchHub(h)} data-hub-opt={h.address}>
                <ServerIcon className="size-4 text-muted-foreground" strokeWidth={1.5} />
                <span className="min-w-0 flex-1">
                  <span className="block truncate">{h.name}</span>
                  {hubSub(h) && <span className="block truncate type-footnote leading-4 text-tertiary">{hubSub(h)}</span>}
                </span>
                {h.current && <CheckIcon className="size-4 text-blue" />}
              </DropdownMenuItem>
            ))}
            <DropdownMenuItem onClick={() => openSheet("hubs")} data-hub-add><ArrowLeftRightIcon />{t("devices:switcher.hubs")}</DropdownMenuItem>
            <DropdownMenuItem onClick={() => openSheet("addDevice")} data-hub-add-device><PlusIcon />{t("devices:switcher.add")}</DropdownMenuItem>
          </DropdownMenuGroup>
        </>
      )}
    </>
  )
}

/** Shared Hub state for the desktop PlaceMenu and mobile 我的 switcher row. */
export function usePlaceHub() {
  const { dir, hubs } = useHubs()
  const macApp = isMacNativeApp(nativeBridge())
  const cur = hubs?.find((h) => h.current)
  const hubName = cur?.name ?? (dir.native ? "Hub" : hostOf(currentHub()))
  const manyHubs = !macApp && (hubs?.length ?? 0) > 1
  const switchHub = (h: HubEntry) => {
    if (!h.current) dir.switchTo(h).catch((e) => toast(hubErrorText(e)))
  }
  return { hubs, cur, hubName, manyHubs, macApp, switchHub }
}

/** Top-left combined Workspace + Hub switcher in the desktop sidebar header. */
export function PlaceMenu() {
  const w = st.workspace
  const t = useT()
  const { state, isMobile } = useSidebar()
  const { hubs, hubName, manyHubs, macApp, switchHub } = usePlaceHub()
  if (!w) return null
  const tooltip = !macApp && hubName
    ? `${t("shell:space.tooltip", { name: w.name })} · ${hubName}`
    : t("shell:space.tooltip", { name: w.name })
  return (
    <SidebarMenuItem>
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <SidebarMenuButton
              tooltip={tooltip}
              className={cn("gap-2 rounded-lg px-1! group-data-[collapsible=icon]:h-8 group-data-[collapsible=icon]:p-1!", manyHubs ? "h-10" : "h-8")}
              data-ws-switch
              data-place-switch
            />
          }
        >
          <ActorAvatar
            actorId="steve"
            size={22}
            tooltip={false}
            className="size-5.5! shrink-0 transition-opacity duration-120 group-data-[collapsible=icon]:group-hover/head:opacity-0 group-data-[collapsible=icon]:group-focus-within/head:opacity-0"
          />
          <span className="grid min-w-0 flex-1 text-left">
            <span className="truncate type-headline">{w.name}</span>
            {manyHubs && <span className="-mt-px truncate type-footnote text-muted-foreground" data-place-hub>{hubName}</span>}
          </span>
          <ChevronDownIcon className="size-3.5! text-tertiary" />
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align="start"
          side={state === "collapsed" && !isMobile ? "right" : "bottom"}
          className="min-w-64"
          data-place-menu
        >
          <PlaceMenuItems hubs={hubs} onSwitchHub={switchHub} macApp={macApp} />
        </DropdownMenuContent>
      </DropdownMenu>
    </SidebarMenuItem>
  )
}
