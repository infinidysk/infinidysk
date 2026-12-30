import * as React from "react"
import { cn } from "cn"
import { Slider as SliderPrimitive } from "radix-ui"
import { useField } from "@/lib/field"

function Slider({ className, "aria-label": label, "aria-valuetext": valueText, onValueChange, ...props }: React.ComponentProps<typeof SliderPrimitive.Root>) {
  const thumbs = props.value ?? props.defaultValue ?? [0]
  const field = useField()
  // A finger or pen that lands on the slider may only want to scroll the page. The value it points at waits until it
  // moves sideways or lifts, and is dropped when it moves up or down.
  const touch = React.useRef<{ x: number; y: number; scrolls?: boolean; value?: number[] }>(null)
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
        touch.current = event.pointerType === "mouse" ? null : { x: event.clientX, y: event.clientY }
      }}
      onPointerMoveCapture={(event) => {
        const start = touch.current
        if (!start) return
        // Radix handles this move next. It reports a value again only when that differs from the current one.
        start.value = undefined
        const sideways = Math.abs(event.clientX - start.x)
        const along = Math.abs(event.clientY - start.y)
        if (start.scrolls || Math.max(sideways, along) <= 8) return
        if (sideways > along) touch.current = null
        else start.scrolls = true
      }}
      onPointerUpCapture={() => {
        const value = touch.current?.value
        touch.current = null
        if (value) onValueChange?.(value)
      }}
      onPointerCancelCapture={() => {
        touch.current = null
      }}
      onValueChange={(value) => {
        if (!touch.current) onValueChange?.(value)
        else if (!touch.current.scrolls) touch.current.value = value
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
