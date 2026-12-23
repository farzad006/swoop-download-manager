import { ChevronDown, ChevronRight, Folder, FolderCheck, FolderClock, FolderX, ListOrdered, X } from "lucide-react";
import type { Download, Queue } from "../api";
import { CATEGORIES, FileIcon } from "../categories";
import { useStored } from "./DownloadTable";

export type Group = "all" | "unfinished" | "finished" | "failed";
/** What the list shows: a group, maybe only one kind of file in it, or a queue. */
export type Filter = { group: Group; category?: string } | { queue: number };

const GROUPS: { key: Group; label: string; icon: typeof Folder }[] = [
  { key: "all", label: "All Downloads", icon: Folder },
  { key: "unfinished", label: "Unfinished", icon: FolderClock },
  { key: "finished", label: "Finished", icon: FolderCheck },
  { key: "failed", label: "Failed", icon: FolderX },
];

export function inFilter(d: Download, f: Filter): boolean {
  if ("queue" in f) return d.queueId === f.queue && d.status !== "completed";
  if (f.category && d.category !== f.category) return false;
  switch (f.group) {
    case "all":
      return true;
    case "finished":
      return d.status === "completed";
    case "unfinished":
      return d.status !== "completed";
    case "failed":
      return d.status === "failed";
  }
}

const same = (a: Filter, b: Filter) => JSON.stringify(a) === JSON.stringify(b);

/** The categories on the left, as in IDM. */
export default function Tree({
  downloads,
  queues,
  filter,
  onFilter,
  onMenu,
  onHide,
  footer,
}: {
  downloads: Download[];
  queues: Queue[];
  filter: Filter;
  onFilter: (f: Filter) => void;
  onMenu: (at: { x: number; y: number }, f: Filter) => void;
  onHide: () => void;
  footer?: React.ReactNode;
}) {
  const [open, setOpen] = useStored<Record<string, boolean>>("tree", { all: true, queues: true });
  const toggle = (key: string) => setOpen({ ...open, [key]: !open[key] });

  const count = (f: Filter) => downloads.reduce((n, d) => n + Number(inFilter(d, f)), 0);
  const leaf = (key: string, f: Filter, label: string, icon: React.ReactNode, more?: { level?: number; warn?: boolean; opens?: string; note?: React.ReactNode }) => {
    const n = count(f);
    const on = same(f, filter);
    const level = more?.level ?? 1;
    return (
      <div
        key={key}
        role="treeitem"
        aria-level={level}
        aria-selected={on}
        aria-expanded={more?.opens ? !!open[more.opens] : undefined}
        tabIndex={on ? 0 : -1}
        onClick={() => onFilter(f)}
        onDoubleClick={() => more?.opens && toggle(more.opens)}
        onContextMenu={(e) => {
          e.preventDefault();
          onMenu({ x: e.clientX, y: e.clientY }, f);
        }}
        onKeyDown={(e) => {
          const lines = [...e.currentTarget.closest("[role=tree]")!.querySelectorAll<HTMLElement>("[role=treeitem]")];
          const at = lines.indexOf(e.currentTarget);
          if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            const next = lines[at + (e.key === "ArrowDown" ? 1 : -1)];
            next?.focus();
            next?.click();
          } else if (more?.opens && (e.key === "ArrowRight") !== !!open[more.opens] && (e.key === "ArrowRight" || e.key === "ArrowLeft")) toggle(more.opens);
        }}
        className={`flex items-center gap-1.5 h-[25px] pr-2 rounded-lg ${on ? "bg-selected" : "hover:bg-hover"}`}
        style={{ paddingLeft: 4 + (level - 1) * 18 }}
      >
        {more?.opens ? (
          <span
            className="w-4 h-full shrink-0 grid place-items-center text-faint hover:text-fg"
            onClick={(e) => {
              e.stopPropagation();
              toggle(more.opens!);
            }}
          >
            {open[more.opens] ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
          </span>
        ) : (
          <span className="w-4 shrink-0" />
        )}
        {icon}
        <span className="flex-1 truncate">{label}</span>
        {more?.note}
        {n > 0 && <span className={`text-[11.5px] tabular-nums ${more?.warn ? "text-danger font-semibold" : "text-faint"}`}>{n}</span>}
      </div>
    );
  };

  return (
    <aside className="w-[212px] shrink-0 flex flex-col border-r border-line-strong bg-surface">
      <div className="flex items-center h-[26px] pl-2.5 pr-1 bg-surface-2 border-b border-line-strong text-muted text-[12.5px]">
        <span className="flex-1">Categories</span>
        <button aria-label="Hide categories" title="Hide categories (View menu brings them back)" onClick={onHide} className="size-5 grid place-items-center rounded-lg hover:bg-hover hover:text-fg">
          <X size={13} />
        </button>
      </div>
      <div role="tree" aria-label="Categories" className="flex-1 overflow-auto p-1.5 text-[12.5px]">
        {GROUPS.filter((g) => g.key !== "failed" || downloads.some((d) => d.status === "failed")).map((g) => (
          <div key={g.key} role="group">
            {leaf(g.key, { group: g.key }, g.label, <g.icon size={16} className={g.key === "failed" ? "text-danger" : "text-amber-500"} fill="currentColor" fillOpacity={0.25} />, { opens: g.key === "failed" ? undefined : g.key, warn: g.key === "failed" })}
            {g.key !== "failed" &&
              open[g.key] &&
              CATEGORIES.map((c) => leaf(`${g.key}/${c.key}`, { group: g.key, category: c.key }, c.label, <FileIcon categoryKey={c.key} size={15} />, { level: 2 }))}
          </div>
        ))}
        <div role="group">
          <div
            role="treeitem"
            aria-level={1}
            aria-selected={false}
            aria-expanded={!!open.queues}
            onClick={() => toggle("queues")}
            className="flex items-center gap-1.5 h-[25px] px-1 rounded-lg hover:bg-hover"
          >
            <span className="w-4 shrink-0 grid place-items-center text-faint">{open.queues ? <ChevronDown size={14} /> : <ChevronRight size={14} />}</span>
            <Folder size={16} className="text-amber-500" fill="currentColor" fillOpacity={0.25} />
            <span className="flex-1">Queues</span>
          </div>
          {open.queues &&
            queues.map((q) =>
              leaf(`q${q.id}`, { queue: q.id }, q.name, <ListOrdered size={15} className="shrink-0 text-violet-500" />, {
                level: 2,
                note: q.running ? <span className="size-2 rounded-full bg-ok" title="Running" /> : undefined,
              }),
            )}
        </div>
      </div>
      {footer}
    </aside>
  );
}
