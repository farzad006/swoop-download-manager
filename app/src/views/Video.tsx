import { useEffect, useState } from "react";
import { FileVideo, Film, Loader2, Lock, Music, RotateCcw, TriangleAlert } from "lucide-react";
import { api, fmtBytes, joinPath, MAIN_QUEUE, MediaStream, VideoCapture, VideoInfoResult, thisWindow } from "../api";
import { SaveAs, splitPath } from "../components/SaveAs";
import { Button } from "../components/ui";

function safeName(s: string) {
  return s.trim().replace(/[<>:"/\\|?*\u0000-\u001f]/g, "_").slice(0, 150).replace(/[. ]+$/, "") || "video";
}

function fileNameOf(url: string) {
  try {
    return decodeURIComponent(new URL(url).pathname.split("/").pop() || url);
  } catch {
    return url;
  }
}
const extOf = (url: string) => fileNameOf(url).match(/\.(mp4|webm|mkv|mov|m4v|flv|3gp|ts|mp3|m4a|ogg)$/i)?.[1]?.toLowerCase() ?? "mp4";

/** Whole video files from the page, without the short hover previews many
 *  video sites play (they're small); the one its player shows comes first. */
export function likelyVideos(streams: MediaStream[], max = 8): MediaStream[] {
  const files = streams.filter((s) => s.kind === "file" && (s.playing || s.size == null || s.size >= 2_000_000));
  return files.sort((a, b) => Number(!!b.playing) - Number(!!a.playing)).slice(0, max);
}

interface Row {
  key: string;
  label: string;
  ext: string;
  size: string;
  /** A file on the page, not a quality of its video. */
  file?: string;
}

/** What can be asked for before it's known what there is: that quality, or the next lower one. */
const ANY: [string, string][] = [
  ["best", "Best quality"],
  ["h1080", "1080p"],
  ["h720", "720p"],
  ["h480", "480p"],
  ["h360", "360p"],
  ["audio", "Audio only (MP3)"],
];

/** "Download video": every quality of a page's video, and the video files on the page. */
export default function Video({ token }: { token: string }) {
  const [cap, setCap] = useState<VideoCapture | null>(null);
  const [res, setRes] = useState<VideoInfoResult | null>(null);
  const [picked, setPicked] = useState<string | null>(null);
  const [usual, setUsual] = useState("h1080");
  const [dirs, setDirs] = useState<Record<string, string>>({});
  const [path, setPath] = useState<string | null>(null);
  const [trouble, setTrouble] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const win = thisWindow();

  const look = () => {
    setRes(null);
    setTrouble(null);
    api.videoInfo(token).then(setRes, (e) => setRes({ info: null, sourceUrl: null, error: String(e), title: null, pageUrl: "", streams: [] }));
  };
  useEffect(() => {
    api.pending(token).then((p) => p.type === "video" && setCap(p)).catch(() => {});
    api.settings().then((s) => /^(best|audio|h\d+)$/.test(s.videoClickAction) && setUsual(s.videoClickAction));
    for (const ext of ["mp4", "mp3"]) api.placement(`x.${ext}`).then((p) => setDirs((d) => ({ ...d, [ext]: p.destDir })));
    look();
  }, [token]); // eslint-disable-line react-hooks/exhaustive-deps

  const info = res?.info;
  const locked = !!res?.error?.includes("DRM");
  const size = (n: number | null | undefined, approx?: boolean) => (n ? `${approx ? "≈ " : ""}${fmtBytes(n)}` : "");
  const qualities: Row[] = info
    ? info.choices.filter((c) => c.id !== "best" || info.choices.length <= 2).map((c) => ({ key: c.id, label: c.label, ext: c.ext ?? (c.id === "audio" ? "mp3" : "mp4"), size: size(c.size, c.approx) }))
    : res
      ? []
      : ANY.map(([key, label]) => ({ key, label, ext: key === "audio" ? "mp3" : "mp4", size: "" }));
  const files: Row[] = locked
    ? []
    : likelyVideos(res?.streams ?? cap?.streams ?? []).map((s) => ({ key: s.url, label: s.playing ? "The file this page is playing" : fileNameOf(s.url), ext: extOf(s.url), size: size(s.size), file: s.url }));
  const rows = [...qualities, ...files];

  // The usual quality or the next lower one there is; a page that couldn't be read leaves its files.
  const height = (key: string) => (key === "best" ? 99999 : Number(key.slice(1)) || 0);
  const first = qualities.find((r) => r.key === usual) ?? qualities.find((r) => /^h\d/.test(r.key) && height(r.key) <= height(usual)) ?? qualities[0] ?? files[0];
  const row = rows.find((r) => r.key === picked) ?? first;

  const title = info?.title ?? res?.title ?? cap?.title ?? "";
  const known = title || !row?.file ? title : fileNameOf(row.file).replace(/\.\w+$/, "");
  const dir = dirs[row?.ext === "mp3" || row?.ext === "m4a" || row?.ext === "ogg" ? "mp3" : "mp4"] ?? "";
  // What was typed stays; only its ending follows the quality.
  const shown = row ? (path == null ? joinPath(dir, `${safeName(known)}.${row.ext}`) : path.replace(/\.(mp4|webm|mkv|mov|m4v|flv|3gp|ts|mp3|m4a|ogg)$/i, `.${row.ext}`)) : "";

  const cancel = async () => {
    await api.closePending(token);
    await win.close();
  };
  const go = async (start: boolean) => {
    const [destDir, fileName] = splitPath(shown);
    if (!row || !fileName) return;
    setBusy(true);
    try {
      if (row.file) await api.addStreamDirect({ token, url: row.file, fileName, destDir, start });
      else await api.addVideo({ token, sourceUrl: res?.sourceUrl ?? null, choice: row.key, fileName, destDir, start, queueId: start ? null : MAIN_QUEUE });
      await cancel();
    } catch (e) {
      setTrouble(String(e));
      setBusy(false);
    }
  };

  const minutes = info?.duration ? `${Math.floor(info.duration / 60)}:${String(Math.round(info.duration % 60)).padStart(2, "0")}` : "";
  let site = "";
  try {
    site = new URL(info?.webpageUrl ?? cap?.pageUrl ?? "").hostname.replace(/^www\./, "");
  } catch {
    /* not known yet */
  }

  if (locked) {
    return (
      <div className="h-full flex flex-col bg-bg" onKeyDown={(e) => e.key === "Escape" && cancel()}>
        <div className="flex-1 grid place-items-center px-10 text-center">
          <div>
            <span className="size-16 mx-auto mb-4 rounded-full bg-danger-soft text-danger grid place-items-center">
              <Lock size={30} />
            </span>
            <div className="text-[17px] font-semibold font-[family-name:var(--font-display)]">This video can't be downloaded</div>
            <p className="text-muted mt-1.5">{res?.error}</p>
          </div>
        </div>
        <div className="flex justify-end px-4 py-3 border-t border-line-strong bg-surface-2">
          <Button autoFocus className="w-[84px]" onClick={cancel}>Close</Button>
        </div>
      </div>
    );
  }

  const list = (rows: Row[]) =>
    rows.map((r) => (
      <label key={r.key} className={`flex items-center gap-2.5 h-[30px] px-3 border-b border-line last:border-0 ${row?.key === r.key ? "bg-selected" : "hover:bg-hover"}`} onDoubleClick={() => go(true)}>
        <input type="radio" name="what" className="accent-[var(--color-accent)]" checked={row?.key === r.key} onChange={() => setPicked(r.key)} />
        {r.file ? <FileVideo size={15} className="shrink-0 text-sky-500" /> : r.key === "audio" ? <Music size={15} className="shrink-0 text-violet-500" /> : <Film size={15} className="shrink-0 text-rose-500" />}
        <span className="flex-1 truncate" title={r.file}>{r.label}</span>
        <span className="w-12 text-muted uppercase text-[12px]">{r.ext}</span>
        <span className="w-20 text-right tabular-nums">{r.size}</span>
      </label>
    ));

  return (
    <form
      className="h-full flex flex-col bg-bg"
      onKeyDown={(e) => e.key === "Escape" && cancel()}
      onSubmit={(e) => {
        e.preventDefault();
        go(true);
      }}
    >
      <div className="flex gap-3.5 px-4 pt-4 pb-3 items-center">
        {info?.thumbnail ? (
          <img src={info.thumbnail} alt="" referrerPolicy="no-referrer" className="w-[128px] h-[72px] object-cover rounded-lg border border-line-strong shrink-0 bg-sunken" />
        ) : (
          <span className="w-[128px] h-[72px] rounded-lg bg-sunken text-faint grid place-items-center shrink-0"><Film size={28} /></span>
        )}
        <div className="min-w-0">
          <div className="font-semibold text-[14.5px] line-clamp-2" title={title}>{title || "Video"}</div>
          <div className="text-muted mt-0.5">{[site, minutes, info?.isLive && "live, records until stopped"].filter(Boolean).join(" · ")}</div>
        </div>
      </div>

      <div className="flex-1 min-h-0 overflow-auto px-4">
        {res && !info && (
          <div className="flex items-start gap-2.5 mb-3 p-3 rounded-xl bg-warn-soft">
            <TriangleAlert size={17} className="text-warn shrink-0 mt-px" />
            <span className="flex-1">
              {res.error ?? "No video was found on this page."}
              {files.length > 0 && " These video files are on the page:"}
            </span>
            <Button type="button" size="sm" icon={RotateCcw} onClick={look}>Look again</Button>
          </div>
        )}
        {qualities.length > 0 && (
          <div className="border border-line-strong rounded-xl bg-surface overflow-hidden">
            <div className="flex items-center gap-2 h-[26px] px-3 bg-surface-2 border-b border-line-strong text-muted text-[12.5px]">
              <span className="flex-1 flex items-center gap-2">
                {res ? "Quality" : <><Loader2 size={13} className="animate-spin" /> Finding every quality… you can start right away.</>}
              </span>
              <span className="w-12">Type</span>
              <span className="w-20 text-right">Size</span>
            </div>
            {list(qualities)}
          </div>
        )}
        {files.length > 0 && (
          <div className="mt-3">
            {qualities.length > 0 && <div className="text-muted mb-1">Or a video file from the page</div>}
            <div className="border border-line-strong rounded-xl bg-surface overflow-hidden">{list(files)}</div>
          </div>
        )}
      </div>

      {row && (
        <div className="px-4 pt-3 pb-3.5 grid grid-cols-[56px_1fr] gap-x-2.5 items-center">
          <span className="text-muted">Save as</span>
          <SaveAs value={shown} onChange={setPath} />
        </div>
      )}
      {trouble && <div className="text-danger px-4 pb-2.5">{trouble}</div>}
      <div className="flex items-center gap-2 px-4 py-3 border-t border-line-strong bg-surface-2">
        <Button type="button" onClick={() => go(false)} disabled={busy || !row} title="Puts it in the list without downloading it now">Download Later</Button>
        <Button type="submit" variant="primary" autoFocus className="ml-auto min-w-[130px]" disabled={busy || !row}>Start Download</Button>
        <Button type="button" className="w-[84px]" onClick={cancel}>Cancel</Button>
      </div>
    </form>
  );
}
