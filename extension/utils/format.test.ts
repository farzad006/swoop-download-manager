import { describe, expect, it } from "vitest";
import type { Choice } from "./bridge";
import { bytes, choiceFor, clickHint, fileItems, qualityItems } from "./format";

const c = (id: string, size: number | null = null, approx = false): Choice => {
  const height = Number(id.slice(1)) || null;
  return { id, label: height ? `${height}p` : id, height: id === "best" ? 1080 : height, size, approx, ext: id === "audio" ? "mp3" : "mp4" };
};
const MB = 1024 * 1024;
const list = [c("best", 245 * MB), c("h1080", 245 * MB), c("h720", 90 * MB, true), c("h360"), c("audio", 4 * MB)];

describe("the quality list", () => {
  it("shows every quality with its type and size", () => {
    expect(qualityItems(list)).toEqual([
      { id: "h1080", label: "1080p Full HD", type: "MP4", size: "245 MB" },
      { id: "h720", label: "720p HD", type: "MP4", size: "~90 MB" },
      { id: "h360", label: "360p", type: "MP4", size: "" },
      { id: "audio", label: "Audio only", type: "MP3", size: "4.0 MB" },
    ]);
  });
  it("keeps Best when it's all there is", () => {
    expect(qualityItems([c("best"), c("audio")]).map((i) => i.id)).toEqual(["best", "audio"]);
  });
  it("says what a click will get", () => {
    const hint = (videoClickAction: string) => clickHint(list, { videoClickAction });
    expect(hint("best")).toBe("1080p · 245 MB");
    expect(hint("h480"), "no 480p: the next lower one").toBe("360p");
    expect(hint("audio")).toBe("Audio · 4.0 MB");
    expect(hint("ask"), "opens the list instead").toBe("");
    expect(choiceFor(list, "h240")?.id, "nothing that low").toBe("best");
  });
});

describe("the files of a page", () => {
  it("are listed biggest first, without the streams", () => {
    const f = (url: string, kind: "file" | "hls", size: number | null, mime: string | null = null) => ({ url, kind, size, mime });
    const items = fileItems([f("https://x/a.webm", "file", 5 * MB), f("https://x/m.m3u8", "hls", null), f("https://x/b", "file", 60 * MB, "video/mp4"), f("https://x/c", "file", 1 * MB, "audio/mpeg")]);
    expect(items.map((i) => [i.label, i.type, i.size])).toEqual([
      ["Video file", "MP4", "60 MB"],
      ["Video file 2", "WEBM", "5.0 MB"],
      ["Audio file 3", "MP3", "1.0 MB"],
    ]);
    expect(items[0]!.id).toBe("file:https://x/b");
  });
});

describe("bytes", () => {
  it("rounds to what's worth reading", () => {
    expect([null, 0, 900, 2048, 1.5 * MB, 12.4 * MB, 3.21 * 1024 * MB].map(bytes)).toEqual(["", "", "900 B", "2 KB", "1.5 MB", "12 MB", "3.2 GB"]);
  });
});
