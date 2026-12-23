// Opens every window Swoop has, in the real WebView2: does each show what it
// should, and does the main window keep answering meanwhile? (A window built
// from a synchronous command freezes the whole app, and only there.)
// SHOTS=<folder> also saves a picture of each.
// Run: python tools/scripts/hidden_desktop.py node extension/e2e/windows.e2e.mjs
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { BASE, check, exists, rig, sleep, summary, until } from "./rig.mjs";

const r = await rig({ settings: { showCompleteDialog: true } });
const main = r.main();
let code = 1;
const errors = [];
const watched = new Set();
/** Collects what goes wrong in the windows' own scripts. */
const watch = () => r.pages().filter((p) => !watched.has(p)).forEach((p) => watched.add(p) && p.on("pageerror", (e) => errors.push(`${p.url()}: ${e.message}`)));

const says = (w) => w.evaluate(() => [document.body.innerText, ...[...document.querySelectorAll("input, textarea")].map((i) => i.value)].join("\n")).catch(() => "");
const picture = async (w, name) => {
  if (!process.env.SHOTS) return;
  mkdirSync(process.env.SHOTS, { recursive: true });
  await sleep(350); // it takes its size
  await w.screenshot({ path: join(process.env.SHOTS, `${name}.png`) });
};
const answers = () => Promise.race([main.evaluate(() => true), sleep(3000).then(() => false)]);

/** Does `open`, then waits for a window at `route` that shows all of `words`. */
async function shows(name, picked, route, words, open) {
  const t0 = Date.now();
  const failed = [];
  Promise.resolve(open()).catch((e) => failed.push(String(e))); // not awaited: a hang is what this looks for
  const w = await until(() => (route ? r.window(route) : main), 8000);
  watch();
  const missing = async () => {
    const text = w ? await says(w) : "";
    return words.filter((x) => !text.includes(x));
  };
  const ok = w && (await until(async () => !(await missing()).length, 8000));
  const alive = await answers();
  const why = failed[0] ?? (!w ? "it never opened" : !alive ? "the main window froze" : ok ? `${Date.now() - t0} ms` : `without: ${(await missing()).join(", ")}`);
  check(name, ok && alive, why);
  if (w) await picture(w, picked);
  return w;
}
/** How often a window turns to Swoop in a second. (An effect that causes itself again does nothing else.) */
async function asks(w) {
  let n = 0;
  const count = (q) => (n += Number(q.url().includes("ipc.localhost")));
  w.on("request", count);
  await sleep(1000);
  w.off("request", count);
  return n;
}
const press = (w, name) => w.getByRole("button", { name, exact: true }).first().click();
const gone = (w) => until(() => !r.pages().includes(w), 3000);
/** Types into "Add URL", as somebody would. */
const add = async (text) => {
  await press(main, "Add URL");
  await main.getByRole("textbox", { name: "Address" }).fill(text);
  await press(main, "OK");
};

try {
  watch();
  await shows("the main window", "main", "", ["Tasks", "Add URL", "Scheduler", "All Downloads", "Main download queue"], () => {});

  const file = await shows("Add URL with a file: “Download file info”", "file", "capture/", ["later.zip", "Start Download", "Download Later"], () => add(`${BASE}/file/9000000?name=later.zip&rate=100000`));
  await press(file, "Download Later");
  const later = await until(() => r.rows().find((d) => d.file_name === "later.zip" && d.status === "queued"));
  check("Download Later: it waits in the queue and the window closes", later?.queue_id === 1 && (await gone(file)), later?.status);

  const links = await shows("Add URL with several addresses: the list to pick from", "links", "grabber/", ["one.zip", "two.pdf", "2 of 2 selected"], () => add(`${BASE}/file/one.zip\n${BASE}/file/two.pdf`));
  await press(links, "Cancel");
  await gone(links);

  const page = await shows("Add URL with a web page: it offers to look for videos", "page", "capture/", ["This is a web page"], () => add(`${BASE}/video-page`));
  const video = await shows("and shows the one it finds", "video", "video/", ["Best quality", "Friend"], () => press(page, "Look for videos on it"));
  check("the question itself is gone then", await gone(page));
  await press(video, "Cancel");
  await gone(video);

  const slow = await shows("a running download: its progress", "progress", "progress/", ["slow.zip", "Transfer rate", "Progress of each connection", "Receiving data"], async () => {
    await add(`${BASE}/file/12000000?name=slow.zip&rate=250000`);
    await press(await until(() => r.window("capture/")), "Start Download");
  });
  const busy = await asks(slow);
  check("a window only asks Swoop for what it needs", busy < 30, `${busy} times a second`);
  await press(slow, "Pause");
  check("Pause stops it", !!(await until(() => r.rows().find((d) => d.file_name === "slow.zip" && d.status === "paused"))));
  await press(slow, "Close");
  await gone(slow);

  const done = await shows("a finished download", "complete", "progress/", ["Download complete", "report.zip", "Open folder"], async () => {
    await add(`${BASE}/file/3000000?name=report.zip`);
    await press(await until(() => r.window("capture/")), "Start Download");
  });
  const saved = r.rows().find((d) => d.file_name === "report.zip");
  check("and its file is on the disk", !!saved && exists(join(saved.dest_dir, saved.file_name)), saved?.file_name);
  const stays = async (w) => (await sleep(600), r.pages().includes(w));
  await done.getByRole("checkbox").check();
  check("“Don't show this window”: from the next download on", await stays(done));
  await press(done, "Close");
  await gone(done);
  const again = await shows("its properties, asked for right after that", "properties", "progress/", ["Download complete", "report.zip"], () => r.invoke("show_download", { id: saved.id }));
  check("stay on screen as well", await stays(again));
  await press(again, "Close");
  await gone(again);

  const browsers = await shows("“Connect your browsers”", "browsers", "browsers/", ["Connect Swoop to your browsers", "Edge"], () => r.invoke("open_browser_setup_window", { selected: [] }));
  await browsers.close();

  await press(main, "Options");
  for (const tab of await main.getByRole("tab").all()) {
    await tab.click();
    await sleep(60);
  }
  await main.getByRole("tab").first().click();
  await shows("Options, every page of it", "options", "", ["Start Swoop with Windows", "Changes are saved"], () => {});
  await press(main, "Done");
  await shows("the scheduler", "scheduler", "", ["Main download queue", "Files at the same time"], () => press(main, "Scheduler"));
  await main.keyboard.press("Escape");

  check("no errors in any window", !errors.length, errors.slice(0, 3).join(" | "));

  // The PC goes down while a window still asks about a file.
  const before = r.rows().length;
  await add(`${BASE}/file/3000000?name=undecided.zip`);
  await until(() => r.window("capture/"));
  const fetched = await until(() => r.rows().some((d) => d.file_name === "undecided.zip" && d.status === "completed") && exists(join(saved.dest_dir, "undecided.zip")));
  await r.killApp();
  await r.startApp();
  const list = await Promise.race([r.invoke("list_downloads"), sleep(4000)]);
  check("after a power cut while it asks, it starts as usual", list?.length === before, `${list?.length ?? "no answer, instead of"} of ${before} downloads`);
  check("and nothing is left of that file", fetched && r.rows().length === before && !exists(join(saved.dest_dir, "undecided.zip")));
  code = summary();
} finally {
  await r.close();
}
process.exit(code);
