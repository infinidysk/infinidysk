import { useMutation, useQuery } from "@tanstack/react-query";
import { Activity, Copy, Download, ExternalLink, FileDown, RotateCcw } from "lucide-react";
import { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { useOutdated } from "../connection";
import { bytes, fixed, num, rate, seconds, time, timecode } from "../format";
import i18n, { type MessageKey } from "../i18n";
import { copyText, uuid } from "../settings";
import { cn } from "@/lib/utils";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Failure, Loading, NotRefreshed } from "../ui";
import { parse, TraceBody } from "./traces";

const AUDIO = /\.(mp3|m4a|aac|flac|ogg|oga|opus|wav)$/i;
const VIDEO = /\.(mkv|mp4|m4v|webm|mov|avi|ts|m2ts|wmv|mpg|mpeg|flv)$/i;
/** Recoveries per playback before giving up. */
const MAX_RECOVERIES = 3;
/** A wait this long while online counts as stuck and triggers a recovery. */
const STUCK_MS = 20_000;

export function playable(name: string): boolean {
  return AUDIO.test(name) || VIDEO.test(name);
}

/** Signs a `/view` link for `path`; absolute, so it can be copied out. */
export async function streamLink(path: string): Promise<string> {
  const link = await body(api.POST("/api/v1/links", { body: { path } }));
  return new URL(link.url, window.location.origin).toString();
}

export async function copyStreamLink(path: string) {
  try {
    await copyText(await streamLink(path));
    toast.success(i18n.t("player.link_copied"));
  } catch (e) {
    toast.error(e instanceof Error ? e.message : i18n.t("player.copy_failed"));
  }
}

export async function download(path: string, name: string) {
  try {
    const a = document.createElement("a");
    a.href = await streamLink(path);
    a.download = name;
    a.click();
  } catch (e) {
    toast.error(e instanceof Error ? e.message : i18n.t("player.download_failed"));
  }
}

type Note = { at: number; text: string };

/** Why the stream request failed: the HTTP status and the server's text, or no answer at all. */
type StreamFailure = { status: number; detail: string } | { status: null };

/** How long the probe waits for the server before it counts as no answer. */
const PROBE_TIMEOUT_MS = 10_000;

/**
 * Asks for the first byte of `url`. Browsers report a failed request as an unsupported source, so this tells an HTTP
 * error apart from a format the browser cannot play. `null` means the request works. Rejects once `signal` aborts.
 */
async function probeStream(url: string, signal: AbortSignal): Promise<StreamFailure | null> {
  const timed = AbortSignal.any([signal, AbortSignal.timeout(PROBE_TIMEOUT_MS)]);
  let res: Response;
  try {
    res = await fetch(url, { headers: { Range: "bytes=0-0" }, cache: "no-store", signal: timed });
  } catch (e) {
    if (signal.aborted) throw e;
    // A network error or the timeout.
    return { status: null };
  }
  if (res.ok) {
    void res.body?.cancel();
    return null;
  }
  // A reverse proxy may answer with an HTML page, which is no message to show. The API answers `{"error": "…"}`.
  const type = res.headers.get("content-type") ?? "";
  const raw = type.includes("html") ? "" : (await res.text().catch(() => "")).trim();
  signal.throwIfAborted();
  let text = raw;
  if (type.includes("json")) {
    try {
      const parsed: unknown = JSON.parse(raw);
      const error = parsed && typeof parsed === "object" && "error" in parsed ? parsed.error : undefined;
      if (typeof error === "string") text = error;
    } catch {
      // Not JSON after all; show it as text.
    }
  }
  return { status: res.status, detail: text.length > 300 ? `${text.slice(0, 300)}…` : text };
}

/** Browser-side playback counters, kept in a ref and copied out once a second. */
type Stats = {
  startedAt: number;
  startupMs: number | null;
  seeks: number;
  seekStartedAt: number | null;
  lastSeekMs: number | null;
  stalls: number;
  stallStartedAt: number | null;
  stalledMs: number;
  lastProgressAt: number | null;
  lastGoodTime: number;
  recoveries: number;
  errors: Note[];
};

const freshStats = (): Stats => ({
  startedAt: performance.now(),
  startupMs: null,
  seeks: 0,
  seekStartedAt: null,
  lastSeekMs: null,
  stalls: 0,
  stallStartedAt: null,
  stalledMs: 0,
  lastProgressAt: null,
  lastGoodTime: 0,
  recoveries: 0,
  errors: [],
});

type Snapshot = Stats & {
  position: number;
  duration: number;
  bufferAhead: number;
  buffered: [number, number][];
  readyState: number;
  networkState: number;
  width: number;
  height: number;
  rate: number;
  paused: boolean;
  seeking: boolean;
  dropped: number | null;
  total: number | null;
  online: boolean;
  visible: boolean;
};

function snapshot(el: HTMLMediaElement, s: Stats): Snapshot {
  const buffered: [number, number][] = [];
  let bufferAhead = 0;
  for (let i = 0; i < el.buffered.length; i++) {
    const [start, end] = [el.buffered.start(i), el.buffered.end(i)];
    buffered.push([start, end]);
    if (start <= el.currentTime && el.currentTime <= end) bufferAhead = end - el.currentTime;
  }
  const quality = el instanceof HTMLVideoElement ? el.getVideoPlaybackQuality?.() : undefined;
  return {
    ...s,
    errors: [...s.errors],
    position: el.currentTime,
    duration: el.duration,
    bufferAhead,
    buffered,
    readyState: el.readyState,
    networkState: el.networkState,
    width: el instanceof HTMLVideoElement ? el.videoWidth : 0,
    height: el instanceof HTMLVideoElement ? el.videoHeight : 0,
    rate: el.playbackRate,
    paused: el.paused,
    seeking: el.seeking,
    dropped: quality?.droppedVideoFrames ?? null,
    total: quality?.totalVideoFrames ?? null,
    online: navigator.onLine,
    visible: document.visibilityState === "visible",
  };
}

/** `readyState` and `networkState` of the media element. */
// The key check does not follow number keys: t("player.ready_state.nothing") t("player.ready_state.metadata")
// t("player.ready_state.current_data") t("player.ready_state.future_data") t("player.ready_state.enough_data")
// t("player.network_state.empty") t("player.network_state.idle") t("player.network_state.loading")
// t("player.network_state.no_source")
const READY: Record<number, MessageKey> = {
  0: "player.ready_state.nothing",
  1: "player.ready_state.metadata",
  2: "player.ready_state.current_data",
  3: "player.ready_state.future_data",
  4: "player.ready_state.enough_data",
};
const NETWORK: Record<number, MessageKey> = {
  0: "player.network_state.empty",
  1: "player.network_state.idle",
  2: "player.network_state.loading",
  3: "player.network_state.no_source",
};

/** Codecs every current browser decodes; others are asked via `canPlayType`. */
const SAFE_AUDIO = new Set(["aac", "mp3", "opus", "vorbis", "flac"]);
const AUDIO_MIME: Record<string, string> = {
  ac3: 'audio/mp4; codecs="ac-3"',
  eac3: 'audio/mp4; codecs="ec-3"',
  alac: 'audio/mp4; codecs="alac"',
  dts: 'audio/mp4; codecs="dtsc"',
  truehd: 'audio/mp4; codecs="mlpa"',
};
const AUDIO_NAMES: Record<string, string> = { ac3: "AC-3", eac3: "E-AC-3", dts: "DTS", truehd: "TrueHD" };

function browserDecodes(codec: string): boolean {
  if (SAFE_AUDIO.has(codec) || codec.startsWith("pcm_")) return true;
  const mime = AUDIO_MIME[codec];
  return mime != null && document.createElement("audio").canPlayType(mime) !== "";
}

/** The codec ("E-AC-3 5.1(side)") when the track the browser plays (the default, else the first) has audio it cannot decode. */
function undecodableAudio(info: Schemas["MediaInfo"] | null | undefined): string | null {
  const tracks = info?.streams.filter((s) => s.kind === "audio") ?? [];
  const track = tracks.find((s) => s.default) ?? tracks[0];
  if (!track || browserDecodes(track.codec)) return null;
  return [AUDIO_NAMES[track.codec] ?? track.codec, track.channel_layout].filter(Boolean).join(" ");
}

export function Player({ entry, onClose }: { entry: Schemas["FileEntry"]; onClose: () => void }) {
  const { t } = useTranslation();
  const player = useMemo(uuid, []);
  const audio = AUDIO.test(entry.name);
  const link = useQuery({
    queryKey: ["link", entry.path],
    queryFn: () => streamLink(entry.path),
    staleTime: 60 * 60 * 1000,
  });
  const src = link.data ? `${link.data}&player=${player}` : undefined;
  const id = entry.item_id;
  const details = useQuery({
    queryKey: ["file", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}", { params: { path: { id: id! } } })),
    enabled: id != null,
  });
  const codec = undecodableAudio(details.data?.media?.info);
  const silent = codec ? t("player.silent", { codec }) : null;
  const media = useRef<HTMLVideoElement & HTMLAudioElement>(null);
  const stats = useRef<Stats>(freshStats());
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [unsupported, setUnsupported] = useState<string | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const [streamFailure, setStreamFailure] = useState<StreamFailure | null>(null);
  const [diagnostics, setDiagnostics] = useState(false);
  /** The stream probe after a source error. A reload or a new source makes its answer stale, so both abort it. */
  const probing = useRef<AbortController | null>(null);

  const note = useCallback((text: string) => {
    stats.current.errors = [...stats.current.errors.slice(-19), { at: Date.now(), text }];
  }, []);

  /**
   * Reloads the source and resumes where playback last made progress. `why` goes to the events, which stay English
   * because the export carries them; `shown` is the reason the user reads when recovery gives up.
   */
  const recover = useCallback(
    (why: string, force = false, shown = why) => {
      const el = media.current;
      const s = stats.current;
      if (!el || !src) return;
      if (!force && s.recoveries >= MAX_RECOVERIES) {
        setFailed(t("player.gave_up", { reason: shown, count: MAX_RECOVERIES }));
        return;
      }
      if (!force) s.recoveries++;
      probing.current?.abort();
      // A new attempt: a failure the last probe recorded no longer describes it.
      setStreamFailure(null);
      note(`${force ? "reload" : "recovery"}: ${why}`);
      const resume = s.lastGoodTime;
      s.stallStartedAt = null;
      el.src = `${src}&r=${Date.now()}`;
      el.load();
      el.addEventListener(
        "loadedmetadata",
        () => {
          el.currentTime = resume;
          void el.play().catch(() => undefined);
        },
        { once: true },
      );
    },
    [src, note, t],
  );

  useEffect(() => {
    const el = media.current;
    if (!el || !src) return;
    const s = stats.current;
    const now = () => performance.now();
    const direct = link.data;
    const handlers: Record<string, () => void> = {
      canplay: () => {
        if (s.startupMs == null) s.startupMs = now() - s.startedAt;
        // The stream answers now, so an earlier failed probe must not cover the player.
        setStreamFailure(null);
      },
      loadedmetadata: () => {
        if (!audio && el.videoWidth === 0 && el.videoHeight === 0)
          setUnsupported(t("player.no_video"));
      },
      seeking: () => {
        s.seeks++;
        s.seekStartedAt = now();
      },
      seeked: () => {
        if (s.seekStartedAt != null) s.lastSeekMs = now() - s.seekStartedAt;
        s.seekStartedAt = null;
      },
      waiting: () => {
        if (s.stallStartedAt == null && s.startupMs != null) {
          s.stalls++;
          s.stallStartedAt = now();
        }
      },
      playing: () => {
        if (s.stallStartedAt != null) s.stalledMs += now() - s.stallStartedAt;
        s.stallStartedAt = null;
      },
      timeupdate: () => {
        if (!el.paused && !el.seeking && el.readyState >= 3) {
          s.lastGoodTime = el.currentTime;
          s.lastProgressAt = Date.now();
        }
      },
      error: () => {
        const err = el.error;
        // The browser's message, in its own language; without one, the error code. The events keep English.
        const raw = err?.message || `media error ${err?.code ?? "?"}`;
        const message = err?.message || t("player.media_error", { code: err?.code ?? "?" });
        note(raw);
        if (err?.code === MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED && s.startupMs == null) {
          // A failed request reads the same as an unsupported format, so ask the server before blaming the format.
          const unsupported = () => setUnsupported(t("player.unsupported_format", { message }));
          if (!direct) unsupported();
          else {
            probing.current?.abort();
            const probe = new AbortController();
            probing.current = probe;
            probeStream(direct, probe.signal).then(
              (failure) => {
                // A reload, a closed player or playback that started since makes this answer stale.
                if (probe.signal.aborted || s.startupMs != null || !el.error) return;
                if (!failure) unsupported();
                else {
                  note(failure.status == null ? "stream request: no answer" : `stream request: HTTP ${failure.status}`);
                  setStreamFailure(failure);
                }
              },
              () => undefined,
            );
          }
        } else if (err?.code === MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED || err?.code === MediaError.MEDIA_ERR_DECODE) {
          setFailed(t("player.decode_stopped", { message }));
        } else {
          recover(raw, false, message);
        }
      },
    };
    for (const [name, fn] of Object.entries(handlers)) el.addEventListener(name, fn);
    const tick = window.setInterval(() => {
      if (s.stallStartedAt != null && navigator.onLine && performance.now() - s.stallStartedAt > STUCK_MS) {
        s.stalledMs += performance.now() - s.stallStartedAt;
        recover(`no data for ${STUCK_MS / 1000} s`, false, t("player.stuck", { seconds: fixed(STUCK_MS / 1000) }));
      }
      setSnap(snapshot(el, s));
    }, 1000);
    return () => {
      for (const [name, fn] of Object.entries(handlers)) el.removeEventListener(name, fn);
      window.clearInterval(tick);
      probing.current?.abort();
    };
  }, [src, link.data, audio, recover, note, t]);

  const name = entry.name;
  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="max-h-[92vh] overflow-y-auto sm:max-w-5xl">
        <DialogHeader>
          <DialogTitle className="truncate pr-6" title={name}>
            {name}
          </DialogTitle>
          <DialogDescription className="truncate font-mono text-xs" title={entry.path}>
            {entry.path}
          </DialogDescription>
        </DialogHeader>
        {link.isPending ? (
          <Loading />
        ) : link.isError ? (
          <Failure error={link.error} />
        ) : (
          <>
            {audio ? (
              <audio ref={media} src={src} controls autoPlay className="w-full" />
            ) : (
              <video
                ref={media}
                src={src}
                controls
                autoPlay
                playsInline
                className="aspect-video max-h-[calc(92vh-12rem)] w-full rounded-md bg-black"
              />
            )}
            {streamFailure ? (
              <div role="alert" className="border-warning/40 bg-warning/10 rounded-md border px-3 py-2">
                <p className="break-words">
                  {streamFailure.status == null ? (
                    t("player.stream_unreachable")
                  ) : streamFailure.detail ? (
                    <Trans
                      i18nKey="player.stream_failed_detail"
                      values={{ status: streamFailure.status, detail: streamFailure.detail }}
                      components={{ server: <span lang="en" className="font-mono text-xs" /> }}
                    />
                  ) : (
                    t("player.stream_failed", { status: streamFailure.status })
                  )}
                </p>
                <p className="text-muted-foreground mt-0.5 text-xs">{t("player.stream_failed_hint")}</p>
              </div>
            ) : (
              (unsupported || failed || silent) && (
                <div className="border-warning/40 bg-warning/10 rounded-md border px-3 py-2">
                  <p>{unsupported ?? failed ?? silent}</p>
                  <p className="text-muted-foreground mt-0.5 text-xs">{t("player.fallback")}</p>
                </div>
              )
            )}
            <div className="flex flex-wrap items-center gap-2">
              <Button variant={diagnostics ? "secondary" : "outline"} size="sm" onClick={() => setDiagnostics((d) => !d)}>
                <Activity />
                {t("player.diagnostics")}
              </Button>
              <Button variant="outline" size="sm" asChild>
                <a href={link.data} target="_blank" rel="noreferrer">
                  <ExternalLink />
                  {t("player.open_direct")}
                </a>
              </Button>
              <Button variant="outline" size="sm" asChild>
                <a href={link.data} download={name}>
                  <Download />
                  {t("player.download")}
                </a>
              </Button>
              <Button variant="outline" size="sm" onClick={() => void copyStreamLink(entry.path)}>
                <Copy />
                {t("player.copy_link")}
              </Button>
              <Button variant="ghost" size="sm" onClick={() => recover("manual", true)} title={t("player.reload_hint")}>
                <RotateCcw />
                {t("player.reload")}
              </Button>
              {entry.size != null && <span className="text-muted-foreground ml-auto tabular-nums">{bytes(entry.size)}</span>}
            </div>
            {diagnostics && snap && (
              <Diagnostics player={player} snap={snap} reload={() => recover("tracing", true)} fileName={name} />
            )}
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="truncate text-right tabular-nums">{children}</dd>
    </>
  );
}

function Section({ title, children, aside }: { title: string; children: ReactNode; aside?: ReactNode }) {
  return (
    <section className="rounded-md border p-3">
      <div className="mb-2 flex items-center justify-between">
        <h3 className="text-muted-foreground text-xs font-medium tracking-wide uppercase">{title}</h3>
        {aside}
      </div>
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-xs">{children}</dl>
    </section>
  );
}

type Served = { at: number; served: number };

function Diagnostics({
  player,
  snap,
  reload,
  fileName,
}: {
  player: string;
  snap: Snapshot;
  reload: () => void;
  fileName: string;
}) {
  // Every read this player opened stays here after it closes, for totals.
  const seen = useRef(new Map<number, Schemas["ReadView"]>());
  const samples = useRef<Served[]>([]);
  const reads = useQuery({
    queryKey: ["reads", player],
    queryFn: async () => {
      const open = await body(api.GET("/api/v1/reads", { params: { query: { player } } }));
      for (const r of open) seen.current.set(r.id, r);
      return open;
    },
    refetchInterval: 1000,
  });
  const all = [...seen.current.values()];
  const current = reads.data?.at(-1) ?? all.at(-1);
  const served = all.reduce((sum, r) => sum + r.served, 0);
  const now = Date.now();
  const at = reads.dataUpdatedAt;
  if (reads.isSuccess && samples.current.at(-1)?.at !== at)
    samples.current = [...samples.current.filter((s) => at - s.at < 5000), { at, served }];
  const [first, last] = [samples.current[0], samples.current.at(-1)];
  const throughput = first && last && last.at > first.at ? ((last.served - first.served) * 1000) / (last.at - first.at) : 0;
  // While nothing renews them, the bytes stand still and a speed would be made up.
  const old = useOutdated() || reads.isError;
  const stalls = all.reduce((sum, r) => sum + r.stalls, 0);
  const stallMs = all.reduce((sum, r) => sum + r.stall_ms, 0);

  const traced = all.filter((r) => r.traced).at(-1);
  const trace = useQuery({
    queryKey: ["trace", traced?.id],
    enabled: traced != null,
    queryFn: async () =>
      parse(await body(api.GET("/api/v1/traces/{id}", { params: { path: { id: traced!.id } }, parseAs: "text" }))),
    refetchInterval: traced?.closed_at == null ? 3000 : false,
  });
  const startTrace = useMutation({
    mutationFn: () => body(api.PUT("/api/v1/tracing", { body: { minutes: 15 } })),
    onSuccess: reload,
  });

  const { t } = useTranslation();
  const exportBundle = async () => {
    const ext = fileName.includes(".") ? fileName.slice(fileName.lastIndexOf(".")) : "";
    let traceExport: string | null = null;
    if (traced) {
      const res = await fetch(`/api/v1/traces/${traced.id}/export`);
      if (res.ok) traceExport = await res.text();
    }
    const bundle = {
      file: `<file>${ext}`,
      userAgent: navigator.userAgent,
      browser: snap,
      reads: all.map((r) => ({ ...r, path: `<file>${ext}`, client: "<redacted>" })),
      trace: traceExport,
    };
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([JSON.stringify(bundle, null, 2)], { type: "application/json" }));
    a.download = `player-${player.slice(0, 8)}.json`;
    a.click();
    URL.revokeObjectURL(a.href);
  };

  const s = snap;
  const ready = READY[s.readyState];
  const network = NETWORK[s.networkState];
  return (
    <div className="space-y-3">
      <NotRefreshed query={reads} modal />
      <div className="grid gap-3 md:grid-cols-2">
        <Section title={t("player.section.player")}>
          <Row label={t("player.row.status")}>
            {s.paused
              ? t("player.status.paused")
              : s.seeking
                ? t("player.status.seeking")
                : s.stallStartedAt != null
                  ? t("player.status.waiting")
                  : t("player.status.playing")}
          </Row>
          <Row label={t("player.row.startup")}>{s.startupMs == null ? "–" : `${fixed(Math.round(s.startupMs))} ms`}</Row>
          <Row label={t("player.row.position")}>
            {timecode(s.position)} / {timecode(s.duration)}
          </Row>
          <Row label={t("player.row.buffer_ahead")}>{fixed(s.bufferAhead, 1)} s</Row>
          <Row label={t("player.row.buffered")}>{s.buffered.map(([a, b]) => `${timecode(a)}–${timecode(b)}`).join(", ") || "–"}</Row>
          <Row label={t("player.row.ready_state")}>{ready ? t(ready) : s.readyState}</Row>
          <Row label={t("player.row.network_state")}>{network ? t(network) : s.networkState}</Row>
          {s.width > 0 && (
            <Row label={t("player.row.resolution")}>
              {s.width}×{s.height}
            </Row>
          )}
          <Row label={t("player.row.playback_rate")}>{fixed(s.rate, 3, true)}×</Row>
          <Row label={t("player.row.seeks")}>
            {num(s.seeks)}
            {s.lastSeekMs != null && <> · {t("player.last_seek", { time: `${fixed(Math.round(s.lastSeekMs))} ms` })}</>}
          </Row>
          <Row label={t("player.row.stalls")}>
            {num(s.stalls)} · {seconds(s.stalledMs)}
          </Row>
          {s.dropped != null && (
            <Row label={t("player.row.dropped_frames")}>
              {num(s.dropped)} / {num(s.total ?? 0)}
            </Row>
          )}
          <Row label={t("player.row.last_progress")}>
            {s.lastProgressAt ? t("player.seconds_ago", { seconds: fixed(Math.round((now - s.lastProgressAt) / 1000)) }) : "–"}
          </Row>
          <Row label={t("player.row.recoveries")}>
            {num(s.recoveries)} / {num(MAX_RECOVERIES)}
          </Row>
          <Row label={t("player.row.online_visible")}>
            {s.online ? t("player.yes") : t("player.no")} · {s.visible ? t("player.yes") : t("player.no")}
          </Row>
        </Section>
        <Section
          title={t("player.section.server")}
          aside={
            <Button
              variant="ghost"
              size="xs"
              title={t("player.copy_session")}
              onClick={() =>
                void copyText(player)
                  .then(() => toast.success(t("player.session_copied")))
                  .catch((e: Error) => toast.error(e.message))
              }
            >
              <Copy />
              {player.slice(0, 8)}
            </Button>
          }
        >
          {!reads.data && reads.error ? (
            <Row label={t("player.row.error")}>
              <span lang="en">{reads.error.message}</span>
            </Row>
          ) : !current ? (
            <Row label={t("player.row.read")}>{t("player.none_open")}</Row>
          ) : (
            <>
              <Row label={t("player.row.read")}>
                {current.closed_at != null ? t("player.read_closed", { id: current.id }) : `#${current.id}`}
              </Row>
              <Row label={t("player.row.offset")}>
                {bytes(current.position)} / {bytes(current.size)}
              </Row>
              <Row label={t("player.row.served")}>{bytes(served)}</Row>
              <Row label={t("player.row.rate")}>{old ? "–" : rate(throughput)}</Row>
              <Row label={t("player.row.first_byte")}>{current.first_byte_ms == null ? "–" : `${fixed(current.first_byte_ms)} ms`}</Row>
              <Row label={t("player.row.stalls")}>
                {num(stalls)} · {seconds(stallMs)}
              </Row>
              <Row label={t("player.row.seeks")}>{num(all.reduce((sum, r) => sum + r.seeks, 0))}</Row>
              <Row label={t("player.row.reads_opened")}>{num(all.length)}</Row>
              <Row label={t("player.row.traced")}>{traced ? `#${traced.id}` : t("player.no")}</Row>
            </>
          )}
        </Section>
      </div>
      {s.errors.length > 0 && (
        <section className="rounded-md border p-3">
          <h3 className="text-muted-foreground mb-2 text-xs font-medium tracking-wide uppercase">{t("player.events")}</h3>
          {/* Diagnostics for a bug report, which the export carries, so they stay English. */}
          <ul lang="en" className="space-y-1 text-xs">
            {s.errors.map((e) => (
              <li key={e.at + e.text} className="flex gap-3">
                <span className="text-muted-foreground shrink-0 tabular-nums">{time(e.at)}</span>
                <span className="min-w-0 break-words">{e.text}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
      <div className="flex flex-wrap items-center gap-2">
        <Button
          variant="outline"
          size="sm"
          disabled={startTrace.isPending}
          onClick={() => startTrace.mutate()}
          title={t("player.trace_hint")}
        >
          <Activity />
          {traced ? t("player.trace_again") : t("player.trace")}
        </Button>
        <Button variant="outline" size="sm" onClick={() => void exportBundle()} title={t("player.export_hint")}>
          <FileDown />
          {t("player.export")}
        </Button>
        {startTrace.isError && (
          <span lang="en" className="text-destructive text-xs">
            {startTrace.error.message}
          </span>
        )}
      </div>
      {traced && (
        <div className={cn("rounded-md border p-3", trace.isFetching && "opacity-90")}>
          <NotRefreshed query={trace} className="mb-3" />
          {trace.isPending ? <Loading /> : !trace.data ? <Failure error={trace.error} /> : <TraceBody {...trace.data} />}
        </div>
      )}
    </div>
  );
}
