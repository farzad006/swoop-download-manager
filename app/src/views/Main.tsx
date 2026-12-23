import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  BrushCleaning,
  Bug,
  CalendarClock,
  ChevronDown,
  CirclePlay,
  CirclePlus,
  CircleStop,
  ClipboardPaste,
  Copy,
  Download as DownloadIcon,
  ExternalLink,
  FolderOpen,
  Gauge,
  Globe,
  Heart,
  Info,
  ListPlus,
  ListStart,
  ListVideo,
  ListX,
  LogOut,
  OctagonX,
  PanelLeft,
  Play,
  Puzzle,
  Search,
  Settings as SettingsIcon,
  Sparkles,
  Square,
  Trash2,
  Wrench,
  X,
} from "lucide-react";
import { api, BrowserStatus, describeError, Download, fmtBytes, fmtSpeed, Progress, Queue, Settings } from "../api";
import DownloadTable, { sorted, Sort, useStored } from "../components/DownloadTable";
import { MenuBar } from "../components/MenuBar";
import Tree, { Filter, inFilter } from "../components/Tree";
import { FixSteps, isLink, useNewLink } from "../components/FixLink";
import { Button, Check, IconButton, Kbd, Menu, MenuItem, Modal, useToast } from "../components/ui";
import { Logo } from "../components/Logo";
import { SettingsDialog } from "./Options";
import { SchedulerDialog } from "./Scheduler";
import Onboarding from "./Onboarding";

type Dialog = { is: "settings"; tab?: string } | { is: "scheduler" | "add" | "clean" } | { is: "delete"; items: Download[] } | { is: "fix"; item: Download };
type At = { x: number; y: number };

const running = (d: Download) => d.status === "downloading" || d.status === "probing";
/** Waiting for others to finish, not for a queue to be started. */
const inLine = (d: Download) => d.status === "queued" && d.queueId == null;

/** Speed limits to pick from, in KB/s. */
const LIMITS = [0, 512, 1024, 2048, 5120, 10240];
const limitText = (kb: number) => (kb ? fmtSpeed(kb * 1024).replace(/\.0+(?= )/, "") : "Off");

export default function Main() {
  const toast = useToast();
  const [downloads, setDownloads] = useState<Map<number, Download> | null>(null);
  const [progress, setProgress] = useState<Map<number, Progress>>(new Map());
  const [queues, setQueues] = useState<Queue[]>([]);
  const [browsers, setBrowsers] = useState<BrowserStatus[] | null>(null);
  const [settings, setSettings] = useState<Settings | null>(null);
  const [chosen, setFilter] = useState<Filter>({ group: "all" });
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [sort, setSort] = useStored<Sort>("sort", { key: "tried", down: true });
  const [tree, setTree] = useStored("categories", true);
  const [query, setQuery] = useState("");
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [menu, setMenu] = useState<{ at: At; items: MenuItem[] } | null>(null);
  const [dragging, setDragging] = useState(false);
  const search = useRef<HTMLInputElement>(null);

  const reloadQueues = useCallback(() => void api.queues().then(setQueues), []);
  const reloadBrowsers = useCallback(() => void api.browsers().then(setBrowsers).catch(() => {}), []);
  const reloadSettings = useCallback(() => void api.settings().then(setSettings), []);

  useEffect(() => {
    const drop = <T,>(m: Map<number, T>, id: number) => {
      if (!m.has(id)) return m;
      const n = new Map(m);
      n.delete(id);
      return n;
    };
    const un = [
      listen<Download>("download-updated", (e) => {
        const d = e.payload;
        // While its "Download file info" window is open, a download isn't in the list yet.
        setDownloads((m) => (d.hidden ? drop(m ?? new Map(), d.id) : new Map(m).set(d.id, d)));
        if (d.status !== "downloading") setProgress((m) => drop(m, d.id));
      }),
      listen<number>("download-removed", (e) => {
        setDownloads((m) => m && drop(m, e.payload));
        setProgress((m) => drop(m, e.payload));
        setSelected((s) => (s.has(e.payload) ? new Set([...s].filter((id) => id !== e.payload)) : s));
      }),
      listen<Progress>("progress", (e) => setProgress((m) => new Map(m).set(e.payload.id, e.payload))),
      listen("queues-changed", reloadQueues),
      listen("browser-connected", reloadBrowsers),
      listen("settings-changed", reloadSettings),
    ];
    api.list().then((l) => setDownloads(new Map(l.map((d) => [d.id, d]))));
    reloadQueues();
    reloadBrowsers();
    reloadSettings();
    return () => un.forEach((p) => p.then((f) => f()));
  }, [reloadQueues, reloadBrowsers, reloadSettings]);

  const all = useMemo(() => [...(downloads ?? new Map<number, Download>()).values()], [downloads]);
  // What was chosen on the left can go: the last failed download, or a queue.
  const gone = "queue" in chosen ? !queues.some((q) => q.id === chosen.queue) : chosen.group === "failed" && !all.some((d) => d.status === "failed");
  const filter = useMemo<Filter>(() => (gone ? { group: "all" } : chosen), [gone, chosen]);
  const rows = useMemo(() => {
    const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    const found = (d: Download) => {
      const text = `${d.fileName} ${d.description} ${d.pageUrl ?? ""} ${d.url}`.toLowerCase();
      return words.every((w) => text.includes(w));
    };
    return sorted(all.filter((d) => inFilter(d, filter) && (!words.length || found(d))), sort);
  }, [all, filter, query, sort]);

  const run = useCallback((f: () => Promise<unknown>) => f().catch((e) => toast(String(e), "error")), [toast]);
  // Only what's on screen: nobody should delete what they can't see.
  const picked = useMemo(() => rows.filter((d) => selected.has(d.id)), [rows, selected]);
  const active = all.filter(running);
  const speed = active.reduce((sum, d) => sum + (progress.get(d.id)?.speed ?? 0), 0);

  // --- what can be done -----------------------------------------------------

  const add = useCallback(
    (text: string) => {
      const links = text.split(/\s+/).filter(Boolean);
      if (!links.length || !links.every(isLink)) {
        toast("That isn't a web address. It should start with http:// or https://", "error");
        return false;
      }
      run(() => api.captureUrl(links.join("\n")));
      return true;
    },
    [run, toast],
  );
  const paste = async () => {
    const link = await api.clipboardLink();
    if (link) add(link);
    else toast("There's no web address on the clipboard. Copy a download link first.");
  };
  const resume = (ds: Download[]) => run(async () => void (await Promise.all(ds.filter((d) => d.status !== "completed" && !running(d)).map((d) => api.start(d.id)))));
  const stop = (ds: Download[]) => run(async () => void (await Promise.all(ds.map((d) => api.pause(d.id)))));
  const remove = (ds: Download[]) => ds.length > 0 && setDialog({ is: "delete", items: ds });
  const toQueue = (ds: Download[], id: number | null) => run(() => Promise.all(ds.map((d) => api.setQueue(d.id, id))));
  const limit = (kb: number) => settings && run(() => api.saveSettings({ ...settings, speedLimitKbps: kb }).then(reloadSettings));

  /** A double click. */
  const open = (id: number) => {
    const d = downloads?.get(id);
    if (!d) return;
    run(() => (d.status === "completed" ? api.openFile(id) : running(d) || d.status === "failed" ? api.show(id) : api.start(id)));
  };

  const can = {
    resume: picked.some((d) => d.status !== "completed" && !running(d) && !inLine(d)),
    stop: picked.some((d) => running(d) || inLine(d)),
    stopAll: all.some((d) => running(d) || inLine(d)),
    clean: all.some((d) => d.status === "completed"),
  };

  const queueItems = (start: boolean): MenuItem[] =>
    queues.map((q) => ({
      label: q.name,
      icon: start ? Play : Square,
      disabled: q.running === start,
      onClick: () => run(() => (start ? api.startQueue(q.id) : api.stopQueue(q.id))),
    }));
  /** Start or stop the queue on screen or the only one there is; else ask which. */
  const queueButton = (start: boolean) => (e: React.MouseEvent) => {
    const q = "queue" in filter ? queues.find((q) => q.id === filter.queue) : queues.length === 1 ? queues[0] : undefined;
    if (q) return run(() => (start ? api.startQueue(q.id) : api.stopQueue(q.id)));
    const r = e.currentTarget.getBoundingClientRect();
    setMenu({ at: { x: r.left, y: r.bottom }, items: queueItems(start) });
  };

  const rowMenu = (ds: Download[]): MenuItem[] => {
    const one = ds.length === 1 ? ds[0]! : null;
    const unfinished = ds.filter((d) => d.status !== "completed");
    const items: MenuItem[] = [];
    if (one?.status === "completed") {
      items.push({ label: "Open", icon: ExternalLink, bold: true, onClick: () => run(() => api.openFile(one.id)) });
      items.push({ label: "Open folder", icon: FolderOpen, onClick: () => run(() => api.openFolder(one.id)) });
    }
    if (unfinished.length) {
      items.push({ label: "Resume download", icon: CirclePlay, bold: true, disabled: !unfinished.some((d) => !running(d) && !inLine(d)), onClick: () => resume(ds) });
      items.push({ label: "Stop download", icon: CircleStop, disabled: !ds.some((d) => running(d) || inLine(d)), onClick: () => stop(ds) });
    }
    if (one && one.status !== "completed") {
      items.push({ label: "Show progress", icon: Gauge, onClick: () => run(() => api.show(one.id)) });
      if (one.kind === "video") items.push({ label: "Choose another quality…", icon: ListVideo, onClick: () => run(() => api.videoOptions(one.id)) });
      else items.push({ label: "Refresh download address…", icon: Wrench, onClick: () => setDialog({ is: "fix", item: one }) });
    }
    items.push("separator");
    if (unfinished.length) {
      if (unfinished.some((d) => d.queueId != null)) items.push({ label: "Remove from queue", icon: ListX, onClick: () => toQueue(unfinished, null) });
      for (const q of queues.filter((q) => unfinished.some((d) => d.queueId !== q.id)).slice(0, 6))
        items.push({ label: queues.length > 1 ? `Add to “${q.name}”` : "Add to queue", icon: ListPlus, onClick: () => toQueue(unfinished, q.id) });
      items.push("separator");
    }
    if (one?.pageUrl) items.push({ label: "Open its web page", icon: Globe, onClick: () => run(() => api.openPage(one.id)) });
    items.push({
      label: ds.length > 1 ? "Copy download addresses" : "Copy download address",
      icon: Copy,
      onClick: () => run(() => navigator.clipboard.writeText(ds.map((d) => d.url).join("\n")).then(() => toast("Copied", "ok"))),
    });
    items.push("separator");
    items.push({ label: ds.length > 1 ? `Delete ${ds.length} downloads…` : "Delete…", icon: Trash2, danger: true, keys: "Del", onClick: () => remove(ds) });
    if (one?.status === "completed") items.push({ label: "Properties", icon: Info, onClick: () => run(() => api.show(one.id)) });
    return items;
  };

  const treeMenu = (f: Filter): MenuItem[] => {
    const ds = all.filter((d) => inFilter(d, f));
    const q = "queue" in f ? queues.find((q) => q.id === f.queue) : undefined;
    const items: MenuItem[] = [];
    if (q) {
      items.push({ label: "Start queue", icon: ListStart, disabled: q.running, onClick: () => run(() => api.startQueue(q.id)) });
      items.push({ label: "Stop queue", icon: ListX, disabled: !q.running, onClick: () => run(() => api.stopQueue(q.id)) });
      items.push({ label: "Scheduler…", icon: CalendarClock, onClick: () => setDialog({ is: "scheduler" }) });
    } else {
      items.push({ label: "Resume all of these", icon: CirclePlay, disabled: !ds.some((d) => d.status !== "completed" && !running(d)), onClick: () => resume(ds) });
    }
    items.push("separator", { label: ds.length === 1 ? "Delete this download…" : `Delete these ${ds.length} downloads…`, icon: Trash2, danger: true, disabled: !ds.length, onClick: () => remove(ds) });
    return items;
  };

  const connected = browsers?.filter((b) => b.connectedAt) ?? [];
  const sortItem = (label: string, key: Sort["key"], down: boolean): MenuItem => ({ label, checked: sort.key === key, onClick: () => setSort({ key, down }) });
  const menus = [
    {
      label: "Tasks",
      items: (): MenuItem[] => [
        { label: "Add new download…", icon: CirclePlus, keys: "Ctrl+N", onClick: () => setDialog({ is: "add" }) },
        { label: "Add download from clipboard", icon: ClipboardPaste, keys: "Ctrl+V", onClick: paste },
        "separator",
        { label: "Exit", icon: LogOut, onClick: () => run(api.quit) },
      ],
    },
    {
      label: "File",
      items: (): MenuItem[] => (picked.length ? rowMenu(picked) : [{ label: "Select a download first", disabled: true, onClick: () => {} }]),
    },
    {
      label: "Downloads",
      items: (): MenuItem[] => [
        { label: "Stop all", icon: OctagonX, disabled: !can.stopAll, onClick: () => run(api.pauseAll) },
        { label: "Delete all completed…", icon: BrushCleaning, disabled: !can.clean, onClick: () => setDialog({ is: "clean" }) },
        "separator",
        { label: "Find…", icon: Search, keys: "Ctrl+F", onClick: () => search.current?.focus() },
        { label: "Select all", keys: "Ctrl+A", onClick: () => setSelected(new Set(rows.map((d) => d.id))) },
        "separator",
        ...queues.map((q): MenuItem => ({
          label: `${q.running ? "Stop" : "Start"} “${q.name}”`,
          icon: q.running ? ListX : ListStart,
          onClick: () => run(() => (q.running ? api.stopQueue(q.id) : api.startQueue(q.id))),
        })),
        { label: "Scheduler…", icon: CalendarClock, onClick: () => setDialog({ is: "scheduler" }) },
        "separator",
        { label: "Options…", icon: SettingsIcon, onClick: () => setDialog({ is: "settings" }) },
      ],
    },
    {
      label: "View",
      items: (): MenuItem[] => [
        { label: "Categories", icon: PanelLeft, checked: tree, onClick: () => setTree(!tree) },
        "separator",
        sortItem("Sort by last try", "tried", true),
        sortItem("Sort by file name", "name", false),
        sortItem("Sort by size", "size", true),
        sortItem("Sort by status", "status", false),
      ],
    },
    {
      label: "Help",
      items: (): MenuItem[] => [
        { label: "Connect a browser…", icon: Puzzle, onClick: () => run(() => api.openBrowserSetupWindow()) },
        { label: "Welcome tour", icon: Sparkles, onClick: () => settings && run(() => api.saveSettings({ ...settings, onboarded: false }).then(reloadSettings)) },
        "separator",
        { label: "Check for updates", icon: DownloadIcon, onClick: () => run(() => api.openLink("releases")) },
        { label: "Report a problem", icon: Bug, onClick: () => run(() => api.openLink("issues")) },
        "separator",
        { label: "Support Swoop", icon: Heart, onClick: () => setDialog({ is: "settings", tab: "about" }) },
        { label: "About Swoop", icon: Info, onClick: () => setDialog({ is: "settings", tab: "about" }) },
      ],
    },
  ];

  // Always the latest of everything above, without listening anew each time.
  const keys = useRef<(e: KeyboardEvent) => void>(() => {});
  keys.current = (e) => {
    const typing = (e.target as HTMLElement).closest?.("input, textarea, select");
    if (dialog || menu || typing) return;
    const k = e.ctrlKey ? e.key.toLowerCase() : e.key;
    if (e.ctrlKey && k === "v") paste();
    else if (e.ctrlKey && k === "n") setDialog({ is: "add" });
    else if (e.ctrlKey && k === "f") search.current?.focus();
    else if (e.ctrlKey && k === "a") setSelected(new Set(rows.map((d) => d.id)));
    else if (k === "Delete") remove(picked);
    else if (k === "Escape") setSelected(new Set());
    else return;
    e.preventDefault();
  };
  useEffect(() => {
    const on = (e: KeyboardEvent) => keys.current(e);
    window.addEventListener("keydown", on);
    return () => window.removeEventListener("keydown", on);
  }, []);

  if (settings && !settings.onboarded) {
    return (
      <Onboarding
        onDone={() => {
          reloadSettings();
          reloadBrowsers();
        }}
      />
    );
  }

  const close = () => setDialog(null);
  return (
    <div
      className="h-full flex flex-col relative"
      onDragOver={(e) => {
        if (e.dataTransfer.types.includes("text/uri-list") || e.dataTransfer.types.includes("text/plain")) {
          e.preventDefault();
          setDragging(true);
        }
      }}
      onDragLeave={(e) => !e.currentTarget.contains(e.relatedTarget as Node | null) && setDragging(false)}
      onDrop={(e) => {
        e.preventDefault();
        setDragging(false);
        const text = e.dataTransfer.getData("text/uri-list") || e.dataTransfer.getData("text/plain");
        const links = text.split(/\s+/).filter(isLink);
        if (links.length) add(links.join("\n"));
        else toast("Drop a link from your browser to download it.");
      }}
    >
      <MenuBar menus={menus} />
      <div role="toolbar" aria-label="Main tools" className="flex items-stretch gap-0.5 px-1.5 py-1 bg-surface border-b border-line-strong shrink-0">
        <Tool icon={CirclePlus} label="Add URL" color="text-blue-600 dark:text-blue-400" onClick={() => setDialog({ is: "add" })} />
        <Tool icon={CirclePlay} label="Resume" color="text-green-600 dark:text-green-400" disabled={!can.resume} onClick={() => resume(picked)} />
        <Tool icon={CircleStop} label="Stop" color="text-orange-600 dark:text-orange-400" disabled={!can.stop} onClick={() => stop(picked)} />
        <Tool icon={OctagonX} label="Stop All" color="text-red-600 dark:text-red-400" disabled={!can.stopAll} onClick={() => run(api.pauseAll)} />
        <Gap />
        <Tool icon={Trash2} label="Delete" color="text-red-600 dark:text-red-400" disabled={!picked.length} onClick={() => remove(picked)} />
        <Tool icon={BrushCleaning} label="Delete Completed" color="text-amber-600 dark:text-amber-400" disabled={!can.clean} onClick={() => setDialog({ is: "clean" })} />
        <Gap />
        <Tool icon={SettingsIcon} label="Options" color="text-slate-600 dark:text-slate-300" onClick={() => setDialog({ is: "settings" })} />
        <Tool icon={CalendarClock} label="Scheduler" color="text-violet-600 dark:text-violet-400" onClick={() => setDialog({ is: "scheduler" })} />
        <Gap />
        <Tool icon={ListStart} label="Start Queue" color="text-green-600 dark:text-green-400" disabled={!queues.some((q) => !q.running)} menu={queues.length > 1} onClick={queueButton(true)} />
        <Tool icon={ListX} label="Stop Queue" color="text-red-600 dark:text-red-400" disabled={!queues.some((q) => q.running)} menu={queues.length > 1} onClick={queueButton(false)} />
        <label className="ml-auto self-center flex items-center gap-1.5 h-8 px-2 mx-1 rounded-lg border border-line-strong bg-surface focus-within:border-accent w-[200px] min-w-[110px] shrink">
          <Search size={14} className="text-faint shrink-0" />
          <input
            ref={search}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => e.key === "Escape" && (setQuery(""), e.currentTarget.blur())}
            placeholder="Find a download"
            aria-label="Find a download"
            className="flex-1 min-w-0 bg-transparent outline-none"
          />
          {query && (
            <button aria-label="Clear" onClick={() => setQuery("")} className="text-faint hover:text-fg">
              <X size={14} />
            </button>
          )}
        </label>
      </div>
      <ClipboardHint known={all} busy={!!dialog} onAdd={add} />

      <div className="flex-1 flex min-h-0">
        {tree && (
          <Tree
            downloads={all}
            queues={queues}
            filter={filter}
            onFilter={setFilter}
            onMenu={(at, f) => {
              setFilter(f);
              setMenu({ at, items: treeMenu(f) });
            }}
            onHide={() => setTree(false)}
            footer={browsers && connected.length === 0 && <ConnectBrowser />}
          />
        )}
        <DownloadTable
          rows={rows}
          progress={progress}
          selected={selected}
          onSelect={setSelected}
          sort={sort}
          onSort={setSort}
          onOpen={open}
          onMenu={(at, ids) => setMenu({ at, items: rowMenu(ids.map((id) => downloads!.get(id)).filter((d): d is Download => !!d)) })}
          empty={downloads && (all.length ? <p className="text-center text-muted mt-16">{query ? `Nothing matches “${query}”.` : "Nothing here."}</p> : <Welcome connected={connected.length > 0} />)}
        />
      </div>

      <footer className="flex items-center gap-4 h-[26px] px-2.5 border-t border-line-strong bg-surface-2 text-[12px] text-muted shrink-0">
        <span className="truncate">
          {picked.length > 1
            ? `${picked.length} of ${rows.length} selected, ${fmtBytes(picked.reduce((n, d) => n + (d.size ?? 0), 0))}`
            : picked[0]?.error
              ? describeError(picked[0].error).text
              : `${rows.length} ${rows.length === 1 ? "download" : "downloads"}`}
        </span>
        <span className="ml-auto text-fg tabular-nums">{active.length > 0 && `${active.length} running${speed ? `, ${fmtSpeed(speed)}` : ""}`}</span>
        <button
          aria-haspopup="menu"
          onClick={(e) => {
            if (menu) return setMenu(null);
            const r = e.currentTarget.getBoundingClientRect();
            const kb = settings?.speedLimitKbps ?? 0;
            const items = LIMITS.map((l): MenuItem => ({ label: l ? limitText(l) : "No speed limit", checked: l === kb, onClick: () => limit(l) }));
            if (!LIMITS.includes(kb)) items.push({ label: limitText(kb), checked: true, onClick: () => {} });
            setMenu({ at: { x: r.right - 260, y: r.top }, items: [...items, "separator", { label: "Another limit…", onClick: () => setDialog({ is: "settings", tab: "speed" }) }] });
          }}
          className={`flex items-center gap-1 h-5 px-1.5 rounded-lg hover:bg-hover hover:text-fg ${settings?.speedLimitKbps ? "text-warn font-medium" : ""}`}
        >
          <Gauge size={13} /> Speed limit: {limitText(settings?.speedLimitKbps ?? 0)} <ChevronDown size={12} />
        </button>
        {connected.length > 0 && (
          <button onClick={() => run(() => api.openBrowserSetupWindow())} title="Browsers that hand their downloads to Swoop" className="flex items-center gap-1 h-5 px-1.5 rounded-lg hover:bg-hover hover:text-fg">
            <Puzzle size={13} className="text-ok" /> {connected.map((b) => b.name.replace(/^(Google|Microsoft|Mozilla) /, "")).join(", ")}
          </button>
        )}
      </footer>

      {dragging && (
        <div className="absolute inset-2 z-40 rounded-2xl border-2 border-dashed border-accent bg-accent-soft/90 grid place-items-center pointer-events-none">
          <div className="text-center text-accent">
            <DownloadIcon size={36} className="mx-auto mb-2" />
            <div className="text-[16px] font-semibold">Drop the link to download it</div>
          </div>
        </div>
      )}

      {menu && <Menu anchor={menu.at} items={menu.items} onClose={() => setMenu(null)} />}
      {dialog?.is === "settings" && (
        <SettingsDialog
          initialTab={dialog.tab}
          onClose={() => {
            close();
            reloadSettings();
            reloadBrowsers();
          }}
        />
      )}
      {dialog?.is === "scheduler" && <SchedulerDialog queues={queues} onChanged={reloadQueues} onClose={close} />}
      {dialog?.is === "add" && <AddDialog onAdd={add} onClose={close} />}
      {dialog?.is === "delete" && <DeleteDialog items={dialog.items} onClose={close} run={run} />}
      {dialog?.is === "clean" && <CleanDialog count={all.filter((d) => d.status === "completed").length} onClose={close} run={run} />}
      {dialog?.is === "fix" && <FixLinkDialog item={dialog.item} onClose={close} run={run} />}
    </div>
  );
}

// ---------------------------------------------------------------------------

function Tool({ icon: Icon, label, color, menu, ...p }: { icon: typeof CirclePlus; label: string; color: string; menu?: boolean } & React.ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <button
      {...p}
      title={label}
      aria-haspopup={menu ? "menu" : undefined}
      className="flex flex-col items-center justify-center gap-1 h-[56px] min-w-[62px] px-1.5 rounded-lg enabled:hover:bg-hover enabled:active:bg-selected disabled:text-faint"
    >
      <span className="flex items-center">
        <Icon size={27} strokeWidth={1.7} fill="currentColor" fillOpacity={0.16} className={p.disabled ? "text-line-strong" : color} />
        {menu && <ChevronDown size={11} className="-mr-3 ml-0.5 text-faint" />}
      </span>
      <span className="text-[11.5px] leading-none whitespace-nowrap">{label}</span>
    </button>
  );
}

const Gap = () => <span className="w-px my-2 mx-1 bg-line shrink-0" />;

/** Offers the link on the clipboard whenever the window gets the focus. */
function ClipboardHint({ known, busy, onAdd }: { known: Download[]; busy: boolean; onAdd: (url: string) => boolean }) {
  const [link, setLink] = useState<string | null>(null);
  const seen = useRef(new Set<string>());
  useEffect(() => {
    const check = () => void api.clipboardLink().then(setLink).catch(() => {});
    check();
    window.addEventListener("focus", check);
    return () => window.removeEventListener("focus", check);
  }, []);
  if (!link || busy || seen.current.has(link) || known.some((d) => d.url === link || d.pageUrl === link)) return null;
  const close = () => {
    seen.current.add(link);
    setLink(null);
  };
  return (
    <div className="flex items-center gap-2.5 px-3 h-9 bg-accent-soft border-b border-line-strong shrink-0">
      <ClipboardPaste size={15} className="text-accent shrink-0" />
      <span className="text-muted shrink-0">You copied a link:</span>
      <span className="truncate font-medium" title={link}>{link}</span>
      <Button
        size="sm"
        variant="primary"
        className="ml-auto"
        onClick={() => {
          onAdd(link);
          close();
        }}
      >
        Download it
      </Button>
      <IconButton icon={X} label="Dismiss" className="size-7" onClick={close} />
    </div>
  );
}

function ConnectBrowser() {
  return (
    <button onClick={() => api.openBrowserSetupWindow()} className="m-2 p-2.5 text-left rounded-xl border border-warn/40 bg-warn-soft hover:brightness-[0.98]">
      <span className="flex items-center gap-2 font-semibold">
        <Puzzle size={15} className="text-warn" /> Connect your browser
      </span>
      <span className="block text-[12px] text-muted mt-0.5 leading-snug">So downloads and videos on web pages come to Swoop.</span>
    </button>
  );
}

function Welcome({ connected }: { connected: boolean }) {
  const line = (title: React.ReactNode, text: React.ReactNode) => (
    <li className="flex gap-3 py-2.5 border-t border-line first:border-0">
      <span className="w-[180px] shrink-0 font-medium">{title}</span>
      <span className="text-muted">{text}</span>
    </li>
  );
  return (
    <div className="mx-auto mt-14 w-[560px] max-w-full px-4">
      <div className="flex items-center gap-3 mb-4">
        <Logo size={44} />
        <div>
          <h1 className="text-[17px] font-semibold font-[family-name:var(--font-display)]">Your downloads appear here</h1>
          <p className="text-muted">There are three ways to start one.</p>
        </div>
      </div>
      <ul>
        {line(
          "Click it in your browser",
          connected ? (
            "Swoop takes over downloads by itself. Videos get a “Download this video” button."
          ) : (
            <>
              Connect your browser once, then downloads and videos come to Swoop by themselves.
              <div className="mt-2">
                <Button size="sm" variant="primary" icon={Puzzle} onClick={() => api.openBrowserSetupWindow()}>Connect browser</Button>
              </div>
            </>
          ),
        )}
        {line("Add URL", <>Paste the address of a file or of a page with a video. In this window, <Kbd>Ctrl</Kbd> + <Kbd>V</Kbd> does it in one go.</>)}
        {line("Copy a link", "When you copy the link of a file anywhere, Swoop offers to download it.")}
      </ul>
    </div>
  );
}

// ---------------------------------------------------------------------------

function AddDialog({ onAdd, onClose }: { onAdd: (text: string) => boolean; onClose: () => void }) {
  const [text, setText] = useState("");
  const box = useRef<HTMLTextAreaElement>(null);
  useEffect(() => {
    api.clipboardLink().then((l) => {
      if (!l || box.current?.value) return;
      setText(l);
      requestAnimationFrame(() => box.current?.select());
    });
  }, []);
  const go = () => onAdd(text) && onClose();
  return (
    <Modal
      title="Enter new address to download"
      icon={CirclePlus}
      width={580}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button variant="primary" disabled={!text.trim()} onClick={go}>OK</Button>
        </>
      }
    >
      <textarea
        ref={box}
        autoFocus
        aria-label="Address"
        placeholder="https://"
        value={text}
        rows={3}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey) {
            e.preventDefault();
            go();
          }
        }}
        className="w-full px-2.5 py-1.5 rounded-lg border border-line-strong bg-surface outline-none focus:border-accent focus:ring-2 focus:ring-accent/20 resize-y break-all"
      />
      <p className="text-[12px] text-muted mt-2">
        A file, or a page with a video. Several addresses go on a line each (Shift+Enter). For a numbered series write the range in brackets: <code>photo[001-120].jpg</code>
      </p>
    </Modal>
  );
}

type Run = (f: () => Promise<unknown>) => Promise<unknown>;

function DeleteDialog({ items, onClose, run }: { items: Download[]; onClose: () => void; run: Run }) {
  const [withFile, setWithFile] = useState(false);
  const finished = items.filter((d) => d.status === "completed").length;
  const go = async () => {
    onClose();
    await run(async () => {
      for (const d of items) await api.remove(d.id, withFile);
    });
  };
  return (
    <Modal
      title={items.length === 1 ? "Delete this download?" : `Delete ${items.length} downloads?`}
      icon={Trash2}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button autoFocus variant={withFile ? "danger" : "primary"} onClick={go}>{withFile ? "Delete with files" : "Delete from list"}</Button>
        </>
      }
    >
      <p className="mb-2">
        {items.length === 1 ? <b className="break-all">{items[0]!.fileName}</b> : `${items.length} downloads`} will be taken off the list.
        {finished < items.length && " What's been downloaded of unfinished ones is deleted."}
      </p>
      {finished > 0 && <Check checked={withFile} onChange={setWithFile} label={finished === 1 ? "Also delete the downloaded file from the disk" : "Also delete the downloaded files from the disk"} />}
    </Modal>
  );
}

function CleanDialog({ count, onClose, run }: { count: number; onClose: () => void; run: Run }) {
  return (
    <Modal
      title="Delete completed downloads from the list?"
      icon={BrushCleaning}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button autoFocus variant="primary" onClick={() => (onClose(), run(api.removeCompleted))}>Delete from list</Button>
        </>
      }
    >
      <p>{count === 1 ? "One finished download leaves" : `${count} finished downloads leave`} the list. The files stay where they are.</p>
    </Modal>
  );
}

function FixLinkDialog({ item, onClose, run }: { item: Download; onClose: () => void; run: Run }) {
  const [url, setUrl] = useNewLink(item);
  const go = async () => {
    onClose();
    await run(async () => {
      await api.refreshAddress(item.id, url.trim());
      await api.start(item.id);
    });
  };
  return (
    <Modal
      title="Refresh download address"
      subtitle={item.fileName}
      icon={Wrench}
      width={540}
      onClose={onClose}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button variant="primary" disabled={!isLink(url.trim())} onClick={go}>Use it and resume</Button>
        </>
      }
    >
      <p className="mb-2">The download carries on from where it stopped, with a new link:</p>
      <FixSteps item={item} url={url} onUrl={setUrl} onError={(e) => run(() => Promise.reject(e))} />
    </Modal>
  );
}
