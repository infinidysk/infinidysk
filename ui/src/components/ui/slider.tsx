import * as React from "react"
import { cn } from "cn"
import { Slider as SliderPrimitive } from "radix-ui"
import { useField } from "@/lib/field"

function Slider({ className, "aria-label": label, "aria-valuetext": valueText, onValueChange, ...props }: React.ComponentProps<typeof SliderPrimitive.Root>) {
  const thumbs = props.value ?? props.defaultValue ?? [0]
  const field = useField()
  // A finger that lands on the slider may only want to scroll the page. The value it points at waits until the finger
  // moves sideways or lifts; when the browser scrolls instead, it cancels the pointer and the value is dropped.
  const touch = React.useRef<{ x: number; y: number; value?: number[] }>(null)
  const settle = () => {
    const value = touch.current?.value
    touch.current = null
    if (value) onValueChange?.(value)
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
      onPointerDownCapture={(event) => {
        touch.current = event.pointerType === "touch" ? { x: event.clientX, y: event.clientY } : null
      }}
      onPointerMoveCapture={(event) => {
        const start = touch.current
        const sideways = start ? Math.abs(event.clientX - start.x) : 0
        // 8px: a finger that is about to scroll also moves a little sideways.
        if (start && sideways > 8 && sideways > Math.abs(event.clientY - start.y)) settle()
      }}
      onPointerUpCapture={settle}
      onPointerCancelCapture={() => {
        touch.current = null
      }}
      onValueChange={(value) => {
        if (touch.current) touch.current.value = value
        else onValueChange?.(value)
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
