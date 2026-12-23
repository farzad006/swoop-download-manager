/** The line to Swoop, through its helper `swoop-host.exe`. */

import type { AppConfig } from "./rules";

export interface NativeReply {
  ok: boolean;
  error?: string;
  /** False: Swoop isn't running, and this wasn't worth starting it for. */
  running?: boolean;
  [k: string]: unknown;
}

/** A quality a video can be had in. */
export interface Choice {
  /** `best`, `h<height>` or `audio`. */
  id: string;
  label: string;
  height: number | null;
  size: number | null;
  /** `size` is worked out, not known. */
  approx: boolean;
  ext: string | null;
}

/** What Swoop knows about a page's video. */
export interface VideoState {
  pageUrl: string;
  state: "looking" | "ready" | "failed" | "locked" | "off" | "busy";
  title?: string;
  duration?: number | null;
  live?: boolean;
  choices?: Choice[];
  error?: string;
}

/** What Swoop tells the browser by itself. */
export type AppEvent =
  | { event: "app"; running: boolean; version?: string; config?: AppConfig }
  | { event: "config"; config: AppConfig }
  | ({ event: "video" } & VideoState);

/** The part of the browser's native-messaging port that's used here. */
export interface Port {
  postMessage(msg: object): void;
  onMessage: { addListener(f: (msg: any) => void): void };
  onDisconnect: { addListener(f: (port: any) => void): void };
}

interface Waiting {
  resolve: (r: NativeReply) => void;
  timer?: ReturnType<typeof setTimeout>;
}

/**
 * One helper process that stays for as long as the browser does. Starting it
 * takes a tenth of a second or more, a message through it under a millisecond,
 * and Swoop can speak first. (The open port also keeps the browser from
 * putting the extension's background script to sleep.)
 */
export class Bridge {
  private port: Port | null = null;
  private nextId = 1;
  /** Messages without an answer yet, oldest first. */
  private waiting = new Map<number, Waiting>();
  private pause = 0;
  private again?: ReturnType<typeof setTimeout>;

  /**
   * @param connect Opens a port to the helper.
   * @param lastError Why the port that just closed did.
   */
  constructor(
    private connect: () => Port,
    private lastError: (port: any) => string | undefined,
    private onEvent: (e: AppEvent) => void,
  ) {}

  /** Nothing sent that Swoop hasn't answered yet. */
  get idle(): boolean {
    return [...this.waiting.values()].every((w) => !w.timer);
  }

  /** Never fails: trouble comes back as a reply with `ok: false`. */
  async send(msg: object, timeout = 30_000, retry = true): Promise<NativeReply> {
    let port: Port;
    try {
      port = this.open();
    } catch (e) {
      return { ok: false, error: (e as Error).message };
    }
    const id = this.nextId++;
    return new Promise((resolve) => {
      const timer = setTimeout(() => this.settle(id, { ok: false, error: "Swoop didn't answer." }), timeout);
      this.waiting.set(id, { resolve, timer });
      try {
        port.postMessage({ ...msg, id });
      } catch (e) {
        // The helper ended without the browser saying so yet.
        clearTimeout(timer);
        this.waiting.delete(id);
        if (this.port === port) this.port = null;
        resolve(retry ? this.send(msg, timeout, false) : { ok: false, error: (e as Error).message });
      }
    });
  }

  /** Opens the line if it isn't, to hear from Swoop. */
  listen() {
    try {
      this.open();
    } catch {
      this.later();
    }
  }

  private open(): Port {
    if (this.port) return this.port;
    clearTimeout(this.again);
    const port = this.connect();
    const since = Date.now();
    port.onMessage.addListener((m) => this.receive(m));
    port.onDisconnect.addListener((p) => {
      const error = this.lastError(p) ?? "The connection to Swoop was lost.";
      if (this.port && this.port !== port) return;
      this.port = null;
      for (const id of [...this.waiting.keys()]) this.settle(id, { ok: false, error });
      if (Date.now() - since > 30_000) this.pause = 0;
      this.later();
    });
    this.port = port;
    const id = this.nextId++;
    this.waiting.set(id, { resolve: () => {} });
    port.postMessage({ type: "subscribe", id });
    return port;
  }

  /** Tries again in a while, and in a longer while each time it fails: Swoop may be updating, or not installed. */
  private later() {
    this.pause = Math.min(Math.max(this.pause * 2, 2_000), 60_000);
    clearTimeout(this.again);
    this.again = setTimeout(() => this.listen(), this.pause);
  }

  private receive(m: any) {
    if (m?.event) return this.onEvent(m);
    // Helpers before 1.1 don't repeat the id, but answer in order.
    const id = typeof m?.id === "number" ? m.id : this.waiting.keys().next().value;
    if (id != null) this.settle(id, m);
  }

  private settle(id: number, r: NativeReply) {
    const w = this.waiting.get(id);
    this.waiting.delete(id);
    clearTimeout(w?.timer);
    w?.resolve(r);
  }
}

/** Trouble with the line in words that help. */
export function explain(r: NativeReply): string {
  const e = r.error ?? "";
  if (/host not found|no such native application|host has exited|forbidden/i.test(e)) {
    return "Swoop isn't installed on this PC, or this browser isn't connected to it. Open Swoop and choose Browsers.";
  }
  if (r.running === false) return "Swoop couldn't be started. Open it from the Start menu and try again.";
  return e || "Swoop didn't answer.";
}
