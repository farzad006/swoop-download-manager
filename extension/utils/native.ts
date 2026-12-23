/** What the background script needs from the browser to talk to Swoop. */

import { browser } from "wxt/browser";

export const HOST = "com.alistudio.swoop.host";

/**
 * Answers messages from the extension's other parts with what `handle` returns
 * or resolves to; nothing for `undefined`. (Not every browser takes a promise
 * from the listener itself.)
 */
export function answerMessages(handle: (msg: any, sender: { tab?: { id?: number; title?: string }; frameId?: number }) => unknown): () => void {
  const listener = (msg: any, sender: any, respond: (r: unknown) => void) => {
    const r = handle(msg, sender);
    if (r === undefined) return;
    Promise.resolve(r).then(respond, (e) => respond({ ok: false, error: String(e?.message ?? e) }));
    return true as const;
  };
  browser.runtime.onMessage.addListener(listener);
  return () => browser.runtime.onMessage.removeListener(listener);
}

export async function cookieHeader(url: string): Promise<string> {
  try {
    const cookies = await browser.cookies.getAll({ url });
    return cookies.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

/** Cookies for several addresses as plain objects (Swoop writes a cookies.txt for yt-dlp). */
export async function cookieObjects(urls: string[]) {
  // One question per folder: all files in it get the same cookies.
  const places = new Map<string, string>();
  for (const url of urls) {
    try {
      places.set(new URL(".", url).href, url);
    } catch {
      /* not an address */
    }
  }
  const found = await Promise.all([...places.values()].map((url) => browser.cookies.getAll({ url }).catch(() => [])));
  const seen = new Map<string, object>();
  for (const c of found.flat()) {
    seen.set(`${c.domain}|${c.path}|${c.name}`, {
      name: c.name,
      value: c.value,
      domain: c.domain,
      path: c.path,
      secure: c.secure,
      hostOnly: c.hostOnly,
      expirationDate: c.expirationDate ?? null,
    });
  }
  return [...seen.values()];
}
