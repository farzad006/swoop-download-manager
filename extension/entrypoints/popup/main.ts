import { browser } from "wxt/browser";
import type { NativeReply, VideoState } from "@/utils/bridge";
import { fileItems, qualityItems, type Item } from "@/utils/format";
import { answerMessages } from "@/utils/native";
import { tidyAddress } from "@/utils/pages";
import type { MediaHit } from "@/utils/rules";

interface State {
  swoop: NativeReply;
  captureEnabled: boolean;
  videos: VideoState[];
  files: MediaHit[];
}

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

function element<K extends keyof HTMLElementTagNameMap>(tag: K, className = "", ...children: (Node | string)[]): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  e.className = className;
  e.append(...children);
  return e;
}

async function init() {
  const [tab] = await browser.tabs.query({ active: true, currentWindow: true });
  if (tab?.id == null) return;
  const here = { id: tab.id, url: tab.url ?? "", title: tab.title ?? "" };
  const isPage = /^https?:/.test(here.url);
  const state: State = await browser.runtime.sendMessage({ type: "popup-state", tab: here });

  const status = $("status");
  status.textContent = state.swoop.ok ? `Connected · ${state.swoop.version}` : state.swoop.running === false ? "Starts when needed" : "Not connected";
  status.className = `status ${state.swoop.ok || state.swoop.running === false ? "ok" : "bad"}`;
  if (!state.swoop.ok && state.swoop.running !== false) trouble(state.swoop.error);

  function trouble(text = "Swoop didn't answer.") {
    $("trouble").textContent = text;
    $("trouble").hidden = false;
  }

  /** Has the background script send something to Swoop, whose window then takes over. */
  async function send(msg: object) {
    const r: NativeReply = await browser.runtime.sendMessage({ ...msg, tab: here });
    if (r?.ok) window.close();
    else trouble(r?.error);
  }

  const line = (item: Item, click: () => void) => {
    const b = element("button", "line", element("span", "", item.label), element("i", "", item.type), element("b", "", item.size));
    b.addEventListener("click", click);
    return b;
  };

  function video(v: VideoState): HTMLElement {
    const box = element("section", "", element("h2", "", v.title || "Video on this page"));
    const pick = (choice?: string) => send({ type: "popup-video", pageUrl: v.pageUrl, choice });
    if (v.state === "ready") box.append(...qualityItems(v.choices ?? []).map((i) => line(i, () => pick(i.id))));
    if (v.state === "looking") box.append(element("p", "", "Finding the qualities…"));
    if (v.state === "locked" || v.state === "failed") box.append(element("p", "", v.error ?? "Swoop can't read this video."));
    if (v.state !== "locked") box.append(line({ id: "", label: "More options…", type: "", size: "" }, () => pick("ask")));
    return box;
  }

  const videos = new Map(state.videos.map((v) => [v.pageUrl, v]));
  function show() {
    const list = [...videos.values()].filter((v) => v.state !== "off" && v.state !== "busy");
    const parts = list.map(video);
    // What the page loaded, unless Swoop knows better.
    const files = list.some((v) => v.state === "ready" || v.state === "locked") ? [] : fileItems(state.files);
    if (files.length) {
      const get = (i: Item) => send({ type: "file-click", url: i.id.slice(5), pageUrl: here.url, title: here.title });
      parts.push(element("section", "", element("h2", "", "Files this page loaded"), ...files.map((i) => line(i, () => get(i)))));
    }
    $("found").replaceChildren(...parts);
    $("look").hidden = !isPage || list.length > 0;
  }
  show();
  answerMessages((msg) => {
    const s: VideoState | undefined = msg?.type === "video-state" ? msg.state : undefined;
    if (!s || !(videos.has(s.pageUrl) || s.pageUrl === tidyAddress(here.url))) return;
    videos.set(s.pageUrl, s);
    show();
  });

  $("look").addEventListener("click", async () => {
    const r: NativeReply & Partial<VideoState> = await browser.runtime.sendMessage({ type: "popup-look", tab: here });
    if (!r?.ok) return trouble(r?.error);
    if (r.state && !videos.has(r.pageUrl!)) videos.set(r.pageUrl!, r as VideoState);
    show();
  });
  $("links").hidden = !isPage;
  $("links").addEventListener("click", () => send({ type: "popup-links" }));

  const capture = $<HTMLInputElement>("capture");
  capture.checked = state.captureEnabled;
  capture.addEventListener("change", () => browser.runtime.sendMessage({ type: "set-capture", enabled: capture.checked }));

  const host = isPage ? new URL(here.url).hostname : "";
  $("quiet-row").hidden = !host;
  const button = $<HTMLInputElement>("button");
  const quiet = async () => ((await browser.storage.local.get("quietSites")).quietSites as string[] | undefined) ?? [];
  button.checked = !(await quiet()).includes(host);
  button.addEventListener("change", async () => {
    const others = (await quiet()).filter((s) => s !== host);
    await browser.storage.local.set({ quietSites: button.checked ? others : [...others, host] });
  });
}

init();
