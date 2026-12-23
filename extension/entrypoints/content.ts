import { browser } from "wxt/browser";
import type { NativeReply, VideoState } from "@/utils/bridge";
import { clickHint, fileItems, qualityItems } from "@/utils/format";
import { answerMessages } from "@/utils/native";
import { linkedPage, saysVideo, tidyAddress, videoPageOf } from "@/utils/pages";
import { Panel, type PanelList } from "@/utils/panel";
import { DEFAULT_CONFIG, type AppConfig, type MediaHit } from "@/utils/rules";

/** Smaller players are adverts and previews. */
const MIN_W = 240;
const MIN_H = 135;
/** Swoop remembers what it looked up for an hour. */
const ASK_AGAIN = 50 * 60_000;
/** How long a video in a feed has to hold the attention before it's looked up. */
const FEED_WAIT = 1500;

export default defineContentScript({
  matches: ["<all_urls>"],
  allFrames: true,
  matchAboutBlank: true,
  runAt: "document_end",

  async main(ctx) {
    // Pages open since before an update still have the old copy of this script.
    const shared = window as { __swoopStop?: () => void };
    shared.__swoopStop?.();
    const off = new AbortController();
    const { signal } = off;
    const stop = () => off.abort();
    shared.__swoopStop = stop;
    ctx.onInvalidated(stop);

    const tell = (msg: object): Promise<any> => {
      try {
        return browser.runtime.sendMessage(msg).catch((e: Error) => ({ ok: false, error: e.message }));
      } catch {
        return Promise.resolve({ ok: false, error: "Swoop was updated. Reload this page, then try again." });
      }
    };

    // Alt+click lets the browser keep a download, like IDM.
    addEventListener("click", (e) => e.altKey && (e.composedPath()[0] as Element)?.closest?.("a[href]") && tell({ type: "bypass" }), { capture: true, signal });

    const { config, quietSites } = await browser.storage.local.get(["config", "quietSites"]);
    let cfg: AppConfig = { ...DEFAULT_CONFIG, ...(config as object) };
    let quiet = isQuiet(quietSites);
    const onSettings = (changed: Record<string, { newValue?: unknown }>) => {
      if (changed.config) cfg = { ...DEFAULT_CONFIG, ...(changed.config.newValue as object) };
      if (changed.quietSites) quiet = isQuiet(changed.quietSites.newValue);
      if (changed.config || changed.quietSites) refresh();
    };
    browser.storage.local.onChanged.addListener(onSettings);

    // ---- the players on the page ----
    const light = document.getElementsByTagName("video");
    const roots = new Set<ShadowRoot>();
    const players = () => [...light, ...[...roots].flatMap((r) => (r.host.isConnected ? [...r.querySelectorAll("video")] : []))];

    /** Where a video is, or is going to be: YouTube keeps it above its player, which cuts it off, until a moment after it starts. */
    function boxOf(v: HTMLVideoElement): DOMRect {
      const own = v.getBoundingClientRect();
      for (let e = v.parentElement, i = 0; e && i < 4; e = e.parentElement, i++) {
        const box = e.getBoundingClientRect();
        if (box.width < MIN_W || box.height < MIN_H) continue;
        const apart = box.bottom <= own.top || box.top >= own.bottom || box.right <= own.left || box.left >= own.right;
        // Others let theirs float in a corner while the page is scrolled: that one is where it looks to be.
        return apart && getComputedStyle(e).overflow !== "visible" && getComputedStyle(v).position !== "fixed" ? box : own;
      }
      return own;
    }
    const fits = (v: HTMLVideoElement) => {
      const r = boxOf(v);
      return v.isConnected && !document.fullscreenElement && r.width >= MIN_W && r.height >= MIN_H && r.bottom > 0 && r.right > 0 && r.top < innerHeight && r.left < innerWidth;
    };
    const area = (v: HTMLVideoElement) => v.clientWidth * v.clientHeight;
    const isMain = (v: HTMLVideoElement) => players().every((p) => area(p) <= area(v));

    /** This frame's address; a frame without one goes by the page it's written in. */
    const here = () => (/^https?:/.test(location.href) ? location.href : document.baseURI);

    // Finding out takes a look around the player, and the pointer asks on every move.
    const addresses = new WeakMap<HTMLVideoElement, { url: string; here: string; at: number }>();
    function addressOf(v: HTMLVideoElement): string {
      const known = addresses.get(v);
      if (known && known.here === here() && Date.now() - known.at < 1000) return known.url;
      const page = videoPageOf(here());
      const url = page && isMain(v) ? page : (linkedPage(v) ?? tidyAddress(here()));
      addresses.set(v, { url, here: here(), at: Date.now() });
      return url;
    }

    // ---- what Swoop knows about them ----
    const states = new Map<string, VideoState>();
    const asked = new Map<string, number>();
    /** Pages whose player had the browser decrypt the video. */
    const guarded = new Set<string>();
    let files: MediaHit[] = [];

    const about = (url: string, v: HTMLVideoElement | null) => ({
      pageUrl: url,
      title: document.title,
      src: v && /^https?:/.test(v.currentSrc) ? v.currentSrc : undefined,
      protected: guarded.has(url),
    });

    /** Has Swoop look the video up, so that everything about it is known by the time of a click. */
    async function ask(url: string, v: HTMLVideoElement | null, wanted = false) {
      const again = Date.now() - (asked.get(url) ?? 0) > ASK_AGAIN;
      if (wanted ? ["ready", "looking"].includes(states.get(url)?.state ?? "") : !again || !cfg.videoPrefetch) return;
      asked.set(url, Date.now());
      const r: NativeReply & Partial<VideoState> = await tell({ type: "video-prefetch", ...about(url, v), wanted, feed: url !== tidyAddress(here()) });
      // Swoop isn't running or has enough to do: not before a few seconds.
      if (!r?.ok || r.state === "busy" || r.state === "off") asked.set(url, Date.now() - ASK_AGAIN + 5000);
      if (r?.ok && r.state) learn(r as VideoState);
      else if (wanted) panel?.say(r?.error ?? "Swoop didn't answer.", true);
    }

    function learn(s: VideoState) {
      states.set(s.pageUrl, s);
      if (s.pageUrl === address) refresh();
    }

    // ---- the button ----
    let panel: Panel | null = null;
    let current: HTMLVideoElement | null = null;
    let address = "";
    let over = false;
    let timer = 0;
    const closed = new Set<string>();

    /** Turns to a video: the button goes there for `ms`, or as long as the pointer moves over it. */
    function activate(v: HTMLVideoElement, ms = 3000) {
      const url = addressOf(v);
      if (v !== current || url !== address) {
        if (url !== address) files = [];
        [current, address] = [v, url];
        panel?.toggle(false);
        if (url === tidyAddress(here())) ask(url, v);
        else setTimeout(() => current === v && address === url && fits(v) && ask(url, v), FEED_WAIT);
        refresh();
      } else {
        ask(url, v);
      }
      place();
      clearTimeout(timer);
      timer = window.setTimeout(rest, ms);
    }

    const shown = () => cfg.videoPanel && !quiet && !closed.has(address) && states.get(address)?.state !== "locked";
    /** Somebody is about to click on it. */
    const inUse = () => !!panel?.visible && (panel.hovered || panel.open);

    /** `along`: the page was scrolled, so it has to go along with its video. */
    function place(along = false) {
      // A page that still builds itself mustn't pull it away from under the pointer.
      if (panel?.visible && panel.hovered && !along) return;
      if (!current || !shown() || !fits(current)) return panel?.hide();
      const r = boxOf(current);
      panel ??= new Panel({ get, pick, opened, close });
      if (!panel.visible) refresh();
      panel.show(Math.max(4, r.top + 8), Math.max(4, document.documentElement.clientWidth - r.right + 8));
      keeping ||= window.setInterval(keepUp, 250);
    }

    /** Players move and grow without a word, above all while the page loads. */
    let keeping = 0;
    function keepUp() {
      if (panel?.visible) return place();
      clearInterval(keeping);
      keeping = 0;
    }

    /** Out of the picture, unless it's in use. */
    function rest() {
      if (!panel?.visible) return;
      if (panel.hovered || panel.open || panel.talking || (over && current?.paused)) timer = window.setTimeout(rest, 1500);
      else panel.hide();
    }

    function list(): PanelList {
      const s = states.get(address);
      if (s?.state === "ready") return { items: qualityItems(s.choices ?? []) };
      const items = fileItems(files);
      if (s?.state !== "failed") return { items, note: "Finding the qualities…" };
      return { items, note: items.length ? undefined : "Swoop can't read this video. More options may still find a file." };
    }

    function refresh() {
      if (!panel) return;
      const s = states.get(address);
      panel.describe(s?.state === "ready" ? clickHint(s.choices ?? [], cfg) : "");
      panel.fill(list());
      if (!shown()) panel.hide();
    }

    async function opened() {
      refresh();
      const url = address;
      ask(url, current, true);
      const found = await tell({ type: "page-files" });
      if (Array.isArray(found) && url === address) {
        files = found;
        refresh();
      }
    }

    function get() {
      if (cfg.videoClickAction === "ask") panel?.toggle();
      else send({ type: "video-click", ...about(address, current) });
    }

    function pick(id: string) {
      if (id.startsWith("file:")) send({ type: "file-click", url: id.slice(5), pageUrl: address, title: document.title });
      else send({ type: "video-click", ...about(address, current), choice: id === "more" ? "ask" : id });
    }

    async function send(msg: object) {
      const p = panel;
      p?.toggle(false);
      p?.busy(true);
      const slow = setTimeout(() => p?.say("Starting Swoop…"), 700);
      const r: NativeReply = await tell(msg);
      clearTimeout(slow);
      p?.busy(false);
      p?.say(r?.ok ? "Swoop has it" : (r?.error ?? "Swoop didn't answer."), !r?.ok);
    }

    function close() {
      closed.add(address);
      panel?.hide();
    }

    // ---- what happens on the page ----
    const video = (e: Event) => (e.target instanceof HTMLVideoElement && fits(e.target) ? e.target : null);
    function watch(root: Document | ShadowRoot) {
      const on = (type: string, f: (v: HTMLVideoElement) => void) => root.addEventListener(type, (e) => video(e) && f(video(e)!), { capture: true, signal });
      on("playing", (v) => (v === current || !inUse()) && activate(v, 5000));
      on("loadedmetadata", (v) => isMain(v) && addressOf(v) === tidyAddress(here()) && ask(addressOf(v), v));
      root.addEventListener(
        "encrypted",
        (e) => {
          if (!(e.target instanceof HTMLVideoElement)) return;
          const url = addressOf(e.target);
          guarded.add(url);
          // It couldn't be read, and this is why.
          if (states.get(url)?.state === "failed") ask(url, e.target, true);
        },
        { capture: true, signal },
      );
    }

    /** Players inside web components are out of sight for the page's own events. */
    function lookInside(root: Document | ShadowRoot) {
      for (const el of root.querySelectorAll("*")) {
        const inner: ShadowRoot | null | undefined = el.shadowRoot ?? (el.localName.includes("-") && el instanceof HTMLElement ? closedRoot(el) : null);
        if (!inner) continue;
        if (!roots.has(inner)) {
          roots.add(inner);
          watch(inner);
        }
        lookInside(inner);
      }
    }

    // Players and browsers (Opera's pop-out button, YouTube's controls) lay
    // things over the video, so what's under the pointer goes by its place.
    let frame = 0;
    let pointer = { x: 0, y: 0 };
    const at = (p: { x: number; y: number }) =>
      players().find((v) => {
        const r = boxOf(v);
        return p.x >= r.left && p.x <= r.right && p.y >= r.top && p.y <= r.bottom && fits(v);
      });
    addEventListener(
      "mousemove",
      (e) => {
        pointer = { x: e.clientX, y: e.clientY };
        frame ||= requestAnimationFrame(() => {
          frame = 0;
          const under = panel?.hovered ? null : at(pointer);
          over = !!under;
          if (under) activate(under);
        });
      },
      { passive: true, capture: true, signal },
    );
    let clicked = pointer;
    addEventListener("contextmenu", (e) => (clicked = { x: e.clientX, y: e.clientY }), { capture: true, signal });
    const follow = () => panel?.visible && place(true);
    addEventListener("scroll", follow, { passive: true, capture: true, signal });
    addEventListener("resize", follow, { signal });
    document.addEventListener("fullscreenchange", follow, { signal });

    /** Looks at the page itself: some say that they show a video before their player is there. */
    function lookAround() {
      const main = players().find((v) => fits(v) && isMain(v));
      const page = tidyAddress(here());
      if (main && addressOf(main) === page) ask(page, main);
      else if (window === top && (videoPageOf(here()) || saysVideo(document))) ask(page, null);
    }

    // Many sites change the address without loading a page.
    let last = location.href;
    const moved = () => {
      if (location.href === last) return;
      last = location.href;
      current = null;
      panel?.hide();
      files = [];
      lookAround();
    };
    (window as { navigation?: EventTarget }).navigation?.addEventListener("currententrychange", () => setTimeout(moved), { signal });
    const clock = setInterval(moved, 1000);

    let scan = 0;
    const observer = new MutationObserver(() => {
      scan ||= window.setTimeout(() => {
        scan = 0;
        lookInside(document);
      }, 2000);
    });

    const silence = answerMessages((msg) => {
      switch (msg?.type) {
        case "collect-links":
          return window === top ? collectLinks(msg.selectionOnly) : undefined;
        case "video-state":
          learn(msg.state);
          return;
        case "swoop-up":
          // What was asked while it wasn't running.
          if (!document.hidden) lookAround();
          return;
        case "video-at-click": {
          const v = at(clicked);
          return v ? about(addressOf(v), v) : null;
        }
      }
    });

    signal.addEventListener("abort", () => {
      observer.disconnect();
      clearInterval(clock);
      clearInterval(keeping);
      clearTimeout(timer);
      clearTimeout(scan);
      cancelAnimationFrame(frame);
      panel?.remove();
      try {
        silence();
        browser.storage.local.onChanged.removeListener(onSettings);
      } catch {
        /* the extension this belonged to is gone */
      }
    });

    watch(document);
    lookInside(document);
    observer.observe(document, { childList: true, subtree: true });
    lookAround();
    const playing = players().find((v) => !v.paused && fits(v));
    if (playing) activate(playing, 5000);
  },
});

const isQuiet = (sites: unknown) => Array.isArray(sites) && sites.includes(location.hostname);

/** The browsers let extensions into closed shadow roots too, each in its own way. */
function closedRoot(el: HTMLElement): ShadowRoot | null | undefined {
  return browser.dom?.openOrClosedShadowRoot?.(el) ?? (el as { openOrClosedShadowRoot?: ShadowRoot }).openOrClosedShadowRoot;
}

function collectLinks(selectionOnly: boolean): { url: string; text: string }[] {
  let anchors = [...document.querySelectorAll<HTMLAnchorElement>("a[href]")];
  const sel = getSelection();
  if (selectionOnly && sel && sel.rangeCount > 0) {
    const range = sel.getRangeAt(0);
    anchors = anchors.filter((a) => range.intersectsNode(a));
  }
  return anchors
    .filter((a) => /^https?:/i.test(a.href))
    .map((a) => ({ url: a.href, text: (a.textContent ?? "").trim().slice(0, 200) }));
}
