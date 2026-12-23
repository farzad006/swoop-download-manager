import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { Film, TriangleAlert } from "lucide-react";
import { api, describeError, Download, DownloadCapture, fmtBytes, joinPath, MAIN_QUEUE, percent, Progress, thisWindow } from "../api";
import { CATEGORIES, FileTile } from "../categories";
import { SaveAs, splitPath } from "../components/SaveAs";
import { Button, Select, TextInput } from "../components/ui";

/** Names web servers give to pages, not to files. */
const isPage = (name: string) => /\.(html?|php|aspx?|jsp)$/i.test(name);

/**
 * "Download file info": asks where a file should go. Meanwhile it's already
 * downloading (see prompt.rs), so what this shows is a download that's simply
 * not in the list yet.
 */
export default function Capture({ token }: { token: string }) {
  const [cap, setCap] = useState<DownloadCapture | null>(null);
  const [d, setD] = useState<Download | null>(null);
  const [p, setP] = useState<Progress | null>(null);
  // Only what the user changed; the rest may still get better (the server's own name).
  const [path, setPath] = useState<string | null>(null);
  const [category, setCategory] = useState<string | null>(null);
  const [description, setDescription] = useState("");
  const [asked, setAsked] = useState(false);
  const [trouble, setTrouble] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const win = thisWindow();

  useEffect(() => {
    let id = 0;
    const un = [
      listen<Progress>("progress", (e) => e.payload.id === id && setP(e.payload)),
      listen<Download>("download-updated", (e) => {
        if (e.payload.id !== id) return;
        setD(e.payload);
        setAsked(true);
      }),
    ];
    Promise.all(un)
      .then(() => api.pending(token))
      .then(async (p) => {
        if (p.type !== "download" || !p.downloadId) throw new Error("This request has expired.");
        id = p.downloadId;
        const d = await api.get(id);
        setCap(p);
        setD((newer) => newer ?? d);
      })
      .catch((e) => setTrouble(String(e)));
    // A server that says nothing about the size has nothing more to say.
    const t = window.setTimeout(() => setAsked(true), 6000);
    return () => {
      window.clearTimeout(t);
      un.forEach((x) => x.then((f) => f()));
    };
  }, [token]);

  const cancel = async () => {
    await api.closePending(token);
    await win.close();
  };

  const shown = path ?? (d ? joinPath(d.destDir, d.fileName) : "");
  const kind = category ?? d?.category ?? "General";
  const [dir, name] = splitPath(shown);

  const answer = async (start: boolean) => {
    if (!d || !name) return;
    setBusy(true);
    setTrouble(null);
    try {
      const goesOn = await api.decide(token, {
        ...(path != null && { fileName: name, destDir: dir }),
        ...(category && { category }),
        ...(description.trim() && { description: description.trim() }),
        start,
        queueId: start ? null : MAIN_QUEUE,
      });
      // This window goes on as the download's own.
      if (goesOn != null) window.location.hash = `#/progress/${goesOn}`;
      else await win.close();
    } catch (e) {
      setTrouble(String(e));
      setBusy(false);
    }
  };

  const choose = async (cat: string) => {
    setCategory(cat);
    const s = await api.settings();
    setPath(joinPath(s.useCategoryFolders && cat !== "General" ? joinPath(s.downloadRoot, cat) : s.downloadRoot, name || "download"));
  };

  const live = d?.status === "downloading" ? p : null;
  const size = live?.total ?? d?.size ?? cap?.fileSize ?? null;
  const pc = d?.status === "completed" ? 100 : percent(live?.downloaded ?? d?.downloaded ?? 0, size);
  const state =
    d?.status === "completed"
      ? "Already here"
      : live && live.downloaded > 0
        ? pc != null
          ? `${pc.toFixed(0)}% is already here`
          : `${fmtBytes(live.downloaded)} is already here`
        : !d || (!asked && size == null)
          ? "Checking…"
          : "";
  const page = !!cap && !!d && isPage(d.fileName) && d.status !== "failed";
  const problem = trouble ?? (d?.status === "failed" ? describeError(d.error).text : null);

  const label = "text-right text-muted";
  return (
    <form
      className="h-full flex flex-col bg-bg"
      onKeyDown={(e) => e.key === "Escape" && cancel()}
      onSubmit={(e) => {
        e.preventDefault();
        answer(true);
      }}
    >
      <div className="h-[3px] shrink-0 bg-seg-empty">
        <div className="h-full bg-seg-done" style={{ width: `${pc ?? 0}%` }} />
      </div>
      <div className="flex-1 min-h-0 flex gap-4 px-4 pt-4">
        <div className="flex-1 min-w-0 grid grid-cols-[76px_1fr] gap-x-2.5 gap-y-2.5 items-center content-start">
          <span className={label}>URL</span>
          <TextInput readOnly value={cap?.url ?? ""} aria-label="URL" title={cap?.url} className="w-full min-w-0 text-muted" tabIndex={-1} onFocus={(e) => e.target.select()} />
          <span className={label}>Category</span>
          <Select value={kind} onChange={(e) => choose(e.target.value)} aria-label="Category" className="w-[180px]">
            {CATEGORIES.map((c) => (
              <option key={c.key} value={c.key}>{c.label}</option>
            ))}
          </Select>
          <span className={label}>Save as</span>
          <SaveAs value={shown} onChange={setPath} disabled={!d} />
          <span className={label}>Description</span>
          <TextInput value={description} onChange={(e) => setDescription(e.target.value)} aria-label="Description" className="w-full min-w-0" />
        </div>
        <div className="w-[96px] shrink-0 flex flex-col items-center text-center pt-1">
          <FileTile categoryKey={kind} size={52} />
          <div className="font-semibold mt-2 tabular-nums">{fmtBytes(size) || (asked ? "Size unknown" : "")}</div>
          <div className="text-[12px] text-muted leading-snug mt-0.5">{state}</div>
        </div>
      </div>

      <div className="px-4 min-h-[44px] flex items-center">
        {problem ? (
          <span className="flex items-center gap-2 text-danger">
            <TriangleAlert size={15} className="shrink-0" /> {problem}
          </span>
        ) : page ? (
          <span className="flex items-center gap-2">
            This is a web page, not a file.
            <Button type="button" size="sm" icon={Film} onClick={() => api.findVideos(cap.url).then(cancel, (e) => setTrouble(String(e)))}>Look for videos on it</Button>
          </span>
        ) : null}
      </div>
      <div className="flex items-center gap-2 px-4 py-3 border-t border-line-strong bg-surface-2">
        <Button type="button" onClick={() => answer(false)} disabled={!d || !name || busy} title="Puts it in the queue instead of downloading it now">Download Later</Button>
        <Button type="submit" variant="primary" autoFocus className="ml-auto min-w-[130px]" disabled={!d || !name || busy}>Start Download</Button>
        <Button type="button" className="w-[84px]" onClick={cancel}>Cancel</Button>
      </div>
    </form>
  );
}
