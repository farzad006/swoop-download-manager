/** How qualities and files are shown, on the page and in the toolbar popup. */

import type { Choice } from "./bridge";
import { extensionOf, type AppConfig, type MediaHit } from "./rules";

export function bytes(n: number | null | undefined): string {
  if (!n) return "";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024;
    i++;
  }
  return `${n.toFixed(n < 10 && i > 1 ? 1 : 0)} ${units[i]}`;
}

/** One line of the quality list. */
export interface Item {
  /** What a click asks for: a quality's id, or `file:<address>`. */
  id: string;
  label: string;
  type: string;
  size: string;
}

const NAMES: Record<number, string> = { 720: "HD", 1080: "Full HD", 1440: "2K", 2160: "4K", 4320: "8K" };

const sizeOf = (c: Choice) => (c.size && c.approx ? `~${bytes(c.size)}` : bytes(c.size));

/** The qualities as a list. "Best" is left out: it's the first one below it. */
export function qualityItems(choices: Choice[]): Item[] {
  const heights = choices.some((c) => c.id.startsWith("h"));
  return choices
    .filter((c) => c.id !== "best" || !heights)
    .map((c) => {
      const name = c.id.startsWith("h") && c.height ? NAMES[c.height] : undefined;
      return { id: c.id, label: c.id === "audio" ? "Audio only" : name ? `${c.label} ${name}` : c.label, type: (c.ext ?? "").toUpperCase(), size: sizeOf(c) };
    });
}

/** The quality a click gets for the setting `action`, as Swoop picks it: that one, else the next lower, else the best. */
export function choiceFor(choices: Choice[], action: string): Choice | undefined {
  const by = (id: string) => choices.find((c) => c.id === id);
  const want = Number(/^h(\d+)$/.exec(action)?.[1]);
  const lower = choices.filter((c) => c.id.startsWith("h") && c.height && c.height <= want).sort((a, b) => b.height! - a.height!)[0];
  return by(action) ?? (want ? lower : undefined) ?? by("best");
}

/** What a click on the button gets, in a few characters: "1080p · 245 MB". */
export function clickHint(choices: Choice[], cfg: Pick<AppConfig, "videoClickAction">): string {
  if (cfg.videoClickAction === "ask") return "";
  const c = choiceFor(choices, cfg.videoClickAction);
  if (!c) return "";
  const what = c.id === "audio" ? "Audio" : c.height ? `${c.height}p` : "";
  return [what, sizeOf(c)].filter(Boolean).join(" · ");
}

/** The video files a page loaded, biggest first. */
export function fileItems(files: MediaHit[]): Item[] {
  return files
    .filter((f) => f.kind === "file")
    .sort((a, b) => (b.size ?? 0) - (a.size ?? 0))
    .slice(0, 5)
    .map((f, i) => {
      const sound = f.mime?.startsWith("audio/");
      return { id: `file:${f.url}`, label: `${sound ? "Audio" : "Video"} file${i ? ` ${i + 1}` : ""}`, type: fileType(f), size: bytes(f.size) };
    });
}

/** `MP4`, from what the server said it is or else its address. */
export function fileType(f: MediaHit): string {
  const said = /^(?:video|audio)\/(?:x-)?(\w+)/.exec(f.mime ?? "")?.[1]?.toUpperCase();
  const names: Record<string, string> = { MPEG: "MP3", QUICKTIME: "MOV", MATROSKA: "MKV", MP2T: "TS" };
  return (said && (names[said] ?? said)) || extensionOf(f.url) || "MP4";
}
