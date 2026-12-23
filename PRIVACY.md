# Privacy policy

*Swoop, by Ali Studio. Last updated December 2026.*

Swoop has **no accounts, no ads, no analytics and no telemetry**. Ali Studio receives no information about you or what you download.

## When Swoop connects to the internet

1. **Downloads you start.** This covers clicking a download in your browser, pasting a link, accepting a copied-link suggestion, or a queue or schedule you set up. Swoop connects to that website and sends what the site needs to give you the file: the address and, for downloads that come from your browser, the same cookies, referrer and browser name your browser would have sent.
2. **Web videos.** When you use *Download this video*, Swoop finds out what the video is available in and downloads it, with the help of the free tool [yt-dlp](https://github.com/yt-dlp/yt-dlp). If *Find videos in advance* is on (it is by default), the finding out already happens when a page with a video loads, so that the list of qualities is there when you click. Either way it only contacts the site the video is on, with the cookies your browser has for that site. (YouTube sees a visitor who isn't signed in, unless the video can't be read that way.) What it finds is kept in memory for up to an hour, and nothing of it is saved unless you download the video. Turn it off in **Options → Videos**.
3. **Keeping the video downloader up to date.** Once a day, if *Keep the video downloader up to date* is on (it is by default), Swoop asks yt-dlp to check for a newer version. That contacts the Python package index (pypi.org) or GitHub, depending on how yt-dlp was installed. No personal information is sent. Turn it off in **Options → Videos**.
4. **Links you choose to open.** Buttons like *Project on GitHub*, *Report a problem* and *Send a gift card* open those web pages in your browser.

Swoop makes no other network connections.

## The browser extension

The extension notices download links and video addresses on the pages you visit so it can offer to download them. That information goes **only to the Swoop app on the same computer** (through your browser's "native messaging" feature), never to the internet. When you download something, or a page with a video loads and *Find videos in advance* is on, the cookies for that one website are passed to Swoop so that it's treated the same as your browser.

## What Swoop keeps on your computer

- Your download list and settings, in `%APPDATA%\com.alistudio.swoop`.
- Temporary cookie files for video downloads. They're deleted when the download finishes, when you remove it, or when you close the video dialog without downloading.
- Partly downloaded files (`.part`, for videos in a folder ending in `.swoop`), next to where the finished file will be, until the download completes.

If *Notice copied links* is on, Swoop looks at your clipboard to offer copied download links. Clipboard contents never leave your computer.

## Changes Swoop makes to Windows

- Registry entries (for your user account only) that let browsers with the Swoop extension talk to Swoop. Swoop refreshes them each time it starts, and they're removed when you uninstall.
- A *Start with Windows* entry, only if you turn that option on.

If *Start with your browser* is on (it is by default), the extension starts Swoop in the background when your browser starts. Turn it off in **Options → General**.

## Contact

Questions: [open an issue](https://github.com/farzad006/swoop-download-manager/issues) or email farzad006@gmail.com.
