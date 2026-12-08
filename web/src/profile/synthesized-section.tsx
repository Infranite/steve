/* Synthesized / owner-edited line section (`Who I am`, `How I communicate`, `Rules`) (#1208). */
import { useState } from "react"
import { CheckIcon, PinIcon, PlusIcon, Trash2Icon } from "lucide-react"
import type { ProfileLinePatch, ProfileLineSection, ProfileSynthesizedLine } from "@/api/profile"
import { Badge } from "@/components/affect/badge-clean"
import { TextArea } from "@/components/affect/text-area-clean"
import { Button } from "@/components/ui/button"
import { useT } from "@/i18n"
import { ProfileEvidencePopover } from "@/profile/evidence-popover"
import {
  classifyLineVisual,
  PROFILE_SYNTHESIZED_LINE_MAX_CHARS,
} from "@/profile/format"
import { Blank, Panel, Section } from "@/ui"
import { cn } from "cn"

export function SynthesizedProfileSection({
  section,
  label,
  note,
  lines,
  canEditMemory,
  busy,
  onCreateLine,
  onPatchLine,
  onDeleteLine,
  onApplyProposal,
  onDismissProposal,
  onRevertRevision,
}: {
  section: ProfileLineSection
  label: string
  note: string
  lines: ProfileSynthesizedLine[]
  canEditMemory: boolean
  busy: boolean
  onCreateLine: (section: ProfileLineSection, text: string) => Promise<boolean>
  onPatchLine: (entryId: string, body: ProfileLinePatch) => Promise<boolean>
  onDeleteLine: (entryId: string) => Promise<boolean>
  onApplyProposal: (revisionId: string) => Promise<boolean>
  onDismissProposal: (revisionId: string) => Promise<boolean>
  onRevertRevision: (revisionId: string) => Promise<void>
}) {
  const t = useT()
  const [editingId, setEditingId] = useState<string | null>(null)
  const [editDraft, setEditDraft] = useState("")
  const [adding, setAdding] = useState(false)
  const [addDraft, setAddDraft] = useState("")

  const startEdit = (line: ProfileSynthesizedLine) => {
    setEditingId(line.id)
    setEditDraft(line.text)
  }

  const saveEdit = async (line: ProfileSynthesizedLine) => {
    const clean = editDraft.trim()
    if (!clean || busy) return
    if (clean === line.text) {
      setEditingId(null)
      return
    }
    const ok = await onPatchLine(line.id, { text: clean })
    if (ok) setEditingId(null)
  }

  const saveNewLine = async () => {
    const clean = addDraft.trim()
    if (!clean || busy) return
    const ok = await onCreateLine(section, clean)
    if (ok) {
      setAddDraft("")
      setAdding(false)
    }
  }

  return (
    <Section label={label} note={note} data-profile-section={section}>
      <Panel>
        {lines.length === 0 ? (
          <Blank className="mx-2 my-1">{t("manage:profile.synthesisEmpty")}</Blank>
        ) : (
          lines.map((line) => {
            const cls = classifyLineVisual(line)
            const isEditing = editingId === line.id
            return (
              <div
                key={line.id}
                className={cn(
                  "flex flex-col gap-2 rounded-lg px-3 py-3",
                  cls.provisional && "bg-muted/30 opacity-80",
                )}
                data-profile-line={line.id}
                data-profile-line-class={cls.visualClass}
                data-profile-line-provisional={cls.provisional ? "true" : undefined}
              >
                {isEditing ? (
                  <div className="flex flex-col gap-2">
                    <TextArea
                      autoFocus
                      minRows={2}
                      maxRows={6}
                      maxLength={PROFILE_SYNTHESIZED_LINE_MAX_CHARS}
                      counter
                      disabled={busy}
                      aria-label={label}
                      value={editDraft}
                      onChange={(e) => setEditDraft(e.target.value)}
                      onSubmitShortcut={() => void saveEdit(line)}
                      data-profile-line-input={line.id}
                    />
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Button
                        type="button"
                        size="xs"
                        disabled={busy || !editDraft.trim()}
                        onClick={() => void saveEdit(line)}
                        data-profile-line-save={line.id}
                      >
                        {t("common:action.save")}
                      </Button>
                      <Button
                        type="button"
                        size="xs"
                        variant="ghost"
                        disabled={busy}
                        onClick={() => setEditingId(null)}
                      >
                        {t("common:action.cancel")}
                      </Button>
                    </div>
                  </div>
                ) : (
                  <>
                    <p
                      className={cn(
                        "whitespace-pre-wrap break-words type-body",
                        cls.provisional ? "text-muted-foreground" : "text-foreground",
                      )}
                      data-profile-line-text={line.id}
                    >
                      {line.text}
                    </p>
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <Badge size="sm" tone={cls.isOwnerControlled ? "success" : "purple"}>
                          {cls.visualClass === "owner_edited"
                            ? t("manage:profile.classOwnerEdited")
                            : cls.visualClass === "owner_written"
                              ? t("manage:profile.classOwnerWritten")
                              : t("manage:profile.classSynthesized")}
                        </Badge>
                        {cls.pinned && (
                          <Badge size="sm" tone="neutral" icon={<PinIcon className="size-3" />}>
                            {t("manage:profile.statusPinned")}
                          </Badge>
                        )}
                        {cls.provisional && (
                          <Badge size="sm" tone="warning">
                            {t("manage:profile.statusToConfirm")}
                          </Badge>
                        )}
                        <ProfileEvidencePopover
                          triggerId={`line:${line.id}`}
                          busy={busy}
                          source={{ kind: "synthesized", line, canEditMemory, onRevert: onRevertRevision }}
                        />
                      </div>
                      {canEditMemory && (
                        <div className="flex flex-wrap items-center gap-1">
                          {cls.provisional && (
                            <Button
                              type="button"
                              size="xs"
                              variant="secondary"
                              disabled={busy}
                              onClick={() => void onPatchLine(line.id, { confirm: true })}
                              data-profile-line-confirm={line.id}
                            >
                              <CheckIcon className="size-3" aria-hidden />
                              <span>{t("manage:profile.confirmLine")}</span>
                            </Button>
                          )}
                          <Button
                            type="button"
                            size="xs"
                            variant="ghost"
                            disabled={busy}
                            onClick={() => startEdit(line)}
                            data-profile-line-edit={line.id}
                          >
                            {t("common:action.edit")}
                          </Button>
                          <Button
                            type="button"
                            size="xs"
                            variant="ghost"
                            disabled={busy}
                            onClick={() => void onPatchLine(line.id, { pinned: !line.pinned })}
                            data-profile-line-pin={line.id}
                          >
                            {line.pinned ? t("manage:profile.unpinLine") : t("manage:profile.pinLine")}
                          </Button>
                          <Button
                            type="button"
                            size="xs"
                            variant="ghost"
                            className="text-muted-foreground hover:text-destructive"
                            disabled={busy}
                            onClick={() => void onDeleteLine(line.id)}
                            data-profile-line-delete={line.id}
                          >
                            <Trash2Icon className="size-3" aria-hidden />
                            <span>{t("common:action.delete")}</span>
                          </Button>
                        </div>
                      )}
                    </div>
                  </>
                )}

                {line.pending_proposals.map((rev) => (
                  <div
                    key={rev.id}
                    className="flex flex-col gap-2 rounded-lg bg-attention/10 px-3 py-2.5 type-callout"
                    data-profile-proposal={rev.id}
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <Badge size="sm" tone="warning">
                        {t("manage:profile.pendingProposalTitle")}
                      </Badge>
                      {rev.reason && (
                        <span className="type-footnote text-muted-foreground">
                          {t("manage:profile.pendingProposalReason", { reason: rev.reason })}
                        </span>
                      )}
                    </div>
                    {rev.after_block && (
                      <p className="whitespace-pre-wrap break-words text-foreground">{rev.after_block}</p>
                    )}
                    {canEditMemory && (
                      <div className="flex flex-wrap items-center gap-1.5">
                        <Button
                          type="button"
                          size="xs"
                          disabled={busy}
                          onClick={() => void onApplyProposal(rev.id)}
                          data-profile-proposal-apply={rev.id}
                        >
                          {t("manage:profile.applyProposal")}
                        </Button>
                        <Button
                          type="button"
                          size="xs"
                          variant="ghost"
                          disabled={busy}
                          onClick={() => void onDismissProposal(rev.id)}
                          data-profile-proposal-dismiss={rev.id}
                        >
                          {t("manage:profile.dismissProposal")}
                        </Button>
                      </div>
                    )}
                  </div>
                ))}
              </div>
            )
          })
        )}

        {!canEditMemory ? (
          <div className="px-3 py-2.5 type-footnote text-muted-foreground">
            {t("manage:profile.synthesisReadOnlyHint")}
          </div>
        ) : adding ? (
          <div className="flex flex-col gap-2 px-3 py-3" data-profile-line-add-form={section}>
            <TextArea
              autoFocus
              minRows={2}
              maxRows={5}
              maxLength={PROFILE_SYNTHESIZED_LINE_MAX_CHARS}
              counter
              disabled={busy}
              placeholder={t("manage:profile.linePlaceholder")}
              value={addDraft}
              onChange={(e) => setAddDraft(e.target.value)}
              onSubmitShortcut={() => void saveNewLine()}
              data-profile-line-add-input={section}
            />
            <div className="flex flex-wrap items-center gap-1.5">
              <Button
                type="button"
                size="xs"
                disabled={busy || !addDraft.trim()}
                onClick={() => void saveNewLine()}
                data-profile-line-add-save={section}
              >
                {t("common:action.save")}
              </Button>
              <Button
                type="button"
                size="xs"
                variant="ghost"
                disabled={busy}
                onClick={() => {
                  setAdding(false)
                  setAddDraft("")
                }}
              >
                {t("common:action.cancel")}
              </Button>
            </div>
          </div>
        ) : (
          <div className="px-2 py-2">
            <Button
              type="button"
              size="xs"
              variant="ghost"
              disabled={busy}
              onClick={() => setAdding(true)}
              data-profile-line-add={section}
            >
              <PlusIcon className="size-3.5" aria-hidden />
              <span>{t("manage:profile.addLine")}</span>
            </Button>
          </div>
        )}
      </Panel>
    </Section>
  )
}
