// How long it takes until something is on the screen: the qualities after a page
// has loaded, the list after a click, each window after the click that opens it.
// And that a video whose title has ’ and – in it ends up as a finished file.
// Run: python tools/scripts/hidden_desktop.py node extension/e2e/video-speed.e2e.mjs
import { join } from "node:path";
import { BASE, check, exists, firstShown, onScreen, panel, pointAt, record, rig, sleep, summary, until } from "./rig.mjs";

const r = await rig();
let code = 1;
/** Clicks, and times until a window shows `route` with `text` in it. */
async function opening(name, limit, click, route, text) {
  const spare = await until(() => r.window("spare"), 8000);
  await record(spare);
  await sleep(700); // it has loaded, and somebody takes a moment to find the button
  const t0 = Date.now();
  await click();
  const w = await until(() => r.window(route), 8000, 5);
  const shown = w && (await until(() => firstShown(w, route, text), 8000, 10));
  const seen = await onScreen(t0);
  check(name, !!shown && shown - t0 < limit, shown ? `there after ${seen ? `${seen - t0} ms, filled in after ` : ""}${shown - t0} ms` : "never");
  return w;
}

try {
  await r.startBrowser();

  // --- the page loads: Swoop looks the video up on its own
  const page = await r.ctx.newPage();
  await page.goto(`${BASE}/video-page?n=${Date.now()}`); // a new address: nothing is known about it
  const loaded = Date.now();
  await pointAt(page, "#v");
  const known = await until(async () => (await panel(page))?.items.find((i) => i.startsWith("Best quality")), 15_000);
  check("the video is looked up as soon as the page has loaded", !!known, `known ${Date.now() - loaded} ms later: ${known}`);

  // --- its list opens on the page
  let t0 = Date.now();
  await (await panel(page)).press();
  const open = await until(async () => {
    const p = await panel(page);
    return p.open && p.items.length > 1 ? p : null;
  });
  check("a click shows the qualities at once", !!open && Date.now() - t0 < 300, `${Date.now() - t0} ms: ${open?.items.join(" | ")}`);

  // --- a quality: the download starts, with its own window ("Downloaded" is
  // in it both while it runs and when it's done: this small one may be done first)
  const w = await opening("a quality chosen: the download's window", 700, () => open.pick("Best quality"), "progress/", "Downloaded");
  const row = await until(() => r.rows().find((d) => d.kind === "video" && ["completed", "failed"].includes(d.status)), 20_000);
  check("a video with ’ and – in its title gets finished", row?.status === "completed", row?.error ?? row?.file_name);
  check("and is on the disk, as an .mp4", !!row && row.file_name.endsWith("test.mp4") && exists(join(row.dest_dir, row.file_name)), row?.file_name);
  await w?.close().catch(() => {});

  // --- the big window, with everything there is to choose
  await pointAt(page, "#v");
  await until(async () => (await panel(page))?.visible);
  await (await panel(page)).more();
  const v = await opening("“More options…”: the video window", 700, async () => (await panel(page)).pick("More options"), "video/", "Best quality");
  await v?.close().catch(() => {});

  // --- a file
  const files = await r.ctx.newPage();
  await files.goto(`${BASE}/page`);
  const c = await opening("a file clicked: “Download file info”", 700, () => files.click("#zip"), "capture/", "Start Download");
  const name = c && (await until(() => c.evaluate(() => [...document.querySelectorAll("input")].map((i) => i.value).find((v) => v.endsWith("\\from-browser.zip"))), 2000, 5));
  check("it knows what the file is called", !!name, name);
  const early = await until(() => r.rows().find((d) => d.file_name === "from-browser.zip" && d.downloaded > 0), 5000);
  check("and the file is on its way while it asks", !!early, `${early?.downloaded} bytes`);
  t0 = Date.now();
  await c?.getByRole("button", { name: "Start Download" }).click();
  const p = c && (await until(() => (c.url().includes("#/progress/") ? c : null), 5000, 5));
  check("Start Download: the window goes on as the progress window", !!p, `${Date.now() - t0} ms`);
  await p?.close().catch(() => {});

  // --- a site that locks its videos
  const refused = await r.invoke("capture_url", { url: "https://www.netflix.com/watch/81234567" }).then(() => "", (e) => String(e));
  check("a locked site says so at once", refused.includes("copy protection"), refused.split("\n")[0].slice(0, 90));

  // --- the very first click, with Swoop closed
  await r.quitApp();
  await sleep(500);
  t0 = Date.now();
  await files.click("#zip");
  await r.attachApp();
  const cold = await until(() => r.window("capture/"), 10_000, 10);
  await until(() => cold.evaluate(() => document.body.innerText.includes("Start Download")).catch(() => false), 10_000, 10);
  check("with Swoop closed, the click starts it and asks", !!cold, `${Date.now() - t0} ms`);
  code = summary();
} finally {
  await r.close();
}
process.exit(code);
