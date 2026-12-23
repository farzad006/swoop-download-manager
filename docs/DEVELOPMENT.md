# Developing Swoop

## How it fits together

```
Browser extension (WXT, MV3/MV2)
   │  native messaging (stdio, length-prefixed JSON), one connection for as long as the browser runs
   ▼
swoop-host.exe ── one JSON line each way over \\.\pipe\swoop ──► Swoop.exe (Tauri)
      ◄── events: changed settings, videos it has looked up ───   ├─ swoop-engine: segmented, resumable HTTP(S)
                                                                  ├─ yt-dlp finds videos, swoop-engine fetches them, ffmpeg joins picture and sound
                                                                  ├─ SQLite: downloads, queues, settings
                                                                  └─ React UI
```

| Folder | What's in it |
| --- | --- |
| `crates/engine` | `swoop-engine`: probes, splits files into ranges, dynamic segmentation (idle connections take half of the largest remaining range), If-Range validation, resume from `.part.meta`, speed limiter |
| `crates/host` | `swoop-host.exe`: the native-messaging relay browsers start and keep running. Handles messages side by side, passes Swoop's events on, and starts Swoop when the browser starts (if the extension asks for it) or for a real download |
| `app/src-tauri` | Backend: manager, queues/scheduler, clipboard monitor, browser detection and host registration (HKCU), video lookups and downloads, windows, pipe server |
| `app/src` | React + Tailwind UI. Each window loads `index.html#/<route>` (main, progress, capture, video, grabber, browsers) |
| `extension` | Browser extension: download takeover, media sniffing, finding videos in advance, "Download this video" button with its list of qualities, context menus, popup |
| `tools/testserver` | Local HTTP server with knobs for ranges, throttling, dropped connections, changing ETags and status codes, two test pages, and `/dir/` for the files in a folder |
| `tools/scripts` | `hidden_desktop.py` (runs something without its windows showing on your screen), `fake_browser.py` (talks to swoop-host like a browser), installer helpers, icon builders |
| `branding` | Logo sources and renders ([branding/README.md](../branding/README.md)) |

### Why windows open at once

A click used to wait for Swoop to start, then for a window to load, then for yt-dlp to read the page. Now each of these has happened before:

- **Swoop is running.** The extension starts it (hidden) with the browser, unless `startWithBrowser` is off. If it isn't running after all, `swoop-host` starts it for real requests only.
- **A window is waiting.** `windows.rs` keeps one hidden, fully loaded window (route `spare`) that becomes the next pop-up. A fresh one is made afterwards.
- **The video has been looked up.** When a page has a video, the extension sends its address (`video-prefetch`); the result comes back as an event. yt-dlp itself runs as one lasting process (`worker.rs`, `ytdlp_worker.py`), because starting it takes longer than most lookups. HLS lists are read directly (`hls.rs`). A site that answers "too many requests" or asks whether it's a bot isn't asked in advance for two hours (`had_enough` in `video.rs`), only on a click.
- **The file is already coming.** `prompt.rs` starts a download while "Download file info" is still open. Cancel deletes it again.

`fetch.rs` downloads the formats yt-dlp picked with several connections. Whatever it can't handle (live streams, unusual protocols, servers that refuse it) goes to yt-dlp as before.

YouTube tries things out on some of its visitors: about one in four gets only the first minute of any file, and a 403 for the rest. The helper therefore asks for the last byte of a file before it hands out a lookup, comes back as another visitor when that's refused, and keeps the cookies of one that gets everything (`visitor` in `ytdlp_worker.py`). A check that asks for the start of a file, or of a video shorter than about a minute, passes for everybody.

## Tests

```bash
cargo test --workspace                          # engine, app, host
cargo test -p swoop -- --ignored public_hls     # real HLS download via yt-dlp + ffmpeg (network)
cargo test -p swoop -- --ignored --nocapture live_speed   # how fast a real video comes in (network)
npm --prefix extension test                     # extension rules
```

Engine tests run against `tools/testserver` and check every file byte for byte against the server's generated pattern. Tests that need yt-dlp or ffmpeg skip themselves when those aren't installed.

**End to end**, with a real browser and the real windows. Build once:

```bash
npm --prefix app run build
cargo build -p swoop --features tauri/custom-protocol     # the UI inside the program; on its own, or the feature is lost
cargo build -p swoop-host -p swoop-testserver
npm --prefix extension run build:chrome
```

Then run any of these, one at a time (only one Swoop can run, so quit yours first):

```bash
python tools/scripts/hidden_desktop.py node extension/e2e/chromium.e2e.mjs      # does Swoop get the downloads it should, and only those? BROWSER=edge (default) or opera
python tools/scripts/hidden_desktop.py node extension/e2e/video-speed.e2e.mjs   # milliseconds from each click until its window is on the screen
python tools/scripts/hidden_desktop.py node extension/e2e/windows.e2e.mjs       # opens every window; SHOTS=<folder> saves pictures
```

What they share is in `extension/e2e/rig.mjs`: a throwaway browser profile, download list and download folder, so nothing touches your own. `hidden_desktop.py` keeps their windows off your screen; leave it out to watch. Set `SWOOP_BUILD` if the programs aren't in `target/debug`, and `DEBUG=1` to see what they print.

- While it runs, a test Swoop registers itself as the program your browsers talk to. Start your installed Swoop once afterwards to undo that.
- Edge and Chrome 137+ ignore `--load-extension`, so for Edge the extension is loaded through the debugger.

## UI preview without the backend

`npm --prefix app run dev`, then open http://localhost:1420. A dev-only mock (`app/src/dev/mockBackend.ts`, never bundled) supplies sample data. Add one of these to the address:

| | |
| --- | --- |
| `?onboarding=1` | the welcome tour |
| `?empty=1` | a new user, without downloads |
| `?many=1` | a long list |
| `?clip=1` | a copied link is offered |
| `?slow=1` | a video lookup that takes its time (`#/video/demo`) |
| `?locked=1` | a video with copy protection |
| `?misread=1` | a page that couldn't be read properly |

`node app/scripts/screenshots.mjs` regenerates `docs/screenshots` from it.

## Releasing

Releases are built by GitHub Actions ([.github/workflows/release.yml](../.github/workflows/release.yml)), not on a developer's PC:

1. Bump the version in `app/src-tauri/tauri.conf.json`, `app/src-tauri/Cargo.toml`, `app/package.json`, `extension/package.json` and `extension/wxt.config.ts` (and in the lock files: `Cargo.lock` and both `package-lock.json`).
2. Optionally write release notes in `docs/release-notes/v<version>.md` (otherwise GitHub generates them).
3. Commit, push, then tag: `git tag v<version> && git push origin v<version>`.

The workflow checks the tag matches the app version, runs the tests, builds the installer and the extension zips, and publishes the release with `SHA256SUMS.txt`. The installer is always uploaded as **`Swoop-Setup-x64.exe`**, so the README's download button (`releases/latest/download/Swoop-Setup-x64.exe`) serves the newest version.

## Notes

- The Chromium extension ID is fixed by the public key in `extension/extension-key.json`; the native host only accepts that ID (and `swoop@alistudio` for Firefox).
- Browsers don't let installers add non-store extensions, and they ignore `edge://`/`chrome://` URLs passed on the command line. That's why setup is guided (installer page plus the "Connect your browsers" window).
- **Firefox signing:** sign the Firefox build for free as an unlisted add-on (`npx web-ext sign --channel unlisted` in `extension/.output/firefox-mv2`, with AMO API keys), save it as `extension/.output/swoop-firefox.xpi`, and build the installer; the setup window then offers one-click **Install in Firefox**.
- `swoop-host.exe` stays running with the browser, so the installer moves it aside before it writes the new one (`NSIS_HOOK_PREINSTALL` in `installer.nsh`). After an update the extension notices that Swoop has a newer version and reloads itself once.
- The installer is Tauri's stock NSIS template (`app/src-tauri/installer/tauri-2.12.2-installer.nsi`, MIT/Apache-2.0, © Tauri Programme within The Commons Conservancy) plus one page (`browser-page.nsi`). After upgrading the Tauri CLI, re-fetch its template and rerun `python tools/scripts/splice_installer.py <template>`.
- Swoop was called OurIDM before 1.0; the app copies OurIDM's data on first start.
