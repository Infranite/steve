/* Shared calendar color picker used in both the Calendar sidebar rail and the Connections calendar rows.
 * Backed by affectUI Popover; picks from the curated palette or resets back to the source calendar's color. */
import { useState } from "react"
import { CheckIcon, RotateCcwIcon } from "lucide-react"
import { cn } from "cn"
import { Button } from "@/components/ui/button"
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover"
import { useT } from "@/i18n"
import { CALENDAR_PALETTE } from "./model"

export function CalendarColorPicker({
  id,
  name,
  color,
  colorSet,
  disabled,
  triggerClassName,
  onPick,
}: {
  id: string
  name: string
  color: string
  colorSet: boolean
  disabled?: boolean
  triggerClassName?: string
  onPick: (hex: string | null) => void
}) {
  const t = useT()
  const [open, setOpen] = useState(false)
  const active = color.toLowerCase()
  return (
    <Popover open={open && !disabled} onOpenChange={(next) => { if (!disabled) setOpen(next) }}>
      <PopoverTrigger
        render={
          <button
            type="button"
            disabled={disabled}
            aria-label={t("calendar:rail.colorAria", { name })}
            title={t("calendar:rail.colorAria", { name })}
            data-cal-color-trigger={id}
            className={cn(
              "inline-flex size-5 shrink-0 items-center justify-center rounded-md text-muted-foreground outline-none transition-colors hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-40",
              triggerClassName,
            )}
          />
        }
      >
        <span className="size-2.5 rounded-full ring-1 ring-black/10 dark:ring-white/15" style={{ backgroundColor: color }} aria-hidden />
      </PopoverTrigger>
      <PopoverContent align="start" className="w-48 gap-2 rounded-xl p-2.5" data-cal-color-popover={id}>
        <div className="type-label text-muted-foreground">{t("calendar:rail.colorTitle")}</div>
        <div className="grid grid-cols-5 gap-1.5" role="group" aria-label={t("calendar:rail.colorTitle")}>
          {CALENDAR_PALETTE.map((hex) => {
            const selected = active === hex
            return (
              <button
                key={hex}
                type="button"
                aria-pressed={selected}
                aria-label={hex}
                data-cal-color-opt={hex}
                onClick={() => {
                  setOpen(false)
                  if (!selected || !colorSet) onPick(hex)
                }}
                style={{ backgroundColor: hex }}
                className={cn(
                  "flex size-7 items-center justify-center rounded-full text-white outline-none transition-transform hover:scale-110 focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2",
                  selected && "ring-2 ring-foreground/70 ring-offset-2 ring-offset-popover",
                )}
              >
                {selected && <CheckIcon className="size-3.5 stroke-[2.5]" aria-hidden />}
              </button>
            )
          })}
        </div>
        {colorSet && (
          <Button
            type="button"
            size="xs"
            variant="ghost"
            className="w-full justify-start gap-1.5 text-muted-foreground"
            data-cal-color-reset
            onClick={() => {
              setOpen(false)
              onPick(null)
            }}
          >
            <RotateCcwIcon className="size-3" />
            {t("calendar:rail.colorReset")}
          </Button>
        )}
      </PopoverContent>
    </Popover>
  )
}
