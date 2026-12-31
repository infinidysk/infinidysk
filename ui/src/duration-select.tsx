import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Select, SelectContent, SelectItem, SelectSeparator, SelectTrigger, SelectValue } from "@/components/ui/select";
import { NumberInput } from "./ui";

/** Days, or what stands for no end. `NaN` while the number is empty. */
type Days = number | null;

/**
 * How long something is kept, in days. The usual answers are one choice each. A special one ("Never expire", "Delete at
 * once") is a choice like the others, so nobody has to know that 0 or an empty field means something. "Custom" opens a
 * number beside the list.
 */
export function DurationSelect<T extends Days>({
  id,
  label,
  value,
  choices,
  special,
  fallback,
  min = 1,
  max,
  disabled,
  onChange,
}: {
  id?: string;
  /** Only without a visible label. */
  label?: string;
  value: T;
  choices: number[];
  special?: { value: T; label: string };
  /** What a new install uses, marked in the list. */
  fallback?: T;
  min?: number;
  max: number;
  disabled?: boolean;
  onChange: (value: T | number) => void;
}) {
  const { t } = useTranslation();
  const number = useRef<HTMLInputElement>(null);
  // The value "Custom" shows. A reset or a refresh that brings another value goes back to the list, and stays there.
  const [custom, setCustom] = useState<Days>();
  if (custom !== undefined && !Object.is(custom, value)) setCustom(undefined);
  const picked = useRef(false);
  const listed = value === special?.value || (value !== null && choices.includes(value));
  const open = !listed || Object.is(custom, value);
  const mark = (days: Days) => fallback !== undefined && days === fallback && <span className="text-muted-foreground">{t("duration.default")}</span>;
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
      <Select
        disabled={disabled}
        value={open ? "custom" : String(value)}
        onValueChange={(chosen) => {
          if (chosen === "custom") {
            const start = value === null || value === special?.value ? (choices[0] ?? min) : value;
            picked.current = true;
            setCustom(start);
            if (start !== value) onChange(start);
          } else {
            setCustom(undefined);
            onChange(chosen === String(special?.value) ? special!.value : Number(chosen));
          }
        }}
      >
        <SelectTrigger id={id} aria-label={label} className="min-w-40 flex-1">
          {/* A special value that is typed in as a number still shows by its name. */}
          <SelectValue>{open && value === special?.value ? special?.label : undefined}</SelectValue>
        </SelectTrigger>
        <SelectContent
          onCloseAutoFocus={(event) => {
            // The number is the next thing to fill in.
            if (!picked.current) return;
            picked.current = false;
            event.preventDefault();
            number.current?.focus();
            number.current?.select();
          }}
        >
          {choices.map((days) => (
            <SelectItem key={days} value={String(days)}>
              {days === 365 ? t("duration.year") : t("duration.days", { count: days })} {mark(days)}
            </SelectItem>
          ))}
          {special && (
            <SelectItem value={String(special.value)}>
              {special.label} {mark(special.value)}
            </SelectItem>
          )}
          <SelectSeparator />
          <SelectItem value="custom">{t("duration.custom")}</SelectItem>
        </SelectContent>
      </Select>
      {open && (
        <span className="flex items-center gap-2">
          <NumberInput
            ref={number}
            id={id && `${id}-custom`}
            className="w-24 tabular-nums"
            aria-label={t("duration.custom_days")}
            // A page can show two of these, so the name starts with the setting's.
            aria-labelledby={id && `${id}-label ${id}-custom`}
            min={min}
            max={max}
            step={1}
            disabled={disabled}
            value={value ?? NaN}
            onChange={(days) => {
              setCustom(days);
              onChange(days);
            }}
          />
          <span aria-hidden className="text-muted-foreground">
            {t("duration.unit")}
          </span>
        </span>
      )}
    </div>
  );
}
