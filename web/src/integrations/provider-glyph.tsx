/* Provider platform glyph used across Integrations, Installation cards, and Installed/Store plugins. */
import {
  CalendarIcon,
  GitPullRequestIcon,
  HashIcon,
  MailIcon,
  MessagesSquareIcon,
  PlugIcon,
  WebhookIcon,
} from "lucide-react"

const ICON: Record<string, typeof PlugIcon> = {
  ext_ws: WebhookIcon,
  feishu: MessagesSquareIcon,
  lark: MessagesSquareIcon,
  github: GitPullRequestIcon,
  mail: MailIcon,
  slack: HashIcon,
  gcal: CalendarIcon,
  ics: CalendarIcon,
  cal_demo: CalendarIcon,
}

/** Platform glyph keyed by structured provider/platform id, falling back to `PlugIcon` when unknown. */
export const ProviderGlyph = ({ id, className }: { id: string; className?: string }) => {
  const I = ICON[id] ?? PlugIcon
  return (
    <I
      className={className ?? "size-4 text-muted-foreground"}
      strokeWidth={1.5}
      data-provider-glyph={id}
      aria-hidden
    />
  )
}
