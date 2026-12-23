import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ArrowDown, ArrowUp, ListOrdered } from "lucide-react";
import { Download, fmtBytes, fmtDate, fmtEta, fmtSpeed, percent, phaseText, Progress } from "../api";
import { FileIcon } from "../categories";

/** The list of downloads, laid out like IDM's: a row each, columns to sort by and resize. */

type Key = "name" | "queue" | "size" | "status" | "left" | "rate" | "tried" | "about";
interface Column {
  key: Key;
  label: string;
  width: number;
  right?: boolean;
}

const COLUMNS: Column[] = [
  { key: "name", label: "File Name", width: 296 },
  { key: "queue", label: "Q", width: 28 },
  { key: "size", label: "Size", width: 78, right: true },
  { key: "status", label: "Status", width: 118 },
  { key: "left", label: "Time left", width: 92 },
  { key: "rate", label: "Transfer rate", width: 92, right: true },
  { key: "tried", label: "Last try", width: 118 },
  { key: "about", label: "Description", width: 130 },
];

const ROW = 26;
const HEAD = 26;

export interface Sort {
  key: Key;
  down: boolean;
}

const compare: Record<Key, (a: Download, b: Download) => number> = {
  name: (a, b) => a.fileName.localeCompare(b.fileName, undefined, { numeric: true, sensitivity: "base" }),
  queue: (a, b) => (a.queueId ?? 0) - (b.queueId ?? 0),
  size: (a, b) => (a.size ?? 0) - (b.size ?? 0),
  status: (a, b) => a.status.localeCompare(b.status) || a.downloaded / (a.size || 1) - b.downloaded / (b.size || 1),
  left: (a, b) => (a.size ?? 0) - a.downloaded - ((b.size ?? 0) - b.downloaded),
  rate: (a, b) => Number(a.status === "downloading") - Number(b.status === "downloading"),
  tried: (a, b) => (a.lastTryAt ?? a.addedAt) - (b.lastTryAt ?? b.addedAt),
  about: (a, b) => (a.description || a.url).localeCompare(b.description || b.url),
};

export function sorted(list: Download[], sort: Sort): Download[] {
  const by = compare[sort.key];
  return [...list].sort((a, b) => (sort.down ? -by(a, b) : by(a, b)) || b.id - a.id);
}

/** Something remembered between starts. */
export function useStored<T>(key: string, initial: T): [T, (v: T) => void] {
  const [value, set] = useState<T>(() => {
    try {
      return { ...(localStorage.getItem(key) ? JSON.parse(localStorage.getItem(key)!) : null) }.v ?? initial;
    } catch {
      return initial;
    }
  });
  const store = useCallback(
    (v: T) => {
      set(v);
      localStorage.setItem(key, JSON.stringify({ v }));
    },
    [key],
  );
  return [value, store];
}

/** What the Status column says about a download, and how far it is. */
export function statusOf(d: Download, p?: Progress): { text: string; percent: number | null; tone: "live" | "ok" | "bad" | "rest" } {
  const live = d.status === "downloading" || d.status === "probing";
  const done = percent(live ? (p?.downloaded ?? d.downloaded) : d.downloaded, (live ? p?.total : null) ?? d.size);
  const at = done == null ? "" : `${done.toFixed(live ? 2 : 0)}%`;
  switch (d.status) {
    case "completed":
      return { text: "Complete", percent: null, tone: "ok" };
    case "failed":
      return { text: "Failed", percent: null, tone: "bad" };
    case "queued":
      return { text: done ? `Waiting, ${at}` : "Waiting", percent: null, tone: "rest" };
    case "paused":
      return { text: done ? `Stopped, ${at}` : "Not started", percent: null, tone: "rest" };
    default:
      if (p?.phase) return { text: phaseText(p.phase, true), percent: null, tone: "live" };
      if (d.status === "probing" || !p || p.status === "probing") return { text: "Connecting…", percent: null, tone: "live" };
      return { text: at || "Receiving…", percent: done, tone: "live" };
  }
}

const TONES = { live: "text-accent", ok: "text-muted", bad: "text-danger font-medium", rest: "text-warn" };

const Row = memo(function Row({ d, p, selected, onDown, onOpen, onMenu }: { d: Download; p?: Progress; selected: boolean; onDown: (e: React.MouseEvent, id: number) => void; onOpen: (id: number) => void; onMenu: (e: React.MouseEvent, id: number) => void }) {
  const s = statusOf(d, p);
  const live = d.status === "downloading";
  const size = (live ? p?.total : null) ?? d.size;
  return (
    <div
      role="row"
      aria-selected={selected}
      data-id={d.id}
      onMouseDown={(e) => onDown(e, d.id)}
      onDoubleClick={() => onOpen(d.id)}
      onContextMenu={(e) => onMenu(e, d.id)}
      className={`table-row-grid border-b border-line/60 ${selected ? "bg-selected" : "hover:bg-hover"}`}
      style={{ height: ROW }}
    >
      <div role="cell" className="flex items-center gap-2" title={d.fileName}>
        <FileIcon categoryKey={d.category} />
        <span className="truncate">{d.fileName}</span>
      </div>
      <div role="cell">{d.queueId != null && d.status !== "completed" && <ListOrdered size={14} className="text-violet-500" aria-label="In a queue" />}</div>
      <div role="cell" className="text-right tabular-nums">{fmtBytes(size)}</div>
      <div role="cell" className={`relative ${TONES[s.tone]}`} title={d.error ?? s.text}>
        {s.percent != null && (
          <span className="absolute inset-x-1.5 bottom-[3px] h-[3px] rounded-full bg-seg-empty overflow-hidden">
            <span className="block h-full bg-seg-done" style={{ width: `${s.percent}%` }} />
          </span>
        )}
        <span className={`truncate tabular-nums ${s.percent != null ? "-mt-1" : ""}`}>{s.text}</span>
      </div>
      <div role="cell" className="tabular-nums">{live && !p?.phase ? fmtEta(p?.etaSecs) : ""}</div>
      <div role="cell" className="text-right tabular-nums">{live && !p?.phase ? fmtSpeed(p?.speed ?? 0) : ""}</div>
      <div role="cell" className="tabular-nums text-muted">{fmtDate(d.lastTryAt ?? d.addedAt)}</div>
      <div role="cell" className="text-muted" title={d.description || d.url}>
        <span className="truncate">{d.description || hostOf(d.pageUrl ?? d.url)}</span>
      </div>
    </div>
  );
});

export function hostOf(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./, "");
  } catch {
    return url;
  }
}

export default function DownloadTable({
  rows,
  progress,
  selected,
  onSelect,
  sort,
  onSort,
  onOpen,
  onMenu,
  empty,
}: {
  rows: Download[];
  progress: Map<number, Progress>;
  selected: Set<number>;
  onSelect: (ids: Set<number>) => void;
  sort: Sort;
  onSort: (s: Sort) => void;
  onOpen: (id: number) => void;
  onMenu: (at: { x: number; y: number }, ids: number[]) => void;
  empty: React.ReactNode;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [view, setView] = useState({ top: 0, height: 800 });
  const [widths, setWidths] = useStored<Partial<Record<Key, number>>>("columns", {});
  // Where a range selection (Shift) starts, and where the keyboard is.
  const anchor = useRef<number | null>(null);
  const cursor = useRef<number | null>(null);

  const columns = useMemo(() => {
    const px = COLUMNS.map((c) => widths[c.key] ?? c.width);
    return { template: px.map((w, i) => (i === px.length - 1 ? `minmax(${w}px, 1fr)` : `${w}px`)).join(" "), total: px.reduce((a, b) => a + b, 0) };
  }, [widths]);

  useLayoutEffect(() => {
    const el = box.current!;
    const measure = () => setView({ top: el.scrollTop, height: el.clientHeight });
    const seen = new ResizeObserver(measure);
    seen.observe(el);
    return () => seen.disconnect();
  }, []);

  // Handlers that stay the same, so that a row is drawn again only when its download changes.
  const now = useRef({ rows, selected, onSelect, onOpen, onMenu });
  now.current = { rows, selected, onSelect, onOpen, onMenu };

  const range = (from: number | null, to: number) => {
    const ids = now.current.rows.map((d) => d.id);
    const [a, b] = [Math.max(0, ids.indexOf(from ?? to)), ids.indexOf(to)].sort((x, y) => x - y) as [number, number];
    return new Set(ids.slice(a, b + 1));
  };
  const onDown = useCallback((e: React.MouseEvent, id: number) => {
    const { selected, onSelect } = now.current;
    if (e.button === 2 && selected.has(id)) return; // the menu is for all of them
    cursor.current = id;
    if (e.shiftKey) return onSelect(range(anchor.current, id));
    anchor.current = id;
    if (e.ctrlKey) {
      const n = new Set(selected);
      if (!n.delete(id)) n.add(id);
      return onSelect(n);
    }
    onSelect(new Set([id]));
  }, []);
  const open = useCallback((id: number) => now.current.onOpen(id), []);
  const menu = useCallback((e: React.MouseEvent, id: number) => {
    e.preventDefault();
    const { selected, onMenu } = now.current;
    onMenu({ x: e.clientX, y: e.clientY }, selected.has(id) ? [...selected] : [id]);
  }, []);

  const onKey = (e: React.KeyboardEvent) => {
    if (!rows.length) return;
    const at = rows.findIndex((d) => d.id === cursor.current);
    const page = Math.floor((view.height - HEAD) / ROW) - 1;
    const steps: Record<string, number> = { ArrowDown: at + 1, ArrowUp: at - 1, PageDown: at + page, PageUp: at - page, Home: 0, End: rows.length - 1 };
    if (e.key in steps) {
      e.preventDefault();
      const to = Math.max(0, Math.min(rows.length - 1, steps[e.key]!));
      const id = rows[to]!.id;
      cursor.current = id;
      if (!e.shiftKey) anchor.current = id;
      onSelect(e.shiftKey ? range(anchor.current, id) : new Set([id]));
      const el = box.current!;
      if (to * ROW < el.scrollTop) el.scrollTop = to * ROW;
      if ((to + 1) * ROW + HEAD > el.scrollTop + el.clientHeight) el.scrollTop = (to + 1) * ROW + HEAD - el.clientHeight;
    } else if (e.key === "Enter" && selected.size === 1) {
      onOpen([...selected][0]!);
    }
  };

  const resize = (e: React.PointerEvent, c: Column) => {
    e.preventDefault();
    e.stopPropagation();
    const [from, width] = [e.clientX, widths[c.key] ?? c.width];
    const move = (m: PointerEvent) => setWidths({ ...widths, [c.key]: Math.max(28, Math.round(width + m.clientX - from)) });
    const up = () => window.removeEventListener("pointermove", move);
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up, { once: true });
  };

  // Only the rows in view are drawn: a list of thousands stays quick.
  const first = Math.max(0, Math.floor(view.top / ROW) - 8);
  const last = Math.min(rows.length, Math.ceil((view.top + view.height) / ROW) + 8);

  // A selected row that moved out of a filter takes the keyboard's place with it.
  useEffect(() => {
    if (cursor.current != null && !rows.some((d) => d.id === cursor.current)) cursor.current = null;
  }, [rows]);

  return (
    <div
      ref={box}
      role="grid"
      aria-label="Downloads"
      aria-rowcount={rows.length}
      tabIndex={0}
      onKeyDown={onKey}
      onScroll={(e) => setView({ top: e.currentTarget.scrollTop, height: e.currentTarget.clientHeight })}
      onMouseDown={(e) => !(e.target as HTMLElement).closest("[role=row]") && onSelect(new Set())}
      className="flex-1 min-h-0 overflow-auto bg-surface outline-none"
      style={{ "--columns": columns.template } as React.CSSProperties}
    >
      <div style={{ minWidth: columns.total }} className="min-h-full flex flex-col">
        <div role="row" className="table-row-grid sticky top-0 z-10 bg-surface-2 border-b border-line-strong text-muted" style={{ height: HEAD }}>
          {COLUMNS.map((c) => (
            <div
              key={c.key}
              role="columnheader"
              aria-sort={sort.key === c.key ? (sort.down ? "descending" : "ascending") : undefined}
              onClick={() => onSort({ key: c.key, down: sort.key === c.key ? !sort.down : ["size", "tried", "rate"].includes(c.key) })}
              className={`relative border-r border-line hover:bg-hover ${c.right ? "justify-end" : ""}`}
            >
              <span className="truncate">{c.label}</span>
              {sort.key === c.key && (sort.down ? <ArrowDown size={12} className="shrink-0" /> : <ArrowUp size={12} className="shrink-0" />)}
              <span className={`absolute top-0 h-full w-2 cursor-col-resize z-10 ${c.key === "about" ? "right-0" : "-right-1"}`} onPointerDown={(e) => resize(e, c)} onClick={(e) => e.stopPropagation()} />
            </div>
          ))}
        </div>
        {rows.length === 0 ? (
          empty
        ) : (
          <div role="rowgroup" style={{ paddingTop: first * ROW, height: rows.length * ROW, boxSizing: "border-box" }}>
            {rows.slice(first, last).map((d) => (
              <Row key={d.id} d={d} p={progress.get(d.id)} selected={selected.has(d.id)} onDown={onDown} onOpen={open} onMenu={menu} />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
