import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Pin, PinOff } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link } from "react-router";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { api, body, type Schemas } from "./api/client";
import { bytes, fixed, stamp } from "./format";
import type { MessageKey } from "./i18n";
import { Failure, Loading, PAGE, Pager, Panel, Status, pageWithin } from "./ui";

const labels: Record<Schemas["PinState"], MessageKey> = {
  unpinned: "pins.unpinned",
  queued: "pins.queued",
  pinning: "pins.pinning",
  pinned: "pins.pinned",
  failed: "pins.failed",
};

export function PinBadge({ state }: { state: Schemas["PinState"] }) {
  const { t } = useTranslation();
  return (
    <Status compact tone={state === "failed" ? "warning" : state === "pinned" ? "success" : "muted"}>
      {t(labels[state])}
    </Status>
  );
}

const DAY = 86400;

export function FilePin({ id }: { id: string }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [period, setPeriod] = useState("forever");
  const [custom, setCustom] = useState("7");
  const query = useQuery({
    queryKey: ["pins", "file", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}/pin", { params: { path: { id } } })),
    refetchInterval: (q) => q.state.data?.state === "pinning" || q.state.data?.state === "queued" ? 2000 : 10000,
  });
  const change = useMutation({
    mutationFn: async ({ source, seconds, remove }: { source: string; seconds?: number; remove?: boolean }) => {
      const params = { path: { id }, query: { source } };
      if (remove) await body(api.DELETE("/api/v1/files/{id}/pin", { params }));
      else await body(api.PUT("/api/v1/files/{id}/pin", { params, body: seconds == null ? {} : { ttl_seconds: seconds } }));
    },
    onSuccess: () => Promise.all(
      ["pins", "files", "file", "status"].map((key) => client.invalidateQueries({ queryKey: [key] })),
    ),
  });
  const value = query.data;
  const days = Number(period === "custom" ? custom : period);
  const forever = period === "forever";
  const valid = forever || (Number.isSafeInteger(days) && days > 0 && days <= 36500);
  const manual = value?.sources.some((s) => s.name === "manual");
  const busy = change.isPending;
  return (
    <section className="grid gap-2 rounded-lg border p-3 text-sm">
      <div className="flex flex-wrap items-center gap-2">
        <h3 className="font-medium">{t("pins.title")}</h3>
        {value && <PinBadge state={value.state} />}
        {value?.state === "pinning" && value.segments_total > 0 && (
          <span className="text-muted-foreground tabular-nums" aria-live="polite">
            {t("pins.progress", { percent: fixed(Math.floor(value.segments_ready * 100 / value.segments_total)) })}
          </span>
        )}
      </div>
      {query.isPending && <Loading />}
      {query.isError && <div lang="en"><Failure error={query.error} /></div>}
      {value && (
        <>
          <p className="text-muted-foreground">{t("pins.hint")}</p>
          {value.reason && <p className="text-warning-text break-words" lang="en" role="alert">{value.reason}</p>}
          {value.sources.map((s) => (
            <div key={s.name} className="flex flex-wrap items-center gap-2">
              <div className="min-w-0 flex-1 break-words">
                <span className="font-medium">{s.name === "manual" ? t("pins.manual") : s.name}</span>
                <p className="text-muted-foreground text-xs">
                  {s.expires_at == null ? t("pins.forever") : t("pins.expires", { date: stamp(s.expires_at) })}
                </p>
              </div>
              {value.state === "failed" && (
                <Button size="sm" variant="outline" disabled={busy} onClick={() => change.mutate({
                  source: s.name, seconds: s.expires_at == null ? undefined : Math.max(1, Math.ceil((s.expires_at - Date.now()) / 1000)),
                })}>{t("pins.retry")}</Button>
              )}
              <Button size="sm" variant="outline" disabled={busy} onClick={() => change.mutate({ source: s.name, remove: true })}>
                <PinOff />{t("pins.unpin")}
              </Button>
            </div>
          ))}
          {!manual && (
            <div className="grid gap-1.5">
              {/* The days field sits between the duration and the button, so Tab reaches the value before the action. */}
              <div className="flex flex-wrap items-center gap-2">
                <Select disabled={busy} value={period} onValueChange={(p) => { change.reset(); setPeriod(p); }}>
                  <SelectTrigger aria-label={t("pins.duration")}><SelectValue /></SelectTrigger>
                  <SelectContent>
                    <SelectItem value="forever">{t("pins.forever")}</SelectItem>
                    <SelectItem value="1">{t("pins.days", { count: 1 })}</SelectItem>
                    <SelectItem value="7">{t("pins.days", { count: 7 })}</SelectItem>
                    <SelectItem value="30">{t("pins.days", { count: 30 })}</SelectItem>
                    <SelectItem value="custom">{t("pins.custom")}</SelectItem>
                  </SelectContent>
                </Select>
                {period === "custom" && (
                  <span className="flex items-center gap-2">
                    <Input id={`pin-days-${id}`} type="number" className="w-24" min={1} max={36500} value={custom} disabled={busy}
                      aria-label={t("pins.custom_days")}
                      aria-invalid={valid ? undefined : true}
                      aria-describedby={valid ? undefined : `pin-days-${id}-error`}
                      onChange={(e) => { change.reset(); setCustom(e.target.value); }} />
                    <span aria-hidden>{t("pins.unit")}</span>
                  </span>
                )}
                <Button size="sm" variant="outline" disabled={!valid || busy} onClick={() => change.mutate({ source: "manual", seconds: forever ? undefined : days * DAY })}>
                  <Pin />{value.sources.length ? t("pins.keep") : t("pins.pin")}
                </Button>
              </div>
              {period === "custom" && !valid && (
                <p id={`pin-days-${id}-error`} className="text-destructive text-xs">{t("pins.invalid")}</p>
              )}
            </div>
          )}
        </>
      )}
      {change.isError && (
        <div role="alert" className="space-y-1">
          <div lang="en"><Failure error={change.error} /></div>
          <Link className="text-primary inline-flex min-h-6 items-center underline" to="/settings/performance">{t("pins.settings")}</Link>
        </div>
      )}
    </section>
  );
}

export function PinList({ cache }: { cache: Schemas["DiskCacheStatus"] }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [offset, setOffset] = useState(0);
  const page = useQuery({
    queryKey: ["pins", "page", offset],
    queryFn: () => body(api.GET("/api/v1/pins", { params: { query: { limit: PAGE, offset } } })),
    enabled: open,
    refetchInterval: 5000,
  });
  // Expiry can empty the current page; once a response settles, show the last page that has pins.
  const data = page.data;
  const settled = !page.isFetching;
  useEffect(() => {
    if (data && settled) setOffset((current) => pageWithin(current, data.total));
  }, [data, settled]);
  return (
    <div className="mt-2 flex flex-wrap items-center justify-between gap-2">
      {!cache.reason && (
        <span className="text-muted-foreground text-xs tabular-nums">
          {t("pins.space", { protected: bytes(cache.protected_bytes), reserved: bytes(Math.max(0, cache.committed_bytes - cache.protected_bytes)), available: bytes(cache.available_bytes) })}
        </span>
      )}
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogTrigger asChild>
          <Button size="sm" variant="outline" onClick={() => setOffset(0)}>
            <Pin />{t("pins.manage")}
          </Button>
        </DialogTrigger>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t("pins.manage")}</DialogTitle>
            <DialogDescription>{t("pins.list_hint")}</DialogDescription>
          </DialogHeader>
          {page.isPending && <Loading />}
          {page.isError && <div lang="en"><Failure error={page.error} /></div>}
          {data && (
            <>
              {!data.entries.length && <p className="text-muted-foreground">{t("pins.empty")}</p>}
              {data.entries.length > 0 && (
                <Panel className="max-h-[50dvh] overflow-y-auto">
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>{t("pins.file")}</TableHead>
                        <TableHead className="w-28">{t("pins.state")}</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {data.entries.map((pin) => (
                        <TableRow key={pin.item_id}>
                          <TableCell className="w-full max-w-0 whitespace-normal">
                            <Link to={`/explorer?item=${pin.item_id}`} className="block min-h-6 w-fit max-w-full py-0.5 font-mono break-words hover:underline">{pin.path}</Link>
                          </TableCell>
                          <TableCell className="w-28"><PinBadge state={pin.state} /></TableCell>
                        </TableRow>
                      ))}
                    </TableBody>
                  </Table>
                </Panel>
              )}
            </>
          )}
          <Pager offset={offset} more={data != null && offset + PAGE < data.total} onChange={setOffset} />
        </DialogContent>
      </Dialog>
    </div>
  );
}
