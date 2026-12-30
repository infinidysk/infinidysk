"use client"

import * as React from "react"
import { cn } from "cn"
import { Command as CommandPrimitive, useCommandState } from "cmdk"
import { SearchIcon } from "lucide-react"

function Command({
  className,
  ...props
}: React.ComponentProps<typeof CommandPrimitive>) {
  return (
    <CommandPrimitive
      data-slot="command"
      className={cn("flex w-full flex-col overflow-hidden", className)}
      {...props}
    />
  )
}

function CommandInput({
  className,
  ...props
}: Omit<React.ComponentProps<typeof CommandPrimitive.Input>, "ref">) {
  const input = React.useRef<HTMLInputElement>(null)
  // cmdk 1.1.1 looks for the active option before React has drawn it, so after typing `aria-activedescendant` is
  // missing or names the option before. Set it again whenever cmdk may have. The list has the same fault and needs
  // none, because the focus stays in the input.
  useCommandState((state) => `${state.value} ${state.selectedItemId}`)
  React.useLayoutEffect(() => {
    const command = input.current?.closest('[data-slot="command"]')
    const active = command?.querySelector('[role="option"][aria-selected="true"]')
    command?.querySelector('[role="listbox"]')?.removeAttribute("aria-activedescendant")
    if (active) input.current?.setAttribute("aria-activedescendant", active.id)
    else input.current?.removeAttribute("aria-activedescendant")
  })
  return (
    <div
      data-slot="command-input-wrapper"
      className="relative flex h-11 shrink-0 items-center border-b"
    >
      <SearchIcon
        aria-hidden
        className="pointer-events-none absolute left-3 size-4 text-muted-foreground"
      />
      {/* The base focus outline, moved inside: the field fills its row, so the dialog would cut an outer one off. */}
      <CommandPrimitive.Input
        ref={input}
        data-slot="command-input"
        className={cn(
          "size-full rounded-t-xl bg-transparent pr-11 pl-9 text-base placeholder:text-muted-foreground focus-visible:-outline-offset-2 md:text-sm",
          className
        )}
        // Home and End move the caret, as in any field. cmdk would go to the first or last option.
        onKeyDown={(event) => {
          if (event.key === "Home" || event.key === "End") event.stopPropagation()
        }}
        {...props}
      />
    </div>
  )
}

function CommandList({
  className,
  ...props
}: React.ComponentProps<typeof CommandPrimitive.List>) {
  return (
    <CommandPrimitive.List
      data-slot="command-list"
      className={cn(
        "scroll-py-1 overflow-x-hidden overflow-y-auto overscroll-contain outline-none",
        className
      )}
      // A click beside or on an option focuses the list, where typing does nothing.
      onFocus={(event) =>
        event.currentTarget
          .closest('[data-slot="command"]')
          ?.querySelector("input")
          ?.focus({ preventScroll: true })
      }
      {...props}
    />
  )
}

function CommandItem({
  className,
  ...props
}: React.ComponentProps<typeof CommandPrimitive.Item>) {
  return (
    <CommandPrimitive.Item
      data-slot="command-item"
      className={cn(
        // Forced colors take the background away and draw the outline.
        "cursor-default rounded-md px-2 py-1.5 text-sm select-none data-[selected=true]:bg-accent data-[selected=true]:text-accent-foreground data-[selected=true]:outline-2 data-[selected=true]:-outline-offset-2 data-[selected=true]:outline-transparent",
        className
      )}
      {...props}
    />
  )
}

export { Command, CommandInput, CommandItem, CommandList }
