import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { LogicalSize } from "@tauri-apps/api/window";
import { CircleCheck, ExternalLink, FolderOpen, ListVideo, Pause, Play, RotateCcw } from "lucide-react";
import { api, describeError, Download, fmtBytes, fmtEta, fmtSpeed, joinPath, percent, phaseText, Progress as P, Settings, thisWindow } from "../api";
import { FileIcon } from "../categories";
import { useStored } from "../components/DownloadTable";
import { FixSteps, isLink, useNewLink } from "../components/FixLink";
import { useEndShown } from "../components/SaveAs";
import { Button, Check, ProgressBar, SegmentBar } from "../components/ui";

/** Must match PROGRESS in windows.rs. */
const WIDTH = 560;
const HEIGHT = { details: 430, short: 268, complete: 316 };

/** A download's own window: how it goes, and in the end where it is. `finished`: it was done before this opened ("Properties"). */
export default function Progress({ id, finished }: { id: number; finished: boolean }) {
  const [d, setD] = useState<Download | null>(null);
  const [p, setP] = useState<P | null>(null);
  const [settings, setSettings] = useState<Settings | null>(null);
  const [details, setDetails] = useStored("details", true);
  const [trouble, setTrouble] = useState<string | null>(null);
  const win = thisWindow();

  useEffect(() => {
    api.settings().then(setSettings);
    const un = [
      listen<P>("progress", (e) => e.payload.id === id && setP(e.payload)),
      listen<Download>("download-updated", (e) => e.payload.id === id && setD(e.payload)),
      listen<number>("download-removed", (e) => e.payload === id && win.close()),
    ];
    // Read the download only once listening: a quick one can finish while
    // this window loads, and its "done" event must not fall in between.
    Promise.all(un).then(() => api.get(id).then((d) => (d ? setD(d) : win.close())));
    return () => un.forEach((x) => x.then((f) => f()));
  }, [id, win]);

  // The record decides whether it's running: it's updated last when a
  // transfer ends. A late progress event must not leave this window at 96%.
  const running = d?.status === "downloading";
  const status = d?.status;
  useEffect(() => {
    if (!running) return;
    const t = window.setInterval(() => api.get(id).then((r) => r && r.status !== "downloading" && setD(r)), 2000);
    return () => window.clearInterval(t);
  }, [id, running]);
  useEffect(() => {
    if (status === "completed" && settings && !settings.showCompleteDialog && !finished) win.close();
  }, [status, settings, finished, win]);

  const failed = status === "failed";
  const fixable = failed && d?.kind === "http" && describeError(d.error).action === "fix-link";
  const height = status === "completed" ? HEIGHT.complete : fixable || (details && !failed) ? HEIGHT.details : HEIGHT.short;
  useEffect(() => {
    if (d) win.setSize(new LogicalSize(WIDTH, height)).catch(() => {});
  }, [!d, height]); // eslint-disable-line react-hooks/exhaustive-deps

  const live = running ? p : null;
  const downloaded = live?.downloaded ?? d?.downloaded ?? 0;
  const total = live?.total ?? d?.size ?? null;
  const pc = percent(downloaded, total);
  const connecting = running && (!p || p.status === "probing");
  useEffect(() => {
    if (d) win.setTitle(status === "completed" ? "Download complete" : pc != null ? `${pc.toFixed(0)}% ${d.fileName}` : d.fileName).catch(() => {});
  }, [d, pc?.toFixed(0), status, win]); // eslint-disable-line react-hooks/exhaustive-deps

  if (!d) return <div className="h-full bg-bg" />;
  const act = (f: () => Promise<unknown>) => () => f().catch((e) => setTrouble(String(e)));
  if (status === "completed") return <Complete d={d} />;

  const err = failed ? describeError(d.error) : null;
  const says = failed
    ? err!.text
    : running
      ? p?.phase
        ? phaseText(p.phase)
        : connecting
          ? "Connecting…"
          : "Receiving data…"
      : status === "queued"
        ? d.queueId != null
          ? "Waiting in the queue"
          : "Waiting for other downloads to finish"
        : "Stopped";
  const receiving = running && !connecting && !p?.phase;
  const segments = live?.segments ?? [];

  return (
    <div className="h-full flex flex-col bg-bg px-3 pt-3 pb-2.5 gap-2.5" onKeyDown={(e) => e.key === "Escape" && win.close()}>
      <div className="bg-surface border border-line-strong rounded-xl px-3 py-2">
        <div className="flex items-center gap-2 pb-1.5 mb-1.5 border-b border-line">
          <FileIcon categoryKey={d.category} />
          <span className="font-semibold truncate flex-1" title={d.fileName}>{d.fileName}</span>
        </div>
        <dl className="grid grid-cols-[130px_1fr] gap-y-[3px]">
          <Line label="Status" className={failed ? "text-danger font-medium whitespace-normal" : running ? "text-accent" : "text-warn"}>{says}</Line>
          <Line label="File size">{fmtBytes(total) || (receiving ? "The site doesn't say" : "")}</Line>
          <Line label="Downloaded">{fmtBytes(downloaded)}{pc != null && ` (${pc.toFixed(2)}%)`}</Line>
          {!failed && <Line label="Transfer rate">{receiving && fmtSpeed(p?.speed ?? 0)}</Line>}
          {!failed && <Line label="Time left">{receiving && fmtEta(p?.etaSecs)}</Line>}
          <Line label="Can be resumed">{d.kind === "video" || d.resumable ? "Yes" : connecting ? "" : "No"}</Line>
        </dl>
      </div>
      <ProgressBar value={connecting || (running && p?.phase) ? null : (pc ?? (running ? null : 0))} height={16} tone={failed ? "danger" : running ? "accent" : "warn"} square />

      <div className="flex items-center gap-2">
        {!failed && (
          <Button size="sm" aria-expanded={details} onClick={() => setDetails(!details)}>{details ? "<< Hide details" : "Show details >>"}</Button>
        )}
        <span className="flex-1 truncate text-danger">{trouble}</span>
        {running ? (
          <Button className="w-[92px]" icon={Pause} onClick={act(() => api.pause(id))}>Pause</Button>
        ) : (
          <>
            {failed && d.kind === "video" && <Button icon={ListVideo} onClick={act(() => api.videoOptions(id))}>More options…</Button>}
            {!fixable && (
              <Button variant="primary" icon={failed ? RotateCcw : Play} autoFocus onClick={act(() => api.start(id))}>{failed ? "Try again" : status === "queued" ? "Start now" : "Resume"}</Button>
            )}
          </>
        )}
        <Button
          className="w-[84px]"
          title={running ? "Stops the download. It stays in the list, to resume later." : undefined}
          onClick={act(async () => {
            if (running) await api.pause(id);
            await win.close();
          })}
        >
          {running ? "Cancel" : "Close"}
        </Button>
      </div>

      {fixable && <Fix d={d} onError={setTrouble} />}
      {failed && err?.action === "settings" && <p className="text-muted">Options → Videos shows how to get it.</p>}
      {!failed && details && (
        <div className="flex-1 min-h-0 flex flex-col gap-1.5">
          <div className="text-[12px] text-muted">Progress of each connection</div>
          <SegmentBar segments={segments} total={total} idle={!running} />
          <div className="flex-1 min-h-0 overflow-auto bg-surface border border-line-strong rounded-xl text-[12px]">
            <div className="sticky top-0 grid grid-cols-[44px_130px_1fr] px-2.5 h-6 items-center bg-surface-2 border-b border-line text-muted">
              <span>N.</span>
              <span>Downloaded</span>
              <span>Info</span>
            </div>
            {receiving && d.kind === "video" && segments.length === 0 && <p className="px-2.5 py-2 text-muted">The video tool (yt-dlp) fetches this one, and doesn't say how many connections it uses.</p>}
            {segments.map((s, i) => (
              <div key={i} className="grid grid-cols-[44px_130px_1fr] px-2.5 h-[21px] items-center tabular-nums">
                <span className="text-faint">{i + 1}</span>
                <span>{fmtBytes(s.pos - s.start)}</span>
                <span className="text-muted">{s.pos >= s.end ? "Finished" : "Receiving data…"}</span>
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function Line({ label, className, children }: { label: string; className?: string; children?: React.ReactNode }) {
  return (
    <>
      <dt className="text-muted">{label}</dt>
      <dd className={`tabular-nums truncate min-h-[18px] ${className ?? ""}`}>{children}</dd>
    </>
  );
}

/** The link expired: get a new one and carry on. */
function Fix({ d, onError }: { d: Download; onError: (e: string) => void }) {
  const [url, setUrl] = useNewLink(d);
  const go = async () => {
    try {
      await api.refreshAddress(d.id, url.trim());
      await api.start(d.id);
    } catch (e) {
      onError(String(e));
    }
  };
  return (
    <div className="bg-surface border border-line-strong rounded-xl px-3 py-2.5">
      <div className="font-semibold mb-1.5">Get a new link; what's downloaded is kept</div>
      <FixSteps item={d} url={url} onUrl={setUrl} onError={onError} />
      <Button variant="primary" className="mt-2.5" disabled={!isLink(url.trim())} onClick={go}>Use it and resume</Button>
    </div>
  );
}

function Complete({ d }: { d: Download }) {
  const win = thisWindow();
  const [trouble, setTrouble] = useState<string | null>(null);
  // For the next download: this window stays, so that the file can be opened.
  const [hide, setHide] = useState(false);
  const setNext = (hide: boolean) => {
    setHide(hide);
    api.settings().then((s) => api.saveSettings({ ...s, showCompleteDialog: !hide })).catch((e) => setTrouble(String(e)));
  };
  useEffect(() => void api.settings().then((s) => setHide(!s.showCompleteDialog)), []);
  const act = (f: () => Promise<unknown>) => () => f().then(() => win.close(), (e) => setTrouble(String(e)));
  const path = joinPath(d.destDir, d.fileName);
  const pathBox = useEndShown(path);
  const box = "w-full h-8 px-2.5 rounded-lg border border-line-strong bg-surface outline-none select-text";
  return (
    <div className="h-full flex flex-col bg-bg px-4 pt-4 pb-3" onKeyDown={(e) => e.key === "Escape" && win.close()}>
      <div className="flex items-center gap-3">
        <span className="size-11 shrink-0 rounded-full bg-ok-soft text-ok grid place-items-center">
          <CircleCheck size={26} />
        </span>
        <div className="min-w-0">
          <div className="text-[17px] font-semibold font-[family-name:var(--font-display)]">Download complete</div>
          <div className="text-muted tabular-nums">Downloaded {fmtBytes(d.size ?? d.downloaded)}{d.size != null && ` (${d.size.toLocaleString()} bytes)`}</div>
        </div>
      </div>
      <label className="block mt-4">
        <span className="block text-muted mb-1">Address</span>
        <input readOnly className={box} value={d.url} onFocus={(e) => e.target.select()} />
      </label>
      <label className="block mt-2.5">
        <span className="block text-muted mb-1">The file is saved as</span>
        <input ref={pathBox} readOnly className={box} value={path} title={path} onFocus={(e) => e.target.select()} />
      </label>
      {d.error && <p className="mt-2.5 text-danger">{d.error}</p>}
      {trouble && <p className="mt-2.5 text-danger">{trouble}</p>}
      <div className="mt-auto pt-3 flex items-center gap-2">
        <Button variant="primary" icon={ExternalLink} autoFocus onClick={act(() => api.openFile(d.id))}>Open</Button>
        <Button icon={FolderOpen} onClick={act(() => api.openFolder(d.id))}>Open folder</Button>
        <Button className="ml-auto w-[84px]" onClick={() => win.close()}>Close</Button>
      </div>
      <div className="mt-2">
        <Check checked={hide} onChange={setNext} label="Don't show this window when a download completes" />
      </div>
    </div>
  );
}
