/** Shared keyboard-target helpers so global shortcuts never hijack editing inside form controls. */

export const EDITABLE_KEYBOARD_SELECTOR =
  'input, textarea, select, [contenteditable=""], [contenteditable="true"], [contenteditable="plaintext-only"], [role="textbox"], [role="combobox"]'

export function keyboardTargetElement(target: EventTarget | null): Element | null {
  if (!target || typeof Element === "undefined") return null
  if (target instanceof Element) return target
  if (target instanceof Node) return target.parentElement
  return null
}

export function isEditableKeyboardTarget(target: EventTarget | null): boolean {
  const el = keyboardTargetElement(target)
  if (!el) return false
  if (el instanceof HTMLElement && el.isContentEditable) return true
  return el.closest(EDITABLE_KEYBOARD_SELECTOR) !== null
}
