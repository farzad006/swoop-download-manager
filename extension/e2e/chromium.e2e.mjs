// The extension in a real browser: does Swoop get the downloads it should, and
// only those? BROWSER=edge (default) | opera.
// Run: python tools/scripts/hidden_desktop.py node extension/e2e/chromium.e2e.mjs
import { join } from "node:path";
import { BASE, BROWSER, check, exists, EXT_ID, onScreen, panel, pointAt, rig, sleep, summary, until } from "./rig.mjs";

const r = await rig({ settings: { showCaptureDialog: false, showProgressWindow: false, showCompleteDialog: false, startWithBrowser: true } });
let code = 1;
try {
  const startedAt = Math.floor(Date.now() / 1000) - 1;
  await r.startBrowser();
  const ask = (msg) => r.popup.evaluate((m) => chrome.runtime.sendMessage(m), msg);

  const greeted = await until(async () => (await r.invoke("get_settings")).connectedBrowsers?.[BROWSER] >= startedAt);
  check(`Swoop knows that ${BROWSER} is connected`, greeted);

  // --- the toolbar popup
  r.popup = await r.ctx.newPage();
  await r.popup.goto(`chrome-extension://${EXT_ID}/popup.html`);
  const status = await until(async () => ((await r.popup.textContent("#status")).match(/connected|running/i) ? r.popup.textContent("#status") : null));
  check("the popup says it's connected", /connected/i.test(status ?? "") && !/not|isn't/i.test(status ?? ""), status);

  // --- files the page loads
  const page = await r.ctx.newPage();
  await page.goto(`${BASE}/page`);
  const tab = async () => r.popup.evaluate(async (url) => (await chrome.tabs.query({ url }))[0], `${BASE}/page`);
  const files = await until(async () => {
    const { files } = await ask({ type: "popup-state", tab: await tab() });
    return files.some((f) => f.url.includes("clip.mp4")) ? files : null;
  });
  check("a video the page loads is noticed", !!files, files?.map((f) => f.url).join(", "));
  await pointAt(page, "#v");
  check("the button is on the video", (await until(async () => (await panel(page))?.visible, 2000)) === true);

  // --- a page that still builds itself, the way YouTube does: its video waits
  // above the player, which cuts it off, starts there, and gets its place later
  const builds = await r.ctx.newPage();
  await builds.goto(`${BASE}/page`);
  await builds.evaluate(() => {
    const v = document.querySelector("#v");
    const player = Object.assign(document.createElement("div"), { id: "player" });
    player.style.cssText = "position: relative; width: 640px; height: 360px; overflow: hidden";
    v.replaceWith(player);
    player.append(v);
    v.style.cssText = "position: absolute; left: 0; top: -100%";
    // How far the button is from the top of the player, all the while.
    window.gap = () => Math.round(document.querySelector("swoop-panel").getBoundingClientRect().top - player.getBoundingClientRect().top);
    window.gaps = new Set();
    setInterval(() => document.querySelector("swoop-panel")?.style.display === "block" && window.gaps.add(window.gap()), 10);
  });
  await pointAt(builds, "#player");
  await until(async () => (await panel(builds))?.visible, 2000);
  await builds.evaluate(async () => {
    const v = document.querySelector("#v");
    const film = document.createElement("canvas");
    setInterval(() => film.getContext("2d").fillRect(0, 0, 9, 9), 50);
    v.removeAttribute("src");
    v.srcObject = film.captureStream();
    await v.play();
    setTimeout(() => (v.style.top = "0"), 400);
  });
  await sleep(900);
  const gaps = await builds.evaluate(() => [...window.gaps]);
  check("and stays there while the page still builds its player", gaps.join() === "8", `${gaps.join(", ")} px below the top`);

  const push = (px) => builds.evaluate((px) => void (document.querySelector("#player").style.marginTop = `${px}px`), px);
  const inPlace = () => until(() => builds.evaluate(() => window.gap() === 8), 1000);
  await push(40);
  check("it goes along when the page moves the player", await inPlace());
  const button = await builds.locator("swoop-panel").boundingBox();
  await builds.mouse.move(button.x + 20, button.y + 10);
  await push(80);
  await sleep(600);
  const now = await builds.locator("swoop-panel").boundingBox();
  await builds.mouse.move(5, 5);
  check("but not while the pointer is on it", now.y === button.y && (await inPlace()), `${now.y - button.y} px`);
  await builds.close();

  // --- downloads
  const inBrowser = (name) => r.popup.evaluate((q) => chrome.downloads.search({ query: [q] }), name);
  const clicked = Date.now();
  await page.click("#zip");
  const row = await until(() => r.rows().find((d) => d.file_name === "from-browser.zip"));
  check("a download goes to Swoop", !!row, row ? `in the list after ${Date.now() - clicked} ms` : "");
  const done = await until(() => r.rows().find((d) => d.id === row?.id && d.status === "completed"));
  check("and gets finished there", !!done && exists(join(done.dest_dir, done.file_name)), done?.dest_dir.replace(r.downloads, ""));
  check("the browser drops its own", (await until(async () => (await inBrowser("from-browser")).length === 0, 3000)) === true);

  await page.click("#html");
  const kept = await until(async () => ((await inBrowser("notes")).length ? inBrowser("notes") : null), 4000);
  check("other types stay with the browser", kept?.length === 1);

  await page.click("#zip", { modifiers: ["Alt"] });
  const own = await until(async () => ((await inBrowser("from-browser")).length ? inBrowser("from-browser") : null), 4000);
  check("Alt+click leaves a download to the browser", own?.length === 1);
  await sleep(300);
  check("and Swoop doesn't take it as well", r.rows().length === 1, `${r.rows().length} in the list`);
  const again = Date.now();
  await page.click("#zip");
  const next = await until(() => r.rows().length === 2, 2500);
  const took = Date.now() - again;
  const dropped = await until(async () => (await inBrowser("from-browser")).length === 1, 3000);
  check("but gets the next one, right after it", next && dropped, next ? `in the list after ${took} ms` : "");

  await ask({ type: "set-capture", enabled: false });
  await page.click("#zip");
  await sleep(1500);
  check("switched off, it leaves everything to the browser", r.rows().length === 2 && (await inBrowser("from-browser")).length === 2);
  await ask({ type: "set-capture", enabled: true });

  // --- Swoop isn't running
  await r.quitApp();
  await sleep(300);
  await page.click("#zip");
  await r.attachApp();
  const another = await until(() => r.rows().filter((d) => d.file_name.startsWith("from-browser")).length === 3);
  check("a download starts Swoop if it isn't running", another);

  // --- the browser starts
  await r.quitApp();
  await sleep(1500);
  const alone = await fetch("http://127.0.0.1:9557/json/version").then(() => false, () => true);
  check("closed by its user, it stays closed", alone);
  await r.closeBrowser();
  const from = Date.now();
  await r.startBrowser();
  const there = await r.attachApp().then(() => Date.now() - from, () => 0);
  await sleep(1000);
  check("Swoop starts with the browser", there, `${there} ms after it`);
  check("and stays out of sight", there && !(await onScreen(from)));
  code = summary();
} finally {
  await r.close();
}
process.exit(code);
