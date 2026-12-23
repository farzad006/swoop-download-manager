/** The button on a video: "Download this video", with a list of its qualities. */

import type { Item } from "./format";

const CSS = `
  * { box-sizing: border-box; }
  .bar, .list, .say {
    background: #fbfbfc; color: #1b1d21; border: 1px solid rgba(0, 0, 0, .28); border-radius: 6px;
    box-shadow: 0 2px 10px rgba(0, 0, 0, .35); font: 12px/1.3 "Segoe UI", system-ui, sans-serif;
  }
  .bar { display: flex; height: 28px; margin-left: auto; width: max-content; overflow: hidden; }
  button { all: unset; box-sizing: border-box; cursor: pointer; color: inherit; }
  button:hover, button:focus-visible { background: #e3ecfb; }
  button:focus-visible { outline: 2px solid #2563eb; outline-offset: -2px; }
  .get { display: flex; align-items: center; gap: 6px; padding: 0 9px 0 7px; font-weight: 600; white-space: nowrap; }
  .get svg { width: 16px; height: 16px; flex: none; color: #2563eb; }
  .get small { font-size: 11px; font-weight: 400; color: #4d5562; }
  .get small:empty { display: none; }
  .bar button + button { display: grid; place-items: center; width: 24px; border-left: 1px solid rgba(0, 0, 0, .14); }
  .bar button + button svg { width: 12px; height: 12px; }
  .busy .get { cursor: progress; }
  .list { display: none; margin: 4px 0 0 auto; width: 270px; max-height: min(320px, 60vh); overflow-y: auto; padding: 4px; }
  .open .list { display: block; }
  .list button { display: flex; align-items: center; gap: 8px; width: 100%; padding: 6px 8px; border-radius: 4px; }
  .list span { flex: 1; }
  .list i { font-style: normal; font-size: 11px; color: #4d5562; }
  .list b { font-weight: 400; min-width: 62px; text-align: right; font-variant-numeric: tabular-nums; }
  .list p { margin: 0; padding: 6px 8px; color: #4d5562; }
  .list hr { height: 1px; margin: 4px 0; border: 0; background: rgba(0, 0, 0, .12); }
  .say { display: none; margin: 4px 0 0 auto; width: max-content; max-width: 300px; padding: 6px 9px; }
  .say.bad { background: #fdf0ee; color: #8f1d12; }
`;

const ICONS = {
  get: "M12 3v12M7 10l5 5 5-5M5 21h14",
  more: "m6 9 6 6 6-6",
  close: "M6 6l12 12M18 6 6 18",
};

function element<K extends keyof HTMLElementTagNameMap>(tag: K, className = "", ...children: (Node | string)[]): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  if (className) e.className = className;
  e.append(...children);
  return e;
}

function icon(path: string): SVGSVGElement {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  for (const [k, v] of Object.entries({ viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", "stroke-width": "2.4", "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true" })) {
    svg.setAttribute(k, v);
  }
  const p = document.createElementNS(svg.namespaceURI, "path");
  p.setAttribute("d", path);
  svg.append(p);
  return svg;
}

export interface PanelActions {
  /** The button itself. */
  get(): void;
  /** A line of the list; `more` is the last one, "More options…". */
  pick(id: string): void;
  /** The list was opened. */
  opened(): void;
  close(): void;
}

/** What's in the list; `note` says how things are when there's nothing (else) to pick. */
export interface PanelList {
  items: Item[];
  note?: string;
}

/** Lives in a closed shadow root, out of reach of the page's styles. */
export class Panel {
  private over = false;
  private host = document.createElement("swoop-panel");
  private box = element("div");
  private hint = element("small");
  private more: HTMLButtonElement;
  private list = element("div", "list");
  private message = element("div", "say");
  private quiet = 0;
  private filled = "";

  constructor(private on: PanelActions) {
    this.host.style.cssText = "all: initial; position: fixed; z-index: 2147483647; display: none;";
    const get = element("button", "get", icon(ICONS.get), element("span", "", "Download this video"), this.hint);
    this.more = element("button", "", icon(ICONS.more));
    this.more.setAttribute("aria-haspopup", "menu");
    const close = element("button", "", icon(ICONS.close));
    get.title = "Download this video with Swoop";
    for (const [b, name] of [[this.more, "Choose a quality"], [close, "Hide this button on this page"]] as const) {
      b.title = name;
      b.setAttribute("aria-label", name);
    }
    this.list.setAttribute("role", "menu");
    this.message.setAttribute("role", "status");
    this.box.append(element("div", "bar", get, this.more, close), this.list, this.message);
    const style = element("style");
    style.textContent = CSS;
    this.host.attachShadow({ mode: "closed" }).append(style, this.box);

    get.addEventListener("click", () => this.on.get());
    this.more.addEventListener("click", () => this.toggle());
    close.addEventListener("click", () => this.on.close());
    this.host.addEventListener("mouseenter", () => (this.over = true));
    this.host.addEventListener("mouseleave", () => (this.over = false));
    this.host.addEventListener("keydown", (e) => {
      if (e.key === "Escape") this.toggle(false);
      const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
      if (step && this.open) {
        e.preventDefault();
        const lines = [...this.list.querySelectorAll("button")];
        const at = lines.findIndex((b) => b.matches(":focus"));
        lines[(at + step + lines.length) % lines.length]?.focus();
      }
    });
    // The page isn't to take a click here for one on its player.
    for (const type of ["click", "dblclick", "mousedown", "mouseup", "pointerdown", "pointerup", "touchstart", "touchend", "keydown", "keyup"]) {
      this.host.addEventListener(type, (e) => e.stopPropagation());
    }
    // Nor to lose the focus over it.
    this.host.addEventListener("mousedown", (e) => e.preventDefault());
  }

  get open(): boolean {
    return this.box.classList.contains("open");
  }

  get visible(): boolean {
    return this.host.isConnected && this.host.style.display === "block";
  }

  /** The pointer is on it. */
  get hovered(): boolean {
    return this.over && this.visible;
  }

  /** Puts it in the corner of a player; `right` counts from the right edge of the window. */
  show(top: number, right: number) {
    if (!this.host.isConnected) document.documentElement.append(this.host);
    Object.assign(this.host.style, { display: "block", top: `${Math.round(top)}px`, right: `${Math.round(right)}px` });
  }

  hide() {
    this.host.style.display = "none";
    this.over = false;
    this.toggle(false);
  }

  remove() {
    this.host.remove();
  }

  toggle(open = !this.open) {
    if (open === this.open) return;
    this.box.classList.toggle("open", open);
    this.more.setAttribute("aria-expanded", String(open));
    if (open) {
      this.say("");
      this.on.opened();
    }
  }

  /** What the button will get, next to its name. */
  describe(hint: string) {
    if (this.hint.textContent !== hint) this.hint.textContent = hint;
  }

  fill(now: PanelList) {
    // Not without a reason: a click on a line is lost when the line is replaced under it.
    const filled = JSON.stringify(now);
    if (filled === this.filled) return;
    this.filled = filled;
    const { items, note } = now;
    const line = (id: string, ...inside: (Node | string)[]) => {
      const b = element("button", "", ...inside);
      b.setAttribute("role", "menuitem");
      b.addEventListener("click", () => {
        this.toggle(false);
        this.on.pick(id);
      });
      return b;
    };
    const lines = items.map((i) => line(i.id, element("span", "", i.label), element("i", "", i.type), element("b", "", i.size)));
    this.list.replaceChildren(...lines, ...(note ? [element("p", "", note)] : []), element("hr"), line("more", element("span", "", "More options…")));
  }

  busy(on: boolean) {
    this.box.classList.toggle("busy", on);
  }

  /** A word below the button; trouble stays longer. */
  say(text: string, bad = false) {
    clearTimeout(this.quiet);
    this.message.textContent = text;
    this.message.className = bad ? "say bad" : "say";
    this.message.style.display = text ? "block" : "none";
    if (text) this.quiet = window.setTimeout(() => this.say(""), bad ? 8000 : 2000);
  }

  /** Whether there's a message to read. */
  get talking(): boolean {
    return !!this.message.textContent;
  }
}
