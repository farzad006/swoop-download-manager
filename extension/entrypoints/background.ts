import { browser, type Browser } from "wxt/browser";
import { Bridge, explain, type AppEvent, type NativeReply, type VideoState } from "@/utils/bridge";
import { fileType } from "@/utils/format";
import { answerMessages, cookieHeader, cookieObjects, HOST } from "@/utils/native";
import { tidyAddress, videoPageOf } from "@/utils/pages";
import { classifyMedia, DEFAULT_CONFIG, detectBrowser, fileNameFromPath, isOpaqueVideoHost, mediaKey, shouldCapture, type AppConfig, type MediaHit } from "@/utils/rules";

/** A media file or stream a tab loaded. */
interface Hit extends MediaHit {
  frame: number;
  /** When it was first seen. */
  at: number;
}

/** What a page says about one of its videos (see content.ts). */
interface About {
  pageUrl: string;
  title?: string;
  src?: string;
  protected?: boolean;
  choice?: string;
  wanted?: boolean;
}

export default defineBackground(() => {
  // MV2 (Firefox) calls the toolbar button browserAction.
  const action = browser.action ?? (browser as unknown as { browserAction: typeof browser.action }).browserAction;
  const sessionStore = browser.storage.session;

  // ---- settings, kept at hand: a download or a click isn't to wait for them ----
  let config: AppConfig = DEFAULT_CONFIG;
  let captureEnabled = true;
  const settled = browser.storage.local.get(["config", "captureEnabled"]).then((s) => {
    config = { ...DEFAULT_CONFIG, ...(s.config as object) };
    captureEnabled = s.captureEnabled !== false;
  });

  async function learnConfig(c: AppConfig) {
    await settled;
    const now = { ...DEFAULT_CONFIG, ...c };
    if (JSON.stringify(now) === JSON.stringify(config)) return;
    config = now;
    await browser.storage.local.set({ config });
  }

  // ---- the line to Swoop ----
  const bridge = new Bridge(
    () => browser.runtime.connectNative(HOST),
    (port) => browser.runtime.lastError?.message ?? port?.error?.message,
    onEvent,
  );

  function onEvent(e: AppEvent) {
    if (e.event === "config") learnConfig(e.config);
    if (e.event === "video") learnVideo(e);
    if (e.event !== "app" || !e.running) return;
    if (e.config) learnConfig(e.config);
    hello();
    if (e.version) keepInStep(e.version);
    // Pages asked about their videos while it wasn't running.
    browser.tabs.query({ active: true }).then((tabs) => tabs.forEach((t) => tellPage(t.id!, { type: "swoop-up" })));
  }

  const tellPage = (tabId: number, msg: object, frameId?: number) => browser.tabs.sendMessage(tabId, msg, frameId == null ? {} : { frameId }).catch(() => undefined);

  /** Tells Swoop which browser this is (its setup window ticks it off). */
  function hello(launch = false) {
    const nav = navigator as Navigator & { userAgentData?: { brands: { brand: string }[] }; brave?: unknown };
    const name = detectBrowser(navigator.userAgent, nav.userAgentData?.brands.map((b) => b.brand) ?? [], !!nav.brave);
    return bridge.send({ type: "hello", browser: name, version: browser.runtime.getManifest().version, launch });
  }

  /**
   * Swoop's installer replaces this extension's files too, but the browser goes
   * on with the old ones until it's told to load them again. Once per version:
   * a copy from elsewhere stays what it is.
   */
  async function keepInStep(version: string) {
    if (import.meta.env.FIREFOX || version === browser.runtime.getManifest().version) return;
    if ((await browser.storage.local.get("reloadedFor")).reloadedFor === version) return;
    await browser.storage.local.set({ reloadedFor: version });
    const go = () => (bridge.idle ? browser.runtime.reload() : setTimeout(go, 1000));
    go();
  }

  /**
   * The browser has started: Swoop gets ready too (in the background), so that
   * it finds the videos on pages as they load, and the first click is answered
   * at once. Only then, once: who quits Swoop later wants it closed. Not every
   * start comes with an event, but each empties the session storage.
   */
  async function withBrowser() {
    await settled;
    if ((await sessionStore.get("started")).started) return;
    await sessionStore.set({ started: true });
    if (config.startWithBrowser) hello(true);
  }
  browser.runtime.onStartup.addListener(() => {}); // wakes this script up
  withBrowser();
  browser.runtime.onInstalled.addListener(() => {
    // Pages that are already open get the video button too. (Firefox does this itself.)
    if (!browser.scripting) return;
    browser.tabs.query({ url: ["http://*/*", "https://*/*"] }).then((tabs) => {
      for (const t of tabs) {
        if (t.id != null && !t.discarded) browser.scripting.executeScript({ target: { tabId: t.id, allFrames: true }, files: ["/content-scripts/content.js"] }).catch(() => {});
      }
    });
  });
  bridge.listen();

  // ---- media the tabs load (in session storage too: the script may be put to sleep) ----
  const media = new Map<number, Record<string, Hit>>();

  async function hitsOf(tabId: number): Promise<Record<string, Hit>> {
    if (!media.has(tabId)) {
      const key = `media:${tabId}`;
      const saved = (await sessionStore.get(key))[key] as Record<string, Hit> | undefined;
      if (!media.has(tabId)) media.set(tabId, saved ?? {});
    }
    return media.get(tabId)!;
  }

  function saveHits(tabId: number) {
    sessionStore.set({ [`media:${tabId}`]: media.get(tabId) ?? {} });
    showCount(tabId);
  }

  browser.webRequest.onHeadersReceived.addListener(
    (d) => {
      if (d.tabId < 0 || isOpaqueVideoHost(d.url)) return;
      const header = (name: string) => d.responseHeaders?.find((h) => h.name.toLowerCase() === name)?.value ?? null;
      const len = header("content-length");
      const range = header("content-range");
      // For partial responses the total size is after the slash.
      const total = range?.includes("/") ? Number(range.split("/")[1]) || null : len ? Number(len) : null;
      const hit = classifyMedia(d.url, header("content-type"), total);
      if (!hit) return;
      hitsOf(d.tabId).then((m) => {
        const key = mediaKey(hit.url);
        if (m[key]) return;
        const keys = Object.keys(m);
        if (keys.length >= 50) delete m[keys[0]!];
        m[key] = { ...hit, frame: d.frameId, at: Date.now() };
        saveHits(d.tabId);
      });
    },
    { urls: ["<all_urls>"], types: ["media", "xmlhttprequest", "other", "object"] },
    ["responseHeaders"],
  );

  browser.tabs.onUpdated.addListener(async (tabId, info) => {
    if (info.status !== "loading" || !info.url) return;
    // Pages that move on without loading ask for the next video before they change their address.
    const kept = Object.entries(await hitsOf(tabId)).filter(([, h]) => Date.now() - h.at < 1500);
    media.set(tabId, Object.fromEntries(kept));
    pagesOf.delete(tabId);
    saveHits(tabId);
  });
  browser.tabs.onRemoved.addListener((tabId) => {
    media.delete(tabId);
    pagesOf.delete(tabId);
    sessionStore.remove(`media:${tabId}`);
  });

  // ---- downloads the browser starts ----
  let bypassUntil = 0;
  const handedOver = new Set<number>();

  function wanted(item: Browser.downloads.DownloadItem): boolean {
    if (handedOver.has(item.id) || !captureEnabled) return false;
    if (Date.now() < bypassUntil) {
      bypassUntil = 0; // for the one that was clicked, not for the next
      return false;
    }
    return shouldCapture({ url: item.finalUrl || item.url, filename: item.filename ?? "", totalBytes: item.fileSize || item.totalBytes || -1, mime: item.mime }, config);
  }

  /** Offers a download to Swoop. Only once Swoop has it is the browser's own dropped, so nothing gets lost in between. */
  async function takeOver(item: Browser.downloads.DownloadItem): Promise<boolean> {
    await settled;
    if (!wanted(item)) return false;
    handedOver.add(item.id);
    const url = item.finalUrl || item.url;
    const reply = await bridge.send({
      type: "download",
      url,
      referrer: item.referrer || null,
      cookies: await cookieHeader(url),
      userAgent: navigator.userAgent,
      fileName: item.filename ? fileNameFromPath(item.filename) : null,
      fileSize: item.totalBytes > 0 ? item.totalBytes : null,
      mime: item.mime || null,
    });
    if (!reply.ok) {
      console.warn("The browser keeps this download:", explain(reply));
      return false;
    }
    await browser.downloads.cancel(item.id).catch(() => {});
    await browser.downloads.erase({ id: item.id }).catch(() => {});
    return true;
  }

  const onDetermining = (browser.downloads as unknown as { onDeterminingFilename?: Browser.events.Event<any> }).onDeterminingFilename;
  if (onDetermining) {
    // Chromium waits with the download until suggest() is called.
    onDetermining.addListener((item: Browser.downloads.DownloadItem, suggest: () => void) => {
      takeOver(item).then((taken) => {
        if (!taken) suggest();
      });
      return true;
    });
  } else {
    // Firefox has no such moment: its own goes on until Swoop has it.
    browser.downloads.onCreated.addListener((item) => {
      if (item.state === "in_progress") takeOver(item);
    });
  }

  // ---- videos ----
  /** What Swoop found out, by page address; the oldest first. */
  const found = new Map<string, VideoState>();
  /** Who asked: page address → `tab/frame`. */
  const askers = new Map<string, Set<string>>();
  /** The video pages in each tab, for the toolbar popup. */
  const pagesOf = new Map<number, Set<string>>();

  function learnVideo(s: VideoState) {
    found.delete(s.pageUrl);
    found.set(s.pageUrl, s);
    if (found.size > 300) found.delete(found.keys().next().value!);
    for (const who of askers.get(s.pageUrl) ?? []) {
      const [tabId, frameId] = who.split("/").map(Number) as [number, number];
      tellPage(tabId, { type: "video-state", state: s }, frameId);
      showCount(tabId);
    }
    if (s.state !== "looking") askers.delete(s.pageUrl);
    // The toolbar popup, if it's open.
    browser.runtime.sendMessage({ type: "video-state", state: s }).catch(() => {});
  }

  /** The number on the toolbar button: the videos Swoop can get, else the files it saw. */
  function showCount(tabId: number) {
    const ready = [...(pagesOf.get(tabId) ?? [])].filter((p) => found.get(p)?.state === "ready").length;
    const n = ready || Object.keys(media.get(tabId) ?? {}).length;
    badge(tabId, n ? String(n) : "", "#2563eb");
  }

  function badge(tabId: number, text: string, color: string, title = "Swoop") {
    const set = [action?.setBadgeText({ tabId, text }), action?.setBadgeBackgroundColor({ tabId, color }), action?.setTitle({ tabId, title })];
    Promise.all(set).catch(() => {}); // the tab is gone
  }

  /** The files and streams of a frame; those of the whole tab when its player loads them elsewhere. */
  async function hitsFor(tabId: number, frameId: number): Promise<Hit[]> {
    const all = Object.values(await hitsOf(tabId));
    const own = all.filter((h) => h.frame === frameId);
    return own.length ? own : all;
  }

  async function videoMessage(type: "video" | "video-prefetch", tab: { id?: number; title?: string }, frameId: number, v: About) {
    const streams = (tab.id == null ? [] : await hitsFor(tab.id, frameId)).map(({ url, kind, mime, size }) => ({ url, kind, mime, size, playing: !!v.src && mediaKey(url) === mediaKey(v.src) }));
    if (v.src && !streams.some((s) => s.playing)) {
      streams.unshift({ mime: null, size: null, ...(classifyMedia(v.src, null, null) ?? { url: v.src, kind: "file" as const }), playing: true });
    }
    return bridge.send({
      type,
      pageUrl: v.pageUrl,
      // Frames are seldom named after what they play.
      title: (frameId ? tab.title : v.title) || v.title || tab.title || "",
      streams,
      cookies: await cookieObjects([v.pageUrl, ...streams.map((s) => s.url)]),
      userAgent: navigator.userAgent,
      choice: v.choice ?? null,
      protected: !!v.protected,
      wanted: !!v.wanted,
      launch: !!v.wanted,
    });
  }

  const recent: number[] = [];
  /** Feeds have no end, and sites turn away who asks too much: a dozen lookups a minute are enough, and a hundred an hour. */
  function tooMany(): boolean {
    const now = Date.now();
    while (recent.length && now - recent[0]! > 60 * 60_000) recent.shift();
    return recent.length >= 100 || recent.filter((t) => now - t < 60_000).length >= 12 || !recent.push(now);
  }

  async function lookUp(tab: { id?: number; title?: string }, frameId: number, v: About & { feed?: boolean }): Promise<NativeReply> {
    if (tab.id != null) {
      if (!pagesOf.has(tab.id)) pagesOf.set(tab.id, new Set());
      pagesOf.get(tab.id)!.add(v.pageUrl);
    }
    if (v.feed && !v.wanted && !found.has(v.pageUrl) && tooMany()) return { ok: true, state: "busy", pageUrl: v.pageUrl };
    if (!askers.has(v.pageUrl)) askers.set(v.pageUrl, new Set());
    askers.get(v.pageUrl)!.add(`${tab.id}/${frameId}`);
    const r = await videoMessage("video-prefetch", tab, frameId, v);
    if (r.ok && r.state && r.state !== "looking") learnVideo(r as unknown as VideoState);
    return r.ok ? r : { ...r, error: explain(r) };
  }

  /** Sends a message that's meant to open something in Swoop; what's wrong comes back in words for the user. */
  async function hand(reply: Promise<NativeReply>): Promise<NativeReply> {
    const r = await reply;
    return r.ok ? r : { ...r, error: explain(r) };
  }

  /** A file of a page, named after the page: its own name is rarely one to keep. */
  async function getFile(url: string, pageUrl: string, title: string) {
    const all = [...media.values()].flatMap((m) => Object.values(m));
    const hit = all.find((h) => h.url === url) ?? { url, kind: "file" as const, mime: null, size: null };
    return bridge.send({
      type: "download",
      url,
      referrer: pageUrl,
      cookies: await cookieHeader(url),
      userAgent: navigator.userAgent,
      fileName: title ? `${title.slice(0, 150)}.${fileType(hit).toLowerCase()}` : null,
      fileSize: hit.size,
      mime: hit.mime,
      forceDialog: true,
    });
  }

  const linkMessage = async (url: string, pageUrl: string) =>
    bridge.send({ type: "download", url, referrer: pageUrl, cookies: await cookieHeader(url), userAgent: navigator.userAgent, forceDialog: true });

  // ---- messages from the pages and the toolbar popup ----
  answerMessages((msg, sender) => {
    const tab = sender.tab ?? {};
    const frameId = sender.frameId ?? 0;
    switch (msg?.type) {
      case "bypass":
        bypassUntil = Date.now() + 3000;
        return;
      case "video-prefetch":
        return lookUp(tab, frameId, msg);
      case "video-click":
        return hand(videoMessage("video", tab, frameId, msg));
      case "file-click":
        return hand(getFile(msg.url, msg.pageUrl, msg.title));
      case "page-files":
        return tab.id == null ? [] : hitsFor(tab.id, frameId);
      case "popup-state":
        return popupState(msg.tab);
      case "popup-look":
        return lookUp(msg.tab, 0, { pageUrl: tidyAddress(msg.tab.url), title: msg.tab.title, wanted: true });
      case "popup-video":
        return hand(videoMessage("video", msg.tab, 0, { pageUrl: msg.pageUrl, title: msg.tab.title, choice: msg.choice }));
      case "popup-links":
        return hand(allLinks(msg.tab.id, msg.tab.url, false));
      case "set-capture":
        captureEnabled = !!msg.enabled;
        return browser.storage.local.set({ captureEnabled });
    }
  });

  async function popupState(tab: { id: number; url?: string }) {
    const swoop = await bridge.send({ type: "ping" }, 3000);
    const page = tidyAddress(tab.url ?? "");
    const pages = new Set([page, ...(pagesOf.get(tab.id) ?? [])]);
    return {
      swoop: swoop.ok ? swoop : { ...swoop, error: explain(swoop) },
      captureEnabled,
      videos: [...pages].map((p) => found.get(p)).filter(Boolean),
      files: Object.values(await hitsOf(tab.id)).filter((h) => h.kind === "file"),
      isVideoPage: !!videoPageOf(tab.url ?? ""),
    };
  }

  // ---- right-click menu ----
  browser.runtime.onInstalled.addListener(() => {
    browser.contextMenus.removeAll().then(() => {
      browser.contextMenus.create({ id: "dl-link", title: "Download with Swoop", contexts: ["link", "image", "audio"] });
      browser.contextMenus.create({ id: "dl-video", title: "Download this video with Swoop", contexts: ["video"] });
      browser.contextMenus.create({ id: "dl-page", title: "Download video from this page with Swoop", contexts: ["page"] });
      browser.contextMenus.create({ id: "dl-all", title: "Download all links with Swoop", contexts: ["page", "selection"] });
    });
  });

  async function allLinks(tabId: number, pageUrl: string, selectionOnly: boolean) {
    const links = (await tellPage(tabId, { type: "collect-links", selectionOnly }, 0)) ?? [];
    return bridge.send({ type: "links", pageUrl, links, cookies: await cookieHeader(pageUrl), userAgent: navigator.userAgent });
  }

  browser.contextMenus.onClicked.addListener(async (info, tab) => {
    if (tab?.id == null) return;
    const pageUrl = info.frameUrl || info.pageUrl || tab.url || "";
    const link = info.linkUrl || info.srcUrl;
    const frameId = info.frameId ?? 0;
    let reply: Promise<NativeReply>;
    if (info.menuItemId === "dl-all") {
      reply = allLinks(tab.id, pageUrl, !!info.selectionText);
    } else if (info.menuItemId === "dl-link" && link) {
      // A link to a video's page means the video, not the page.
      const page = videoPageOf(link);
      reply = page ? videoMessage("video", {}, 0, { pageUrl: page, title: info.selectionText }) : linkMessage(link, pageUrl);
    } else {
      const video: About | null = await tellPage(tab.id, { type: "video-at-click" }, frameId);
      reply = videoMessage("video", tab, frameId, video ?? { pageUrl: tidyAddress(pageUrl), title: tab.title, src: /^https?:/.test(info.srcUrl ?? "") ? info.srcUrl : undefined });
    }
    const r = await hand(reply);
    if (!r.ok) showTrouble(tab.id, r.error!);
  });

  /** There's no window of ours to say it in: the toolbar button does. */
  function showTrouble(tabId: number, text: string) {
    badge(tabId, "!", "#c42b1c", `Swoop: ${text}`);
    setTimeout(() => showCount(tabId), 15_000);
  }
});
