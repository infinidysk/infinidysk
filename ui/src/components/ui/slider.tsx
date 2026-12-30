import * as React from "react"
import { cn } from "cn"
import { Slider as SliderPrimitive } from "radix-ui"
import { useField } from "@/lib/field"

type Press = { id: number; target: Element; x: number; y: number; state: "waits" | "drags" | "scrolls"; before?: number[]; value?: number[] }

/** With `stops`, in rising order, the slider steps from one to the next. `value` and `onValueChange` use their values, not their places. */
function Slider({
  className,
  "aria-label": label,
  "aria-valuetext": valueText,
  stops,
  value,
  onValueChange,
  ...props
}: React.ComponentProps<typeof SliderPrimitive.Root> & { stops?: number[] }) {
  const thumbs = value ?? props.defaultValue ?? [0]
  const field = useField()
  // A finger or pen that lands on the slider may only want to scroll the page. The value it points at waits until it
  // moves sideways or lifts, and is dropped when it moves up or down. When the browser scrolls after a move that began
  // sideways, it cancels the pointer and the value from before goes back. A press holds values, never positions: the
  // stops can change while it lasts.
  const press = React.useRef<Press>(null)
  /** Where a value sits. One between two stops sits at the higher one. */
  const position = (v: number) => {
    const at = stops!.findIndex((stop) => stop >= v)
    return at === -1 ? stops!.length - 1 : at
  }
  return (
    <SliderPrimitive.Root
      data-slot="slider"
      className={cn(
        "relative flex w-full items-center py-1.5 select-none data-disabled:cursor-not-allowed data-disabled:opacity-50",
        className
      )}
      // A style, because Radix sets `touch-action: none` as one.
      style={{ touchAction: "pan-y" }}
      value={stops ? value?.map(position) : value}
      {...(stops && { min: 0, max: stops.length - 1, step: 1 })}
      onPointerDownCapture={(event) => {
        const { pointerId: id, clientX: x, clientY: y, pointerType } = event
        const target = event.target as Element
        const held = press.current
        if (held && held.id !== id && held.target.hasPointerCapture(held.id)) {
          // The first pointer keeps the slider until it lifts. The browser captures a finger on its own, and Radix
          // follows every pointer that is captured.
          event.stopPropagation()
          if (target.hasPointerCapture(id)) target.releasePointerCapture(id)
          return
        }
        // Radix ignores a disabled slider and the other buttons, so nothing would end what starts here.
        const starts = event.button === 0 && !props.disabled
        press.current = starts ? { id, target, x, y, state: pointerType === "mouse" ? "drags" : "waits" } : null
      }}
      onPointerMoveCapture={(event) => {
        const held = press.current
        if (held?.id !== event.pointerId || held.state !== "waits") return
        // Radix handles this move next. It reports a value again only when that differs from the current one.
        held.value = undefined
        const sideways = Math.abs(event.clientX - held.x)
        const along = Math.abs(event.clientY - held.y)
        if (Math.max(sideways, along) > 8) held.state = sideways > along ? "drags" : "scrolls"
      }}
      onPointerUpCapture={(event) => {
        const held = press.current
        if (held?.id !== event.pointerId) return
        press.current = null
        if (held.value) onValueChange?.(held.value)
      }}
      onPointerCancelCapture={(event) => {
        const held = press.current
        if (held?.id !== event.pointerId) return
        press.current = null
        if (held.before) onValueChange?.(held.before)
      }}
      onValueChange={(next) => {
        const chosen = stops ? next.map((i) => stops[i]!) : next
        const held = press.current
        if (held?.state === "scrolls") return
        if (held?.state === "waits") {
          held.value = chosen
          return
        }
        if (held) held.before ??= value
        onValueChange?.(chosen)
      }}
      {...props}
    >
      {/* The inset ring gives the track's extent 3:1 on cards in both themes; the range covers it where filled. */}
      <SliderPrimitive.Track data-slot="slider-track" className="relative h-1.5 w-full grow overflow-hidden rounded-full bg-muted ring-1 ring-muted-foreground/80 ring-inset">
        <SliderPrimitive.Range data-slot="slider-range" className="absolute h-full bg-primary" />
      </SliderPrimitive.Track>
      {thumbs.map((_, i) => (
        <SliderPrimitive.Thumb
          key={i}
          {...field}
          aria-label={label}
          aria-valuetext={valueText}
          data-slot="slider-thumb"
          className="relative block size-4 shrink-0 rounded-full border border-primary bg-background shadow-sm after:absolute after:-inset-3 hover:ring-3 hover:ring-ring/50"
        />
      ))}
    </SliderPrimitive.Root>
  )
}

export { Slider }
