// Dev-only stand-in for the Rust backend so the UI can be previewed in a plain
// browser (`npm run dev`, open http://localhost:1420). Never bundled into the app:
// main.tsx only imports it when import.meta.env.DEV and Tauri is absent.
import { emit } from "@tauri-apps/api/event";
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import type { Download, Progress, Queue, Settings } from "../api";

const MB = 1024 * 1024;
const now = Math.floor(Date.now() / 1000);
const dl = (p: Partial<Download> & Pick<Download, "id" | "fileName" | "category" | "status">): Download => ({
  url: `https://downloads.example.com/${encodeURIComponent(p.fileName)}`,
  pageUrl: null,
  destDir: `C:\\Users\\you\\Downloads\\${p.category}`,
  size: null,
  downloaded: 0,
  headers: [],
  kind: "http",
  videoFormat: null,
  queueId: null,
  description: "",
  error: null,
  resumable: true,
  addedAt: now - p.id * 3600,
  lastTryAt: now - p.id * 3000,
  completedAt: null,
  ...p,
});

const downloads: Download[] = [
  dl({ id: 1, fileName: "ubuntu-26.04-desktop-amd64.iso", category: "Compressed", status: "downloading", size: 6144 * MB, downloaded: 2310 * MB }),
  dl({ id: 2, fileName: "Big Buck Bunny (1080p).mp4", category: "Video", status: "downloading", kind: "video", size: 412 * MB, downloaded: 98 * MB, description: "Big Buck Bunny" }),
  dl({ id: 3, fileName: "vlc-4.0.0-win64.exe", category: "Programs", status: "completed", size: 44 * MB, downloaded: 44 * MB, completedAt: now - 7200 }),
  dl({ id: 4, fileName: "annual-report-2026.pdf", category: "Documents", status: "completed", size: 8.4 * MB, downloaded: 8.4 * MB }),
  dl({ id: 5, fileName: "podcast-episode-212.mp3", category: "Music", status: "paused", size: 96 * MB, downloaded: 31 * MB }),
  dl({ id: 6, fileName: "dataset-full.tar.zst", category: "Compressed", status: "failed", size: 2048 * MB, downloaded: 400 * MB, error: "link expired or access denied (HTTP 403); refresh the download address" }),
  dl({ id: 7, fileName: "nightly-build.zip", category: "Compressed", status: "queued", queueId: 1, size: 310 * MB }),
  dl({ id: 8, fileName: "Lecture 4 - Limits and continuity.mp4", category: "Video", status: "failed", kind: "video", pageUrl: "https://videos.example.com/watch?v=l4", description: "Lecture 4", error: "This video is private." }),
  // Still being asked about ("Download file info").
  dl({ id: 99, url: "https://github.com/videolan/vlc/releases/download/4.0.0/vlc-4.0.0-win64.zip", fileName: "vlc-4.0.0-win64.zip", category: "Compressed", status: "downloading", size: 50 * MB, downloaded: 0, hidden: true }),
];
// ?many=1: a long list.
if (location.search.includes("many"))
  for (let i = 0; i < 3000; i++) downloads.push(dl({ id: 100 + i, fileName: `photo-${String(i).padStart(4, "0")}.jpg`, category: "General", status: "completed", size: (i % 90) * 100_000, downloaded: 0 }));

const settings: Settings & { connectedBrowsers: object } = {
  connections: 8,
  maxRetries: 10,
  speedLimitKbps: 0,
  downloadRoot: "C:\\Users\\you\\Downloads",
  useCategoryFolders: true,
  captureExtensions: "3GP 7Z AAC APK AVI EXE ISO MKV MP3 MP4 MSI PDF RAR ZIP".split(" "),
  captureMinSizeKb: 0,
  excludedSites: ["*.update.microsoft.com"],
  showCaptureDialog: true,
  showProgressWindow: true,
  showCompleteDialog: true,
  clipboardMonitor: true,
  startWithWindows: false,
  startWithBrowser: true,
  videoPanel: true,
  proxy: null,
  preferMp4: true,
  updateYtdlp: true,
  connectedBrowsers: {},
  videoPrefetch: true,
  videoClickAction: "ask",
  maxDownloads: 4,
  scanDownloads: false,
  // Preview the welcome tour with ?onboarding=1
  onboarded: !location.search.includes("onboarding"),
};

const queues: Queue[] = [
  { id: 1, name: "Main download queue", maxConcurrent: 2, schedule: { startTime: "02:00", stopTime: "07:00", days: [1, 2, 3, 4, 5] }, afterDone: "nothing", running: false },
];

const ext = "C:\\Users\\you\\AppData\\Local\\Swoop\\extension";
const browsers = [
  { id: "chrome", name: "Google Chrome", exe: "chrome.exe", engine: "chromium", connectedAt: null, extensionPath: `${ext}\\chrome-mv3`, signedXpi: false },
  { id: "edge", name: "Microsoft Edge", exe: "msedge.exe", engine: "chromium", connectedAt: now - 60, extensionPath: `${ext}\\chrome-mv3`, signedXpi: false },
  { id: "opera", name: "Opera", exe: "opera.exe", engine: "chromium", connectedAt: null as number | null, extensionPath: `${ext}\\chrome-mv3`, signedXpi: false },
  { id: "firefox", name: "Mozilla Firefox", exe: "firefox.exe", engine: "firefox", connectedAt: null, extensionPath: `${ext}\\firefox-mv2\\manifest.json`, signedXpi: false },
];

export function installMockBackend() {
  // Simulate the extension reporting in from Opera a few seconds after opening setup.
  if (location.hash.startsWith("#/browsers")) {
    setTimeout(() => {
      browsers[2].connectedAt = Math.floor(Date.now() / 1000);
      emit("browser-connected", "opera");
    }, 4000);
  }
  const label = location.hash.startsWith("#/progress") ? "progress-1" : "main";
  const update = (id: number, change: Partial<Download>) => {
    const d = downloads.find((d) => d.id === id);
    if (d) emit("download-updated", { ...Object.assign(d, change) });
  };
  mockWindows(label);
  mockIPC(
    async (cmd, args: any) => {
      switch (cmd) {
        case "list_downloads":
          return location.search.includes("empty") ? [] : downloads.filter((d) => !d.hidden);
        case "get_download":
          return downloads.find((d) => d.id === args.id) ?? null;
        case "delete_download": {
          const i = downloads.findIndex((d) => d.id === args.id);
          if (i >= 0) downloads.splice(i, 1);
          emit("download-removed", args.id);
          return null;
        }
        case "start_download":
          return update(args.id, { status: "downloading", error: null });
        case "pause_download":
          return update(args.id, { status: "paused" });
        case "pause_all":
          return downloads.filter((d) => d.status === "downloading").forEach((d) => update(d.id, { status: "paused" }));
        case "delete_completed":
          for (const d of downloads.filter((d) => d.status === "completed")) {
            downloads.splice(downloads.indexOf(d), 1);
            emit("download-removed", d.id);
          }
          return null;
        case "decide_download":
          update(99, { ...args.decision, status: args.decision.start ? "downloading" : "queued", hidden: false });
          return args.decision.start ? 99 : null;
        case "set_download_queue":
          return update(args.id, { queueId: args.queueId, status: args.queueId ? "queued" : "paused" });
        case "start_queue":
        case "stop_queue":
          queues.find((q) => q.id === args.id)!.running = cmd === "start_queue";
          return emit("queues-changed");
        case "get_settings":
          return structuredClone(settings);
        case "save_settings":
          Object.assign(settings, args.settings);
          return null;
        case "take_browser_selection":
          return ["chrome", "edge"];
        case "clipboard_link":
          return location.search.includes("clip") ? "https://releases.example.org/tools/setup-2.4.1.exe" : null;
        case "capture_url":
          return null;
        case "list_queues":
          return queues;
        case "tool_status":
          return { ytdlp: "C:\\Tools\\yt-dlp.exe", ffmpeg: "C:\\Tools\\ffmpeg.exe", nativeHost: "C:\\Program Files\\Swoop\\swoop-host.exe", extensionDir: "C:\\Users\\you\\AppData\\Local\\Swoop\\extension", chromeExtensionId: "fhnkijclhenhpkpllphcclallnnkkiib", firefoxExtensionId: "swoop@alistudio", version: "0.1.0" };
        case "placement_for": {
          const ext = String(args.fileName).split(".").pop()?.toLowerCase();
          const category = ext === "mp4" ? "Video" : ext === "mp3" ? "Music" : ext === "zip" ? "Compressed" : "General";
          return { category, destDir: category === "General" ? settings.downloadRoot : `${settings.downloadRoot}\\${category}` };
        }
        case "about":
          return { version: "1.0.0", projectUrl: "https://github.com/", supportUrl: "https://www.amazon.in/", supportEmail: "farzad006@gmail.com" };
        case "list_browsers":
          // Fresh objects each call, like real IPC (same refs would skip React updates).
          return structuredClone(browsers);
        case "get_pending":
          if (location.hash.startsWith("#/grabber"))
            return {
              type: "links",
              pageUrl: "https://photos.example.com/album/",
              links: ["zip", "mp4", "pdf", "jpg", "exe"].flatMap((e, k) => Array.from({ length: 9 }, (_, i) => ({ url: `https://photos.example.com/files/item-${k}${i}.${e}`, text: `Item ${k}${i}` }))),
            };
          return location.hash.startsWith("#/video")
            ? {
                type: "video",
                pageUrl: "https://videos.example.com/watch?v=abc",
                title: "Big Buck Bunny",
                // What the browser was playing, plus a short hover preview that's left out.
                streams: [
                  { url: "https://cdn.example.com/media/659700/659700.mp4", kind: "file", mime: "video/mp4", size: null, playing: true },
                  { url: "https://cdn.example.com/previews/659701.mp4", kind: "file", mime: "video/mp4", size: 400_000 },
                ],
              }
            : { type: "download", url: "https://github.com/videolan/vlc/releases/download/4.0.0/vlc-4.0.0-win64.zip", fileName: null, fileSize: null, downloadId: 99 };
        case "video_info":
          // ?slow=1: a site where yt-dlp takes a while.
          if (new URLSearchParams(location.search).has("slow")) await new Promise((r) => setTimeout(r, 6000));
          // ?locked=1: a streaming service.
          if (new URLSearchParams(location.search).has("locked"))
            return { info: null, sourceUrl: null, error: "Netflix locks its videos with copy protection (DRM), so no download manager can save them. To watch offline, use the download button in the Netflix app.", title: "Some film", pageUrl: "https://www.netflix.com/watch/1", streams: [] };
          // ?misread=1: yt-dlp misread the player; Swoop found the files on the page itself.
          if (new URLSearchParams(location.search).has("misread"))
            return {
              info: null,
              sourceUrl: null,
              error: "The video downloader couldn't make sense of this page's video player.",
              title: "Big Buck Bunny",
              pageUrl: "https://videos.example.com/video/abc/",
              streams: [
                { url: "https://s51.cdn.example.com/pubs/6af1.7598/1080.mp4", kind: "file", mime: "video/mp4", size: 859 * MB },
                { url: "https://s51.cdn.example.com/pubs/6af1.7598/720.mp4", kind: "file", mime: "video/mp4", size: 370 * MB },
                { url: "https://s51.cdn.example.com/pubs/6af1.7598/360.mp4", kind: "file", mime: "video/mp4", size: 145 * MB },
              ],
            };
          return {
            info: {
              title: "Big Buck Bunny",
              thumbnail: null,
              duration: 596,
              extractor: "Generic",
              webpageUrl: "https://videos.example.com/watch?v=abc",
              isLive: false,
              choices: [
                { id: "best", label: "Best quality", height: 2160, size: 1_310_720_000 },
                { id: "h2160", label: "2160p (4K)", height: 2160, size: 1_310_720_000, ext: "webm" },
                { id: "h1080", label: "1080p", height: 1080, size: 412 * MB },
                { id: "h720", label: "720p", height: 720, size: 210 * MB, approx: true },
                { id: "h360", label: "360p", height: 360, size: 61 * MB },
                { id: "audio", label: "Audio only (MP3)", height: null, size: 9 * MB },
              ],
            },
            sourceUrl: "https://videos.example.com/watch?v=abc",
            error: null,
            title: "Big Buck Bunny",
            pageUrl: "https://videos.example.com/watch?v=abc",
            streams: [],
          };
        default:
          return null;
      }
    },
    { shouldMockEvents: true },
  );

  // Simulated live progress for the two running downloads.
  const segs = (size: number, done: number, n: number) =>
    Array.from({ length: n }, (_, i) => {
      const start = Math.floor((size / n) * i);
      const end = Math.floor((size / n) * (i + 1));
      return { start, end, pos: Math.min(end, start + Math.floor((done / n) * (0.6 + 0.8 * ((i * 37) % 10) / 10))) };
    });
  setInterval(() => {
    for (const d of downloads.filter((x) => x.status === "downloading")) {
      d.downloaded = Math.min(d.size!, d.downloaded + (d.kind === "video" ? 3 : 11) * MB);
      const speed = (d.kind === "video" ? 6 : 22) * MB * (0.9 + Math.random() * 0.2);
      const p: Progress = {
        id: d.id,
        status: "downloading",
        downloaded: d.downloaded,
        total: d.size,
        speed,
        etaSecs: Math.round((d.size! - d.downloaded) / speed),
        connections: d.kind === "video" ? 0 : 8,
        segments: segs(d.size!, d.downloaded, 8),
        fileName: d.fileName,
        phase: null,
        error: null,
      };
      emit("progress", p);
    }
  }, 500);
}
