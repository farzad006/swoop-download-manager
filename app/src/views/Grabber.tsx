import { useEffect, useMemo, useState } from "react";
import { Search } from "lucide-react";
import { api, LinksCapture, MAIN_QUEUE, NewDownload, thisWindow } from "../api";
import { Button } from "../components/ui";

const TYPES: Record<string, string[]> = {
  All: [],
  Videos: ["mp4", "mkv", "webm", "avi", "mov", "m4v", "flv", "wmv", "ts"],
  Music: ["mp3", "m4a", "flac", "wav", "ogg", "opus", "aac"],
  Archives: ["zip", "rar", "7z", "gz", "tar", "xz", "bz2", "iso"],
  Documents: ["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "epub", "txt"],
  Programs: ["exe", "msi", "apk", "dmg", "deb", "rpm"],
  Images: ["jpg", "jpeg", "png", "gif", "webp", "svg", "bmp"],
};

function fileNameOf(url: string): string {
  try {
    return decodeURIComponent(new URL(url).pathname.split("/").filter(Boolean).pop() ?? "") || "download";
  } catch {
    return "download";
  }
}

function extOf(url: string): string {
  const n = fileNameOf(url);
  const i = n.lastIndexOf(".");
  return i > 0 ? n.slice(i + 1).toLowerCase() : "";
}

/** "Download all links" from the browser's right-click menu. */
export default function Grabber({ token }: { token: string }) {
  const [cap, setCap] = useState<LinksCapture | null>(null);
  const [type, setType] = useState("All");
  const [text, setText] = useState("");
  const [checked, setChecked] = useState<Set<string>>(new Set());
  const [err, setErr] = useState<string | null>(null);
  const win = thisWindow();

  useEffect(() => {
    api
      .pending(token)
      .then((p) => {
        if (p.type !== "links") throw new Error("Unexpected request");
        const seen = new Set<string>();
        setCap({ ...p, links: p.links.filter((l) => !seen.has(l.url) && seen.add(l.url)) });
        if (p.typed) setChecked(new Set(seen));
      })
      .catch((e) => setErr(String(e)));
  }, [token]);

  const counts = useMemo(() => {
    const c: Record<string, number> = {};
    for (const [t, exts] of Object.entries(TYPES)) c[t] = (cap?.links ?? []).filter((l) => exts.length === 0 || exts.includes(extOf(l.url))).length;
    return c;
  }, [cap]);

  const rows = useMemo(() => {
    const exts = TYPES[type]!;
    const q = text.toLowerCase();
    return (cap?.links ?? []).filter(
      (l) => (exts.length === 0 || exts.includes(extOf(l.url))) && (!q || l.url.toLowerCase().includes(q) || l.text.toLowerCase().includes(q)),
    );
  }, [cap, type, text]);

  const allChecked = rows.length > 0 && rows.every((r) => checked.has(r.url));
  const toggleAll = () => {
    const n = new Set(checked);
    rows.forEach((r) => (allChecked ? n.delete(r.url) : n.add(r.url)));
    setChecked(n);
  };
  const toggle = (url: string) => {
    const n = new Set(checked);
    n.has(url) ? n.delete(url) : n.add(url);
    setChecked(n);
  };

  const close = async () => {
    await api.closePending(token);
    await win.close();
  };

  const go = async (start: boolean) => {
    if (!cap) return;
    const headers: [string, string][] = cap.pageUrl ? [["Referer", cap.pageUrl]] : [];
    if (cap.cookies) headers.push(["Cookie", cap.cookies]);
    if (cap.userAgent) headers.push(["User-Agent", cap.userAgent]);
    try {
      const items: NewDownload[] = [];
      for (const url of checked) {
        const fileName = fileNameOf(url);
        const p = await api.placement(fileName);
        items.push({ url, pageUrl: cap.pageUrl || null, fileName, destDir: p.destDir, category: p.category, headers, kind: "http", queueId: start ? null : MAIN_QUEUE });
      }
      await api.addMany(items, start);
      await close();
    } catch (e) {
      setErr(String(e));
    }
  };

  let host = "";
  try {
    host = cap ? new URL(cap.pageUrl).hostname : "";
  } catch {
    /* ignore */
  }

  const wide = "grid grid-cols-[30px_minmax(120px,1fr)_56px_minmax(120px,1.4fr)] items-center gap-2 px-2.5";
  return (
    <div className="h-full flex flex-col bg-bg px-4 pt-3.5" onKeyDown={(e) => e.key === "Escape" && close()}>
      <div className="flex gap-1.5 items-center pb-3">
        {Object.keys(TYPES).filter((t) => counts[t]).map((t) => (
          <button
            key={t}
            aria-pressed={type === t}
            onClick={() => setType(t)}
            className={`h-7 px-2.5 rounded-lg border text-[12.5px] ${type === t ? "border-accent bg-accent-soft text-accent font-medium" : "border-line-strong bg-surface hover:bg-hover"}`}
          >
            {t} <span className="text-faint">{counts[t]}</span>
          </button>
        ))}
        <label className="ml-auto flex items-center gap-1.5 h-7 px-2 rounded-lg border border-line-strong bg-surface focus-within:border-accent w-44">
          <Search size={14} className="text-faint" />
          <input placeholder="Filter" aria-label="Filter links" value={text} onChange={(e) => setText(e.target.value)} className="flex-1 min-w-0 bg-transparent outline-none" />
        </label>
      </div>
      <div className="flex-1 min-h-0 overflow-auto border border-line-strong rounded-xl bg-surface text-[12.5px]">
        <label className={`${wide} sticky top-0 z-10 h-[26px] bg-surface-2 border-b border-line-strong text-muted`}>
          <input type="checkbox" checked={allChecked} onChange={toggleAll} aria-label="Select all" className="accent-[var(--color-accent)]" />
          <span>File Name</span>
          <span>Type</span>
          <span>Address</span>
        </label>
        {rows.map((l) => (
          <label key={l.url} className={`${wide} h-[25px] border-b border-line/60 ${checked.has(l.url) ? "bg-selected" : "hover:bg-hover"}`} style={{ contentVisibility: "auto", containIntrinsicSize: "auto 25px" }}>
            <input type="checkbox" checked={checked.has(l.url)} onChange={() => toggle(l.url)} className="accent-[var(--color-accent)]" />
            <span className="truncate" title={l.text || undefined}>{fileNameOf(l.url)}</span>
            <span className="text-muted uppercase text-[11.5px]">{extOf(l.url)}</span>
            <span className="truncate text-muted" title={l.url}>{l.url}</span>
          </label>
        ))}
        {rows.length === 0 && <div className="text-center text-muted py-10">No links of this type.</div>}
      </div>
      <div className="flex items-center gap-2 -mx-4 mt-3.5 px-4 py-3 border-t border-line-strong bg-surface-2">
        <Button disabled={checked.size === 0} onClick={() => go(false)}>Download Later</Button>
        <span className="flex-1 truncate text-center text-muted">
          {err ? <span className="text-danger">{err}</span> : `${checked.size} of ${cap?.links.length ?? 0} selected${host && ` from ${host}`}`}
        </span>
        <Button variant="primary" className="min-w-[130px]" disabled={checked.size === 0} onClick={() => go(true)}>Start Download</Button>
        <Button className="w-[84px]" onClick={close}>Cancel</Button>
      </div>
    </div>
  );
}
