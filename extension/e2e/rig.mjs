// What the end-to-end checks share: a throwaway Swoop, the test server, and a
// browser with the extension and a throwaway profile. Nothing of it touches the
// real download list. Run them through tools/scripts/hidden_desktop.py, and no
// window pops up on the screen either. Needs a debug build of Swoop with its UI
// inside (see docs/DEVELOPMENT.md) and `npm run build:chrome`.
import { chromium } from "playwright-core";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const EXT_ID = "fhnkijclhenhpkpllphcclallnnkkiib";
export const BASE = "http://127.0.0.1:8899";
const APP_PORT = 9557;
const BROWSER_PORT = 9333;

const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
/** Where the debug builds are. */
const BUILD = process.env.SWOOP_BUILD ?? join(root, "target/debug");
const EXTENSION = join(root, "extension/.output/chrome-mv3");
const BROWSERS = {
  edge: "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  opera: join(process.env.LOCALAPPDATA ?? "", "Programs/Opera/opera.exe"),
  chrome: "C:/Program Files/Google/Chrome/Application/chrome.exe",
};
export const BROWSER = process.env.BROWSER ?? "edge";

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Asks `f` until it answers with something; undefined after `ms`. */
export async function until(f, ms = 10_000, every = 25) {
  const end = Date.now() + ms;
  for (;;) {
    const r = await f();
    if (r) return r;
    if (Date.now() > end) return undefined;
    await sleep(every);
  }
}

const results = [];
export function check(name, ok, detail = "") {
  results.push(!!ok);
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? `  (${detail})` : ""}`);
  return !!ok;
}

/** Says how it went; the exit code for the process. */
export function summary() {
  const failed = results.filter((r) => !r).length;
  console.log(`\n${results.length - failed}/${results.length} passed`);
  return failed || !results.length ? 1 : 0;
}

/** @param settings Swoop's settings, on top of quiet ones. @param serve A folder for the test server's `/dir/`. */
export async function rig({ settings = {}, serve = "", startApp = true } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "swoop-e2e-"));
  const data = join(dir, "data");
  const downloads = join(dir, "downloads");
  const profile = join(dir, "profile");
  for (const d of [data, downloads, join(profile, "Default")]) mkdirSync(d, { recursive: true });

  // Set up already, and left alone: no yt-dlp update, no looking at the clipboard.
  const db = new DatabaseSync(join(data, "swoop.db"));
  db.exec("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
  db.prepare("INSERT INTO settings VALUES ('settings', ?)").run(
    JSON.stringify({ onboarded: true, updateYtdlp: false, clipboardMonitor: false, startWithBrowser: false, downloadRoot: downloads, ...settings }),
  );
  db.close();

  const env = {
    ...process.env,
    SWOOP_DATA_DIR: data,
    WEBVIEW2_USER_DATA_FOLDER: join(dir, "webview"),
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${APP_PORT} --disable-backgrounding-occluded-windows --disable-features=CalculateNativeWinOcclusion`,
  };
  const children = [];
  const run = (exe, args = []) => {
    const p = spawn(exe, args, { env, stdio: process.env.DEBUG ? "inherit" : "ignore" });
    children.push(p);
    return p;
  };
  run(join(BUILD, "swoop-testserver.exe"), ["127.0.0.1:8899", ...(serve ? [resolve(serve)] : [])]);

  const it = {
    dir,
    data,
    downloads,
    env,
    app: null,
    ctx: null,
    worker: null,

    async startApp() {
      it.process = run(join(BUILD, "swoop.exe"), ["--background"]);
      await it.attachApp();
    },

    /** Gets hold of the app's windows (also of one that a browser started). */
    async attachApp() {
      it.app = await until(() => chromium.connectOverCDP(`http://127.0.0.1:${APP_PORT}`).catch(() => undefined), 20_000, 50);
      if (!it.app) throw new Error("couldn't attach to Swoop's windows");
      await until(() => it.main());
      return it.app;
    },
    pages: () => it.app?.contexts().flatMap((c) => c.pages()) ?? [],
    main: () => it.pages().find((p) => p.url().startsWith("http") && !p.url().includes("#/")),
    /** The window showing `route`, e.g. `capture`. */
    window: (route) => it.pages().find((p) => p.url().includes(`#/${route}`)),
    invoke: (cmd, args) => it.main().evaluate(([c, a]) => window.__TAURI_INTERNALS__.invoke(c, a), [cmd, args]),
    set: async (change) => it.invoke("save_settings", { settings: { ...(await it.invoke("get_settings")), ...change } }),
    async gone() {
      await until(() => fetch(`http://127.0.0.1:${APP_PORT}/json/version`).then(() => false, () => true), 8000);
      await it.app?.close().catch(() => {});
      it.app = null;
    },
    async quitApp() {
      it.invoke("quit").catch(() => {});
      await it.gone();
    },
    /** Ends it without a word, as a power cut does. */
    async killApp() {
      it.process.kill();
      await it.gone();
    },
    rows() {
      const db = new DatabaseSync(join(data, "swoop.db"), { readOnly: true });
      try {
        return db.prepare("SELECT * FROM downloads ORDER BY id").all();
      } finally {
        db.close();
      }
    },

    async startBrowser() {
      // Downloads the browser keeps go to the throwaway profile.
      writeFileSync(join(profile, "Default/Preferences"), JSON.stringify({ download: { default_directory: join(dir, "browser-downloads"), prompt_for_download: false } }));
      if (BROWSER === "edge") {
        // Edge (like Chrome 137+) ignores --load-extension; the extension is loaded
        // through the debugger, which needs Playwright's own pipe to the browser.
        it.ctx = await chromium.launchPersistentContext(profile, {
          executablePath: BROWSERS.edge,
          headless: false,
          env,
          viewport: null,
          args: ["--enable-unsafe-extension-debugging", "--window-size=1200,900", ...(process.env.BROWSER_ARGS?.split(" ") ?? [])],
          ignoreDefaultArgs: ["--disable-extensions", "--disable-component-extensions-with-background-pages"],
        });
        const cdp = await it.ctx.browser().newBrowserCDPSession();
        const { id } = await cdp.send("Extensions.loadUnpacked", { path: EXTENSION });
        if (id !== EXT_ID) throw new Error(`the extension got the ID ${id}`);
        // Playwright takes downloads for itself; the extension is to see them as for a user.
        await cdp.send("Browser.setDownloadBehavior", { behavior: "default" });
      } else {
        run(BROWSERS[BROWSER], [
          `--user-data-dir=${profile}`,
          `--remote-debugging-port=${BROWSER_PORT}`,
          `--disable-extensions-except=${EXTENSION}`,
          `--load-extension=${EXTENSION}`,
          "--window-size=1200,900",
          "--no-first-run",
          "--no-default-browser-check",
          "about:blank",
        ]);
        const browser = await until(() => chromium.connectOverCDP(`http://127.0.0.1:${BROWSER_PORT}`).catch(() => undefined), 20_000, 100);
        if (!browser) throw new Error(`couldn't attach to ${BROWSER}`);
        it.ctx = browser.contexts()[0];
        await (await browser.newBrowserCDPSession()).send("Browser.setDownloadBehavior", { behavior: "default" });
      }
      it.closeBrowser = async () => {
        // Closed like a user does it: Playwright would only let go of a browser it didn't start.
        const cdp = await it.ctx.browser().newBrowserCDPSession();
        await cdp.send("Browser.close").catch(() => {});
        await until(() => !it.ctx.browser()?.isConnected(), 8000);
        await sleep(1000);
        it.ctx = null;
      };
      it.worker = await until(() => it.ctx.serviceWorkers().find((w) => w.url().includes(EXT_ID)), 15_000);
      if (!it.worker) throw new Error("the extension didn't start");
      if (process.env.DEBUG) it.worker.on("console", (m) => console.log("  [extension]", m.type(), m.text()));
      return it.ctx;
    },

    async close() {
      if (it.app) await it.quitApp().catch(() => {});
      await it.ctx?.close().catch(() => {});
      for (const p of children) p.kill();
      await sleep(500);
      try {
        rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 300 });
      } catch {
        console.log(`(left behind: ${dir})`);
      }
    },
  };
  await until(() => fetch(`${BASE}/page`).then((r) => r.ok, () => false));
  if (startApp) await it.startApp();
  return it;
}

/**
 * The "Download this video" button of a page. It lives in a closed shadow root,
 * which only the debugger gets to see.
 */
export async function panel(page) {
  page.debug ??= await page.context().newCDPSession(page);
  const { root } = await page.debug.send("DOM.getDocument", { depth: -1, pierce: true });
  const all = (n, out = []) => {
    out.push(n);
    for (const c of [...(n.children ?? []), ...(n.shadowRoots ?? []), ...(n.contentDocument ? [n.contentDocument] : [])]) all(c, out);
    return out;
  };
  const host = all(root).find((n) => n.localName === "swoop-panel");
  if (!host) return null;
  const attr = (n, name) => {
    const at = (n.attributes ?? []).indexOf(name);
    return at < 0 ? "" : n.attributes[at + 1];
  };
  const text = (n) => (n.nodeType === 3 ? n.nodeValue : (n.children ?? []).map(text).join(" ").trim());
  const inside = all(host).filter((n) => n.nodeType === 1);
  const by = (name) => inside.find((n) => attr(n, "class").split(" ").includes(name));
  const buttons = inside.filter((n) => n.localName === "button");
  const list = by("list");
  const items = list ? all(list).filter((n) => n.localName === "button") : [];
  const click = async (n) => {
    const { model } = await page.debug.send("DOM.getBoxModel", { nodeId: n.nodeId });
    const [x1, y1, , , x2, y2] = model.border;
    await page.mouse.click((x1 + x2) / 2, (y1 + y2) / 2);
  };
  return {
    visible: /display:\s*block/.test(attr(host, "style")),
    hint: text(inside.find((n) => n.localName === "small") ?? { children: [] }),
    open: !!by("open"),
    items: items.map((n) => text(n).replace(/\s+/g, " ")),
    says: text(by("say") ?? { children: [] }),
    press: () => click(by("get")),
    more: () => click(buttons[1]),
    pick: (label) => click(items.find((n) => text(n).replace(/\s+/g, " ").startsWith(label))),
  };
}

/** Moves the pointer over an element, as someone heading for it would. */
export async function pointAt(page, selector) {
  const b = await page.locator(selector).boundingBox();
  for (let i = 0; i < 3; i++) {
    await page.mouse.move(b.x + b.width / 2 + i * 4, b.y + b.height / 2 + i * 3);
    await sleep(20);
  }
}

/** Has a window of the app write down what it shows, and when. */
export const record = (page) =>
  page
    .evaluate(() => {
      if (window.__seen) return;
      window.__seen = [];
      const note = () => window.__seen.push({ t: Date.now(), route: location.hash, text: document.body.innerText.slice(0, 600) });
      new MutationObserver(note).observe(document.body, { childList: true, subtree: true, characterData: true, attributes: true });
    })
    .catch(() => {});

/** When a window recorded with `record` first showed `route` with `text` in it. */
export const firstShown = (page, route, text) => page.evaluate(([r, t]) => window.__seen?.find((s) => s.route.includes(r) && s.text.includes(t))?.t, [route, text]).catch(() => undefined);

/** When Windows first had a window of Swoop on the screen after `since` (known when hidden_desktop.py keeps its log). */
export async function onScreen(since) {
  if (!process.env.WINDOWS_LOG) return undefined;
  await sleep(50);
  const log = readFileSync(process.env.WINDOWS_LOG, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
  return log.find((w) => w.t >= since && w.visible && w.kind === "Tauri Window")?.t.toFixed(0);
}

export const exists = existsSync;
