import * as React from "react"

/**
 * Returns focus to the element that had it when a dialog or sheet opened. Radix only returns focus to a `Trigger`,
 * and most dialogs here open from state, so without this focus falls to `<body>` on close. When that element is gone,
 * focus goes to the dropdown trigger it came from (a menu item unmounts with its menu). A call site's own handler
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
      for (const target of targets) {
        if (!target.isConnected) continue
        target.focus()
        // A hidden or inert element does not take focus; try the next one, then Radix's own trigger.
        if (document.activeElement === target) {
          event.preventDefault()
          return
        }
      }
    },
  }
}

function candidates(active: Element | null): HTMLElement[] {
  if (!(active instanceof HTMLElement) || active === document.body) return []
  const menu = active.closest('[role="menu"]')?.getAttribute("aria-labelledby")
  const trigger = menu ? document.getElementById(menu) : null
  return trigger ? [active, trigger] : [active]
}
