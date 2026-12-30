import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { type ReactNode, useRef, useState } from "react";
import { RotateCcw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { api, body, type Schemas } from "../api/client";
import { bytes, fixed, mbps, pct, setting, typedNumber } from "../format";
import type { MessageKey } from "../i18n";
import { AdvancedSettings, Failure, Field, InfoTip, Loading, Locked, NumberInput, OptionCards, SettingGroup, SettingsPanel, Toggle } from "../ui";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { focusSectionTitle } from "@/components/ui/return-focus";
import { Slider } from "@/components/ui/slider";

type Perf = Schemas["Performance"];
type Tuning = Schemas["Tuning"];
type Key = keyof Tuning;

const presetTitles: Record<Schemas["Preset"], MessageKey> = {
  balanced: "performance.preset.balanced",
  max_playback: "performance.preset.max_playback",
  low_resources: "performance.preset.low_resources",
};

const presetBlurbs: Record<Schemas["Preset"], MessageKey> = {
  balanced: "performance.preset_blurb.balanced",
  max_playback: "performance.preset_blurb.max_playback",
  low_resources: "performance.preset_blurb.low_resources",
};

const presetResets: Record<Schemas["Preset"], MessageKey> = {
  balanced: "performance.reset_to.balanced",
  max_playback: "performance.reset_to.max_playback",
  low_resources: "performance.reset_to.low_resources",
};

/** What a preset sets. Not the disk cache: every preset has the same one, and only its own switch may turn it off. */
const presetKeys: Key[] = [
  "read_ahead_mb",
  "memory_cache_enabled",
  "memory_cache_mb",
  "read_ahead_memory_mb",
  "fuse_max_readahead_kb",
  "fuse_max_background",
];

/** Seconds of video `mb` holds at a typical 4K bitrate of 5 MB/s, as "200 s". */
const seconds = (mb: number) => `${fixed(Math.max(1, Math.round(mb / 5)))} s`;

export function PerformanceSettings({
  value,
  saved,
  saving,
  unconfirmed,
  locked,
  invalid,
  onChange,
  limit,
  onLimit,
}: {
  value: Perf;
  saved: Perf;
  /** While a save runs, or when it failed and nobody knows how it ended, the server may hold newer values than `saved`. */
  saving: boolean;
  unconfirmed: boolean;
  locked: (path: string) => boolean;
  /** The save error about the setting at a dotted path. */
  invalid: (path: string) => string | undefined;
  onChange: (value: Perf) => void;
  /** `network.download_limit_mb_per_s`; null is unlimited. */
  limit: number | null;
  onLimit: (value: number | null) => void;
}) {
  const { t } = useTranslation();
  const presets = useRef<HTMLDivElement>(null);
  const dir = value.disk_cache_dir;
  const view = useQuery({
    queryKey: ["performance", dir],
    queryFn: () => body(api.GET("/api/v1/performance", { params: { query: dir?.startsWith("/") ? { dir } : {} } })),
    placeholderData: keepPreviousData,
    refetchInterval: 5000,
  });
  // A new folder is a new query. When that or a refresh fails, the form keeps the last answer: it may hold edits, and
  // only a field on the page stops a save of an empty number.
  const [answer, setAnswer] = useState(view.data);
  if (view.data && view.data !== answer) setAnswer(view.data);
  const data = view.data ?? answer;
  if (!data) return view.isError ? <Failure error={view.error} /> : <Loading />;

  const base = data.presets.find((p) => p.preset === value.preset)?.tuning ?? data.effective;
  const get = <K extends Key>(k: K) => (value[k] ?? base[k]) as Tuning[K];
  // An override equal to the preset's value is stored as none, so the preset stays in charge of it.
  const set = <K extends Key>(k: K, v: Tuning[K]) => onChange({ ...value, [k]: v === base[k] ? null : v });
  const off = (k: Key) => locked(`performance.${k}`);
  /** What a slider can start from: the preset's value and the saved one, which may both lie between its round stops. */
  const starts = (k: "read_ahead_mb" | "memory_cache_mb" | "read_ahead_memory_mb" | "fuse_max_readahead_kb" | "fuse_max_background") => [
    base[k],
    saved[k] ?? base[k],
  ];
  const custom = presetKeys.some((k) => value[k] != null);
  // A value set by the environment stays: the server refuses a save that changes it.
  const resettable = presetKeys.filter((k) => value[k] != null && !off(k));
  const cleared = Object.fromEntries(resettable.map((k) => [k, null])) as Partial<Perf>;
  const free = view.data?.free_bytes;
  const cache = data.cache;
  const memoryTime = seconds(get("memory_cache_mb"));
  const hours = get("disk_cache_max_age_hours");
  const days = fixed(hours / 24, 1, true);
  // The server's message about a setting, in English.
  const serverError = (path: string) => {
    const message = invalid(path);
    return message ? <span lang="en">{message}</span> : undefined;
  };
  const advanced = (k: Key) => ({
    changed: value[k] != null,
    reset: off(k) ? undefined : () => set(k, base[k]),
    error: serverError(`performance.${k}`),
  });

  return (
    <>
      {view.isError && <Failure error={view.error} />}
      <SinceStart view={data} />
      <SettingGroup id="performance-preset" ref={presets} className="@container space-y-2">
        <div className="flex min-h-7 flex-wrap items-center justify-between gap-2">
          <Label id="performance-preset-label">
            {t("performance.preset.label")}
            <Locked locked={locked("performance.preset")} />
          </Label>
          {resettable.length > 0 && (
            <Button
              type="button"
              variant="link"
              size="sm"
              className="px-0"
              onClick={() => {
                onChange({ ...value, ...cleared });
                // This button goes away with the overrides.
                const card = presets.current?.querySelector<HTMLElement>('[role="radio"][aria-checked="true"]:enabled');
                if (card) card.focus();
                else focusSectionTitle();
              }}
            >
              <RotateCcw />
              {t(presetResets[value.preset])}
            </Button>
          )}
        </div>
        <OptionCards
          label={t("performance.preset.label")}
          value={value.preset}
          disabled={locked("performance.preset")}
          onChange={(preset) => onChange({ ...value, ...cleared, preset })}
          options={data.presets.map(({ preset, tuning }) => ({
            value: preset,
            title: (
              <>
                {t(presetTitles[preset])}
                {preset === value.preset && custom && <Badge variant="secondary">{t("performance.preset.custom")}</Badge>}
              </>
            ),
            description: t(presetBlurbs[preset]),
            meta: t("performance.preset.meta", {
              ahead: setting(tuning.read_ahead_mb, "MB"),
              cache: setting(tuning.memory_cache_mb, "MB"),
            }),
          }))}
        />
      </SettingGroup>

      <SettingsPanel title={t("performance.cache.title")}>
        <PowerSlider
          id="read-ahead"
          label={t("performance.read_ahead.label")}
          value={get("read_ahead_mb")}
          starts={starts("read_ahead_mb")}
          min={1}
          max={1250}
          unit="MB"
          disabled={off("read_ahead_mb")}
          hint={t("performance.video_time", { time: seconds(get("read_ahead_mb")) })}
          tip={{ label: t("performance.read_ahead.tip_label"), text: t("performance.read_ahead.tip") }}
          onChange={(v) => set("read_ahead_mb", v)}
        />
        <Toggle
          id="memory-cache"
          label={
            <>
              {t("performance.memory_cache.label")}
              <Locked locked={off("memory_cache_enabled")} />
            </>
          }
          hint={t("performance.memory_cache.hint")}
          checked={get("memory_cache_enabled")}
          disabled={off("memory_cache_enabled")}
          onChange={(v) => set("memory_cache_enabled", v)}
        />
        {get("memory_cache_enabled") && (
          <PowerSlider
            id="memory-cache-size"
            label={t("performance.memory_cache.size")}
            value={get("memory_cache_mb")}
            starts={starts("memory_cache_mb")}
            min={16}
            max={65536}
            unit="MB"
            disabled={off("memory_cache_mb")}
            hint={
              cache.memory_enabled
                ? t("performance.video_time_in_use", {
                    time: memoryTime,
                    used: bytes(cache.memory_bytes, true),
                    capacity: bytes(cache.memory_capacity, true),
                  })
                : t("performance.video_time", { time: memoryTime })
            }
            onChange={(v) => set("memory_cache_mb", v)}
          />
        )}
        <Toggle
          id="disk-cache"
          label={
            <>
              {t("performance.disk_cache.label")}
              <Locked locked={off("disk_cache_enabled")} />
            </>
          }
          hint={unconfirmed && get("disk_cache_enabled") ? t("performance.disk_cache.unconfirmed") : t("performance.disk_cache.hint")}
          checked={get("disk_cache_enabled")}
          disabled={off("disk_cache_enabled")}
          // Turning it off goes back to `saved`, which would undo what the save stores.
          waits={(saving || unconfirmed) && get("disk_cache_enabled")}
          onChange={(v) =>
            onChange({
              ...value,
              // Turning the cache off hides its fields. Their edits go too, because the server checks them all the same
              // and no field would be there to show why it refused one.
              ...(!v && {
                disk_cache_dir: saved.disk_cache_dir,
                disk_cache_gb: saved.disk_cache_gb,
                disk_cache_max_age_hours: saved.disk_cache_max_age_hours,
              }),
              disk_cache_enabled: v === base.disk_cache_enabled ? null : v,
            })
          }
        />
        {get("disk_cache_enabled") && (
          <>
            <Field
              id="disk-cache-dir"
              label={
                <>
                  {t("performance.disk_cache.dir")}
                  <Locked locked={off("disk_cache_dir")} />
                </>
              }
              hint={free != null ? t("performance.disk_cache.dir_free", { size: bytes(free) }) : t("performance.disk_cache.dir_hint")}
              error={serverError("performance.disk_cache_dir")}
            >
              <Input
                id="disk-cache-dir"
                className="font-mono"
                required
                pattern="/.*"
                disabled={off("disk_cache_dir")}
                value={get("disk_cache_dir")}
                onChange={(e) => set("disk_cache_dir", e.target.value)}
              />
            </Field>
            <NumberField
              id="disk-cache-size"
              label={t("performance.disk_cache.size")}
              unit="GB"
              value={get("disk_cache_gb")}
              min={1}
              max={100000}
              disabled={off("disk_cache_gb")}
              hint={
                cache.disk_enabled
                  ? t("performance.disk_cache.size_hint_in_use", {
                      used: bytes(cache.disk_bytes, true),
                      capacity: bytes(cache.disk_capacity, true),
                    })
                  : t("performance.disk_cache.size_hint")
              }
              error={serverError("performance.disk_cache_gb")}
              onChange={(v) => set("disk_cache_gb", v)}
            />
            <NumberField
              id="disk-cache-age"
              label={t("performance.disk_cache.age")}
              unit={t("performance.disk_cache.age_unit")}
              value={hours}
              min={1}
              max={8760}
              disabled={off("disk_cache_max_age_hours")}
              hint={
                Number.isNaN(hours)
                  ? undefined
                  : t("performance.disk_cache.age_hint", {
                      // The rounded value `days` shows, so 23 hours reads "1 day", not "1 days".
                      count: typedNumber(days),
                      days,
                    })
              }
              error={serverError("performance.disk_cache_max_age_hours")}
              onChange={(v) => set("disk_cache_max_age_hours", v)}
            />
          </>
        )}
      </SettingsPanel>

      <SettingsPanel title={t("performance.download.title")}>
        <Toggle
          id="download-limit"
          label={
            <>
              {t("performance.download.limit")}
              <Locked locked={locked("network.download_limit_mb_per_s")} />
            </>
          }
          hint={t("performance.download.limit_hint")}
          disabled={locked("network.download_limit_mb_per_s")}
          checked={limit != null}
          onChange={(on) => onLimit(on ? DEFAULT_DOWNLOAD_LIMIT : null)}
        />
        {limit != null && (
          <DownloadLimit value={limit} disabled={locked("network.download_limit_mb_per_s")} onChange={onLimit} />
        )}
      </SettingsPanel>

      <AdvancedSettings
        summary={t("performance.advanced.summary")}
        fields={{
          "read-ahead-memory": advanced("read_ahead_memory_mb"),
          "fuse-readahead": advanced("fuse_max_readahead_kb"),
          "fuse-background": advanced("fuse_max_background"),
        }}
      >
        <SettingsPanel>
          <PowerSlider
            id="read-ahead-memory"
            label={t("performance.advanced.read_ahead_memory")}
            value={get("read_ahead_memory_mb")}
            starts={starts("read_ahead_memory_mb")}
            min={64}
            max={65536}
            unit="MB"
            disabled={off("read_ahead_memory_mb")}
            hint={t("performance.advanced.read_ahead_memory_effect")}
            onChange={(v) => set("read_ahead_memory_mb", v)}
          />
          <PowerSlider
            id="fuse-readahead"
            label={t("performance.advanced.fuse_readahead")}
            value={get("fuse_max_readahead_kb")}
            starts={starts("fuse_max_readahead_kb")}
            min={128}
            max={65536}
            unit="KB"
            disabled={off("fuse_max_readahead_kb")}
            hint={t("performance.advanced.fuse_readahead_effect")}
            onChange={(v) => set("fuse_max_readahead_kb", v)}
          />
          <PowerSlider
            id="fuse-background"
            label={t("performance.advanced.fuse_background")}
            value={get("fuse_max_background")}
            starts={starts("fuse_max_background")}
            min={1}
            max={1024}
            disabled={off("fuse_max_background")}
            hint={t("performance.advanced.fuse_background_effect")}
            onChange={(v) => set("fuse_max_background", v)}
          />
        </SettingsPanel>
      </AdvancedSettings>
    </>
  );
}

/** 25, 50, 75, 100 and 200% of a gigabit connection, in MB/s. */
const DOWNLOAD_LIMIT_STOPS = [31, 63, 94, 125, 250];
const DEFAULT_DOWNLOAD_LIMIT = 63;

function DownloadLimit({ value, disabled, onChange }: { value: number; disabled: boolean; onChange: (value: number) => void }) {
  const { t } = useTranslation();
  // The saved limit is a stop too, so going back to it is exact.
  const [first] = useState(value);
  const stops = [...new Set([...DOWNLOAD_LIMIT_STOPS, first])].sort((a, b) => a - b);
  return (
    <Field
      id="download-limit-speed"
      layout="row"
      label={
        <span className="flex w-full flex-wrap items-center justify-between gap-2">
          <span className="flex items-center gap-1.5">
            {t("performance.download.speed")}
            <Locked locked={disabled} />
          </span>
          <span className="font-mono tabular-nums">{mbps(value, 3, true)}</span>
        </span>
      }
      hint={t("performance.download.speed_hint", { share: pct(Math.round(value * 0.8)) })}
    >
      <Slider
        id="download-limit-speed"
        aria-label={t("performance.download.slider")}
        aria-valuetext={mbps(value, 3, true)}
        stops={stops}
        disabled={disabled}
        value={[value]}
        onValueChange={([v]) => onChange(v!)}
      />
    </Field>
  );
}

/** Round sizes per decade, so slider stops read as plain decimal numbers. */
const STEPS = [1, 1.25, 1.5, 2, 2.5, 3, 4, 5, 6, 7, 8];

/** The stops of a slider. `starts` are stops too, so going back to one of them is exact. */
function ladder(min: number, max: number, starts: number[]): number[] {
  const out = new Set(starts);
  for (let decade = 1; decade <= max; decade *= 10)
    for (const step of STEPS) {
      const v = Math.round(step * decade);
      if (v >= min && v <= max) out.add(v);
    }
  return [...out].sort((a, b) => a - b);
}

/** A slider over round decimal sizes, for sizes that span several orders of magnitude. */
function PowerSlider({
  id,
  label,
  value,
  starts,
  min,
  max,
  unit,
  hint,
  tip,
  disabled,
  onChange,
}: {
  id: string;
  label: string;
  value: number;
  starts: number[];
  min: number;
  max: number;
  unit?: "KB" | "MB";
  hint: string;
  /** An explanation behind an info icon, and that icon's accessible name ("About read-ahead per file"). */
  tip?: { label: string; text: string };
  disabled: boolean;
  onChange: (value: number) => void;
}) {
  const stops = ladder(min, max, starts);
  return (
    <Field
      id={id}
      layout="row"
      label={
        <span className="flex w-full flex-wrap items-center justify-between gap-2">
          <span className="flex items-center gap-1.5">
            {label}
            {tip && <InfoTip label={tip.label}>{tip.text}</InfoTip>}
            <Locked locked={disabled} />
          </span>
          <span className="font-mono tabular-nums">{setting(value, unit)}</span>
        </span>
      }
      hint={hint}
    >
      <Slider
        id={id}
        aria-label={label}
        aria-valuetext={setting(value, unit)}
        stops={stops}
        disabled={disabled}
        value={[value]}
        onValueChange={([v]) => onChange(v!)}
      />
    </Field>
  );
}

function NumberField({
  id,
  label,
  unit,
  value,
  min,
  max,
  hint,
  error,
  disabled,
  onChange,
}: {
  id: string;
  label: string;
  unit: string;
  value: number;
  min: number;
  max: number;
  hint?: string;
  error?: ReactNode;
  disabled: boolean;
  onChange: (value: number) => void;
}) {
  return (
    <Field
      id={id}
      layout="row"
      label={
        <>
          {label}
          <Locked locked={disabled} />
        </>
      }
      hint={hint}
      error={error}
    >
      <div className="relative">
        <NumberInput
          id={id}
          className="pr-16 tabular-nums"
          min={min}
          max={max}
          disabled={disabled}
          value={value}
          onChange={onChange}
        />
        <span className="text-muted-foreground pointer-events-none absolute inset-y-0 right-8 flex items-center text-xs">{unit}</span>
      </div>
    </Field>
  );
}

/** Cache results since the last start, in one line. */
function SinceStart({ view }: { view: Schemas["PerformanceView"] }) {
  const { t } = useTranslation();
  const c = view.cache;
  const shared = c.memory_hits + c.disk_hits + c.joined;
  const total = shared + c.misses;
  return (
    <p className="text-muted-foreground flex items-center gap-1.5 text-xs">
      {total > 0
        ? t("performance.since_start.hits", { rate: pct(Math.round((shared / total) * 100)), served: bytes(c.bytes_served, true) })
        : t("performance.since_start.no_reads", { served: bytes(c.bytes_served, true) })}
      <InfoTip label={t("performance.since_start.label")}>
        {t("performance.since_start.tip", {
          memory: c.memory_hits,
          disk: c.disk_hits,
          joined: c.joined,
          missing: view.missing_hits,
          count: total,
        })}
      </InfoTip>
    </p>
  );
}
