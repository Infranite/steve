/** Shared keyboard-target helpers so global shortcuts never hijack editing inside form controls. */

export const EDITABLE_KEYBOARD_SELECTOR =
  'input, textarea, select, [contenteditable=""], [contenteditable="true"], [contenteditable="plaintext-only"], [role="textbox"]'

export function isEditableKeyboardTarget(target: EventTarget | null): boolean {
  if (!target || typeof Element === "undefined") return false
  const el =
    target instanceof Element
      ? target
      : target instanceof Node
        ? target.parentElement
        : null
  if (!el) return false
  if (el instanceof HTMLElement && el.isContentEditable) return true
  return el.closest(EDITABLE_KEYBOARD_SELECTOR) !== null
}
