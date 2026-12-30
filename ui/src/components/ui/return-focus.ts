import * as React from "react"

/** Focuses the open settings category's title: the place to go on from when the focused control goes away. */
export const focusSectionTitle = (options?: FocusOptions) =>
  document.querySelector<HTMLElement>('main [data-slot="section-title"]')?.focus(options)

/**
 * Returns focus to the element that had it when a dialog or sheet opened. Radix only returns focus to a `Trigger`,
 * and most dialogs here open from state, so without this focus falls to `<body>` on close. When that element is gone,
 * focus goes to the dropdown trigger it came from (a menu item unmounts with its menu), or else to the title of the
 * settings category: a quick save removes the save bar before its confirmation has closed. A call site's own handler
 * runs first and wins when it calls `preventDefault()`.
 */
export function useReturnFocus(
  onOpenAutoFocus?: (event: Event) => void,
  onCloseAutoFocus?: (event: Event) => void
) {
  const saved = React.useRef<HTMLElement[]>([])
  return {
    onOpenAutoFocus: (event: Event) => {
      saved.current = candidates(document.activeElement)
      onOpenAutoFocus?.(event)
    },
    onCloseAutoFocus: (event: Event) => {
      onCloseAutoFocus?.(event)
      const targets = saved.current
      saved.current = []
      if (event.defaultPrevented) return
      // Something took the focus while the dialog closed: the field a refused save names, or a page it linked to.
      if (document.activeElement && document.activeElement !== document.body) return event.preventDefault()
      for (const target of targets) {
        if (!target.isConnected) continue
        target.focus()
        // A hidden or inert element does not take focus; try the next one, then Radix's own trigger.
        if (document.activeElement === target) {
          event.preventDefault()
          return
        }
      }
      focusSectionTitle({ preventScroll: true })
    },
  }
}

function candidates(active: Element | null): HTMLElement[] {
  if (!(active instanceof HTMLElement) || active === document.body) return []
  const menu = active.closest('[role="menu"]')?.getAttribute("aria-labelledby")
  const trigger = menu ? document.getElementById(menu) : null
  return trigger ? [active, trigger] : [active]
}
