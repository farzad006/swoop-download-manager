import { describe, expect, it } from "vitest";
import { tidyAddress, videoPageOf } from "./pages";

describe("videoPageOf", () => {
  it("strips a video page's address down to the video", () => {
    const cases: [string, string][] = [
      ["https://www.youtube.com/watch?list=PL1&v=dQw4w9WgXcQ&t=42s", "https://www.youtube.com/watch?v=dQw4w9WgXcQ"],
      ["https://www.youtube.com/shorts/dQw4w9WgXcQ?feature=share", "https://www.youtube.com/shorts/dQw4w9WgXcQ"],
      ["https://youtu.be/dQw4w9WgXcQ?si=abc", "https://youtu.be/dQw4w9WgXcQ"],
      ["https://player.vimeo.com/video/76979871?h=8272103f6e&autoplay=1", "https://player.vimeo.com/video/76979871?h=8272103f6e"],
      ["https://x.com/user/status/1234567890/photo/1", "https://x.com/user/status/1234567890"],
      ["https://www.instagram.com/someone/reel/Cabc_123-x/?igsh=1", "https://www.instagram.com/someone/reel/Cabc_123-x"],
      ["https://www.facebook.com/watch/?v=1234&ref=sharing", "https://www.facebook.com/watch/?v=1234"],
      ["https://www.reddit.com/r/videos/comments/1abcde/a_title/", "https://www.reddit.com/r/videos/comments/1abcde"],
    ];
    for (const [url, page] of cases) {
      expect(videoPageOf(url), url).toBe(page);
      expect(videoPageOf(page), "stays as it is").toBe(page);
    }
  });
  it("knows a feed, a channel or any other page from a video", () => {
    for (const url of [
      "https://www.youtube.com/",
      "https://www.youtube.com/watch",
      "https://www.youtube.com/@channel/videos",
      "https://www.youtube.com/results?search_query=v",
      "https://x.com/home",
      "https://www.instagram.com/reels/",
      "https://www.instagram.com/reels/audio/12345678/",
      "https://www.facebook.com/watch/",
      "https://www.reddit.com/r/videos/",
      "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
      "https://example.com/video/1",
      "javascript:void(0)",
      "not an address",
    ]) {
      expect(videoPageOf(url), url).toBeNull();
    }
  });
});

describe("tidyAddress", () => {
  it("drops only what doesn't matter", () => {
    expect(tidyAddress("https://example.com/v?id=7&utm_source=x&fbclid=1#comments")).toBe("https://example.com/v?id=7");
    expect(tidyAddress("https://example.com/app#/watch/7")).toBe("https://example.com/app#/watch/7");
    expect(tidyAddress("https://m.youtube.com/watch?v=dQw4w9WgXcQ&t=1")).toBe("https://m.youtube.com/watch?v=dQw4w9WgXcQ");
    expect(tidyAddress("about:blank")).toBe("about:blank");
  });
  it("two addresses of the same video become one", () => {
    const at = (t: string) => tidyAddress(`https://www.youtube.com/watch?v=dQw4w9WgXcQ${t}`);
    expect(at("&t=10s")).toBe(at("&pp=abc#x"));
  });
});
