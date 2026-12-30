import * as React from "react"
import { cn } from "cn"
import { Slider as SliderPrimitive } from "radix-ui"
import { useField } from "@/lib/field"

function Slider({ className, "aria-label": label, "aria-valuetext": valueText, onValueChange, ...props }: React.ComponentProps<typeof SliderPrimitive.Root>) {
  const thumbs = props.value ?? props.defaultValue ?? [0]
  const field = useField()
  // A finger or pen that lands on the slider may only want to scroll the page. The value it points at waits until it
  // moves sideways or lifts, and is dropped when it moves up or down. When the browser scrolls after a move that began
  // sideways, it cancels the pointer and the value from before goes back.
  const touch = React.useRef<{ x: number; y: number; state: "waits" | "drags" | "scrolls"; before?: number[]; value?: number[]; changed?: boolean }>(null)
  return (
    <SliderPrimitive.Root
      data-slot="slider"
      className={cn(
        "relative flex w-full items-center py-1.5 select-none data-disabled:cursor-not-allowed data-disabled:opacity-50",
        className
      )}
      // A style, because Radix sets `touch-action: none` as one.
      style={{ touchAction: "pan-y" }}
      onPointerDownCapture={(event) => {
        // Radix ignores a disabled slider and the other buttons, so nothing would end what starts here.
        const held = event.pointerType !== "mouse" && event.button === 0 && !props.disabled
        touch.current = held ? { x: event.clientX, y: event.clientY, state: "waits", before: props.value } : null
      }}
      onPointerMoveCapture={(event) => {
        const held = touch.current
        if (held?.state !== "waits") return
        // Radix handles this move next. It reports a value again only when that differs from the current one.
        held.value = undefined
        const sideways = Math.abs(event.clientX - held.x)
        const along = Math.abs(event.clientY - held.y)
        if (Math.max(sideways, along) > 8) held.state = sideways > along ? "drags" : "scrolls"
      }}
      onPointerUpCapture={() => {
        const value = touch.current?.value
        touch.current = null
        if (value) onValueChange?.(value)
      }}
      onPointerCancelCapture={() => {
        const held = touch.current
        touch.current = null
        if (held?.changed && held.before) onValueChange?.(held.before)
      }}
      onValueChange={(value) => {
        const held = touch.current
        if (held?.state === "scrolls") return
        if (held?.state === "waits") {
          held.value = value
          return
        }
        if (held) held.changed = true
        onValueChange?.(value)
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
