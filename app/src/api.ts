import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";

export type Status = "queued" | "probing" | "downloading" | "paused" | "completed" | "failed";
export type Kind = "http" | "video";

export interface Download {
  id: number;
  url: string;
  pageUrl: string | null;
  fileName: string;
  destDir: string;
  category: string;
  status: Status;
  size: number | null;
  downloaded: number;
  headers: [string, string][];
  kind: Kind;
  videoFormat: string | null;
  queueId: number | null;
  description: string;
  error: string | null;
  resumable: boolean;
  addedAt: number;
  lastTryAt: number | null;
  completedAt: number | null;
  /** Not in the list: the user is still being asked about it. */
  hidden?: boolean;
}

export interface NewDownload {
  url: string;
  pageUrl?: string | null;
  fileName: string;
  destDir: string;
  category: string;
  size?: number | null;
  headers?: [string, string][];
  kind: Kind;
  queueId?: number | null;
  description?: string;
  resumable?: boolean;
}

export interface Segment {
  start: number;
  end: number;
  pos: number;
}

export interface Progress {
  id: number;
  status: Status;
  downloaded: number;
  total: number | null;
  speed: number;
  etaSecs: number | null;
  connections: number;
  segments: Segment[];
  fileName: string | null;
  phase: string | null;
  error: string | null;
}

export interface Settings {
  connections: number;
  maxRetries: number;
  speedLimitKbps: number;
  downloadRoot: string;
  useCategoryFolders: boolean;
  captureExtensions: string[];
  captureMinSizeKb: number;
  excludedSites: string[];
  showCaptureDialog: boolean;
  showProgressWindow: boolean;
  showCompleteDialog: boolean;
  clipboardMonitor: boolean;
  startWithWindows: boolean;
  /** Start in the tray along with a connected browser. */
  startWithBrowser: boolean;
  videoPanel: boolean;
  proxy: string | null;
  preferMp4: boolean;
  updateYtdlp: boolean;
  onboarded: boolean;
  videoPrefetch: boolean;
  /** "ask", or a remembered quality ("best", "h1080", "h720", "audio", ...). */
  videoClickAction: string;
  /** Downloads running at once; the rest wait. 0 = no limit. */
  maxDownloads: number;
  /** Scan finished programs, archives and documents with Windows Defender. */
  scanDownloads: boolean;
}

export type AfterQueue = "nothing" | "exit" | "sleep" | "shutdown";

export interface Queue {
  id: number;
  name: string;
  maxConcurrent: number;
  schedule: { startTime: string | null; stopTime: string | null; days: number[] } | null;
  afterDone: AfterQueue;
  running: boolean;
}

export interface DownloadCapture {
  type: "download";
  url: string;
  referrer?: string | null;
  pageUrl?: string | null;
  cookies?: string | null;
  userAgent?: string | null;
  fileName?: string | null;
  fileSize?: number | null;
  mime?: string | null;
  /** From the clipboard: nothing is fetched until the user agrees. */
  copied?: boolean;
  /** The download this asks about; it's already running. */
  downloadId?: number | null;
}

/** The answer to "Download file info"; what's left out stays as it is. */
export interface Decision {
  fileName?: string;
  destDir?: string;
  category?: string;
  description?: string;
  /** False: "Download later". */
  start: boolean;
  queueId?: number | null;
}

export interface MediaStream {
  url: string;
  kind: "hls" | "dash" | "file";
  mime?: string | null;
  size?: number | null;
  /** The page's player has this one open. */
  playing?: boolean;
}

export interface VideoCapture {
  type: "video";
  pageUrl: string;
  title?: string | null;
  streams: MediaStream[];
}

export interface LinksCapture {
  type: "links";
  /** Empty for addresses of different sites. */
  pageUrl: string;
  /** Typed into "Add URL", so all of them are wanted. */
  typed?: boolean;
  links: { url: string; text: string }[];
  cookies?: string | null;
  userAgent?: string | null;
}

export type Pending = DownloadCapture | VideoCapture | LinksCapture;

export interface VideoChoice {
  id: string;
  label: string;
  height: number | null;
  size: number | null;
  /** `size` is worked out, not known. */
  approx?: boolean;
  ext?: string | null;
}

export interface VideoInfoResult {
  info: {
    title: string;
    thumbnail: string | null;
    duration: number | null;
    extractor: string;
    webpageUrl: string;
    isLive: boolean;
    choices: VideoChoice[];
  } | null;
  sourceUrl: string | null;
  error: string | null;
  title: string | null;
  pageUrl: string;
  streams: MediaStream[];
}

export interface ToolStatus {
  ytdlp: string | null;
  ffmpeg: string | null;
  nativeHost: string | null;
  extensionDir: string | null;
  chromeExtensionId: string;
  firefoxExtensionId: string;
  version: string;
}

export interface BrowserStatus {
  id: string;
  name: string;
  exe: string;
  engine: "chromium" | "firefox";
  connectedAt: number | null;
  extensionPath: string | null;
  signedXpi: boolean;
}

export const api = {
  list: () => invoke<Download[]>("list_downloads"),
  get: (id: number) => invoke<Download | null>("get_download", { id }),
  addMany: (downloads: NewDownload[], start: boolean) => invoke<number[]>("add_many", { downloads, start }),
  /** Answers "Download file info"; returns the download this window goes on to show, if any. */
  decide: (token: string, decision: Decision) => invoke<number | null>("decide_download", { token, decision }),
  /** Opens the window with every quality and file for a video that failed. */
  videoOptions: (id: number) => invoke<void>("video_options", { id }),
  /** Opens a download's own window. */
  show: (id: number) => invoke<void>("show_download", { id }),
  /** Opens the web page a download came from. */
  openPage: (id: number) => invoke<void>("open_page", { id }),
  quit: () => invoke<void>("quit"),
  start: (id: number) => invoke<void>("start_download", { id }),
  pause: (id: number) => invoke<void>("pause_download", { id }),
  pauseAll: () => invoke<void>("pause_all"),
  remove: (id: number, deleteFile: boolean) => invoke<void>("delete_download", { id, deleteFile }),
  removeCompleted: () => invoke<void>("delete_completed"),
  refreshAddress: (id: number, url: string) => invoke<void>("refresh_address", { id, url }),
  openFile: (id: number) => invoke<void>("open_file", { id }),
  openFolder: (id: number) => invoke<void>("open_folder", { id }),
  placement: (fileName: string) => invoke<{ category: string; destDir: string }>("placement_for", { fileName }),
  settings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invoke<void>("save_settings", { settings }),
  queues: () => invoke<Queue[]>("list_queues"),
  saveQueue: (queue: Queue) => invoke<number>("save_queue", { queue }),
  deleteQueue: (id: number) => invoke<void>("delete_queue", { id }),
  startQueue: (id: number) => invoke<void>("start_queue", { id }),
  stopQueue: (id: number) => invoke<void>("stop_queue", { id }),
  setQueue: (id: number, queueId: number | null) => invoke<void>("set_download_queue", { id, queueId }),
  pending: (token: string) => invoke<Pending>("get_pending", { token }),
  closePending: (token: string) => invoke<void>("close_pending", { token }),
  videoInfo: (token: string) => invoke<VideoInfoResult>("video_info", { token }),
  addVideo: (a: {
    token: string;
    /** Null while it isn't known yet: finding the video is the download's first step then. */
    sourceUrl: string | null;
    choice: string;
    fileName: string;
    destDir: string;
    start: boolean;
    queueId: number | null;
  }) => invoke<number>("add_video", a),
  addStreamDirect: (a: { token: string; url: string; fileName: string; destDir: string; start: boolean }) =>
    invoke<number>("add_stream_direct", a),
  tools: () => invoke<ToolStatus>("tool_status"),
  /** What was typed into "Add URL": a file's address, a video page's, a numbered series, or several, a line each. */
  captureUrl: (url: string) => invoke<void>("capture_url", { url }),
  /** An address that turned out to be a web page: opens the window with the videos on it. */
  findVideos: (url: string) => invoke<void>("find_videos", { url }),
  browsers: () => invoke<BrowserStatus[]>("list_browsers"),
  /** Opens the browser and copies its extensions-page address (returned). */
  openBrowserSetup: (id: string) => invoke<string | null>("open_browser_setup", { id }),
  revealExtension: (id: string) => invoke<void>("reveal_extension", { id }),
  about: () => invoke<{ version: string; projectUrl: string; supportUrl: string; supportEmail: string }>("about"),
  openLink: (which: "project" | "issues" | "releases" | "support") => invoke<void>("open_link", { which }),
  takeBrowserSelection: () => invoke<string[]>("take_browser_selection"),
  clipboardLink: () => invoke<string | null>("clipboard_link"),
  openBrowserSetupWindow: (selected: string[] = []) => invoke<void>("open_browser_setup_window", { selected }),
};

export const MAIN_QUEUE = 1;

let own: ReturnType<typeof getCurrentWindow> | undefined;
/**
 * This window, always as the same object. Tauri's own function makes a new one
 * each time, and an effect that depends on that runs again at every drawing:
 * the progress window used to keep four processor cores busy that way.
 */
export const thisWindow = () => (own ??= getCurrentWindow());

export function fmtBytes(n: number | null | undefined): string {
  if (n == null) return "";
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(v < 10 ? 2 : v < 100 ? 1 : 0)} ${units[i]}`;
}

export function fmtSpeed(bps: number): string {
  return bps > 0 ? `${fmtBytes(Math.round(bps))}/s` : "";
}

export function fmtEta(secs: number | null | undefined): string {
  if (secs == null || !isFinite(secs)) return "";
  if (secs < 60) return `${Math.round(secs)} sec`;
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  return h > 0 ? `${h} hr ${m} min` : `${m} min ${s.toString().padStart(2, "0")} sec`;
}

export function fmtDate(unix: number | null | undefined): string {
  if (!unix) return "";
  return new Date(unix * 1000).toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export function percent(done: number, total: number | null | undefined): number | null {
  return total ? Math.min(100, (done / total) * 100) : null;
}

export function joinPath(dir: string, name: string): string {
  return dir.endsWith("\\") || dir.endsWith("/") ? dir + name : `${dir}\\${name}`;
}

export type FixAction = "fix-link" | "retry" | "settings" | null;

/** Turns engine/yt-dlp error text into plain language plus the most useful next step. */
export function describeError(raw: string | null | undefined): { text: string; action: FixAction } {
  const e = (raw ?? "").toLowerCase();
  if (!e) return { text: "Something went wrong.", action: "retry" };
  if (e.includes("link expired") || e.includes("http 401") || e.includes("http 403") || e.includes("http 410"))
    return { text: "The link expired or needs you to be signed in.", action: "fix-link" };
  if (e.includes("http 404")) return { text: "The file isn't on the server any more.", action: "fix-link" };
  if (e.includes("drm") || e.includes("ran out of space")) return { text: raw!, action: e.includes("drm") ? null : "retry" };
  if (e.includes("isn't supported for video") || e.includes("unsupported url")) return { text: "This site isn't supported for video downloads.", action: null };
  if (e.includes("yt-dlp was not found")) return { text: "Video downloads need yt-dlp, which wasn't found.", action: "settings" };
  if (e.includes("disk error") || e.includes("space")) return { text: "Couldn't save the file. Check free space and the folder.", action: "retry" };
  if (e.includes("not a bot")) return { text: "YouTube wants to be sure that you're not a bot. Sign in to YouTube in your browser, then try again.", action: "retry" };
  if (e.includes("http 429")) return { text: "The website has had too many requests. Wait a while, then try again.", action: "retry" };
  if (e.includes("http 5")) return { text: "The website's server had a problem.", action: "retry" };
  if (e.includes("network") || e.includes("connection") || e.includes("timed out") || e.includes("dns"))
    return { text: "Connection problem. Check your internet and try again.", action: "retry" };
  return { text: raw!.replace(/^error:\s*/i, ""), action: "retry" };
}

/** What a running download is doing when it isn't receiving data; `short` for a column of the list. */
export function phaseText(phase: string | null | undefined, short = false): string {
  switch (phase) {
    case "Looking":
      return short ? "Finding it…" : "Finding the video…";
    case "Starting":
      return "Starting…";
    case "Waiting":
      return short ? "Waiting…" : "Waiting for the site to open it…";
    case "Processing":
      return short ? "Joining…" : "Joining picture and sound…";
    default:
      return phase ?? "";
  }
}
