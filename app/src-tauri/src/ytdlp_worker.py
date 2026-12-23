"""Swoop's helper that keeps yt-dlp loaded, so a video lookup starts at once.

Starting yt-dlp takes one to three seconds before it does any work; most of a
lookup's time was that. Swoop starts this once (see worker.rs) and sends it one
JSON request per line:

  {"id": 1, "url": "https://...", "args": ["-J", ...yt-dlp options...], "js": false,
   "picks": [{"id": "h{h}", "format": "bv*[height<={h}]+ba", "sort": "res:{h}", "merge": "mp4"}]}

Each gets one JSON line back, in whatever order they finish:

  {"id": 1, "ok": true, "info": {...as `yt-dlp -J` prints it...},
   "picks": {"h720": {"formats": ["136", "140"], "ext": "mp4"}}}
  {"id": 1, "ok": false, "stderr": "WARNING: ...\\nERROR: ..."}

A pick with "{h}" in it is worked out for every height the video has.
{"refused": true} isn't answered: it says that YouTube refused what was found.
The helper ends when its input closes, that is, when Swoop exits.
"""

import json
import os
import re
import shutil
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

# Lookups at the same time. Swoop starts fewer; the rest is room for ones it
# has given up on.
THREADS = 8
# Big and of no use to Swoop.
UNUSED = ("automatic_captions", "subtitles", "requested_subtitles", "thumbnails", "heatmap", "comments", "chapters")
COLOURS = re.compile(r"\x1b\[[0-9;]*m")

out = None
out_lock = threading.Lock()


def send(message):
    line = json.dumps(message).encode("ascii") + b"\n"
    with out_lock:
        out.write(line)
        out.flush()


class Log:
    """Collects what yt-dlp would have printed to stderr."""

    def __init__(self):
        self.lines = []

    def debug(self, message):
        pass

    info = debug

    def warning(self, message):
        self.lines.append(COLOURS.sub("", f"WARNING: {message}"))

    def error(self, message):
        self.lines.append(COLOURS.sub("", message))

    def failed(self):
        return any(line.startswith("ERROR:") for line in self.lines)


# YouTube's player code and the answers worked out from it, kept between
# lookups: they stay the same for days and cost about a second to redo.
shared = {}


def share_player_caches(ydl):
    try:
        ie = ydl.get_info_extractor("Youtube")
        for name in ("_code_cache", "_player_cache"):
            own = getattr(ie, name, None)
            if isinstance(own, dict):
                kept = shared.setdefault(name, own)
                if len(kept) > 2000:
                    kept.clear()
                setattr(ie, name, kept)
    except Exception:
        pass  # another yt-dlp version: only slower


def set_runtimes(options, js):
    """YouTube's signed-in players can only be read with a JavaScript runtime,
    which takes three to five seconds; its others can do without. yt-dlp looks
    only for Deno unless told otherwise; Node.js does as well."""
    runtimes = options.get("js_runtimes")
    if not isinstance(runtimes, dict):
        return  # an older yt-dlp
    if not js:
        runtimes.clear()
    elif not shutil.which("deno") and shutil.which("node"):
        runtimes.setdefault("node", {"path": None})


# yt-dlp objects ready for another lookup with the same options, so that its
# connections (YouTube's, mostly) are still open. Never ones with cookies.
idle = {}
idle_lock = threading.Lock()

# YouTube tries things out on some of its visitors, about one in four: of any
# file they get the first minute, and are refused the rest (403). It knows a
# visitor by its cookies, so those of one that gets everything are used for all
# lookups after it. `checked` is when it last did, `number` goes up with every
# change, and `hopeless_until` is for when nobody seems to get everything.
visitor = {"cookies": [], "checked": 0, "number": 0, "hopeless_until": 0}
CHECK_AGAIN = 30 * 60


def borrow(key, log):
    import yt_dlp

    with idle_lock:
        waiting = idle.get(key)
        ydl = waiting.pop() if waiting else None
        now = dict(visitor)
    if ydl:
        ydl.params["logger"] = log
        return ydl
    js, *args = key
    options = yt_dlp.parse_options(args).ydl_opts
    options["logger"] = log
    set_runtimes(options, js)
    ydl = yt_dlp.YoutubeDL(options)
    ydl.swoop_checked, ydl.swoop_number = now["checked"], now["number"]
    if "--cookies" in args:
        ydl.swoop_checked = float("inf")  # signed in: can't be somebody else
    else:
        for cookie in now["cookies"]:
            ydl.cookiejar.set_cookie(cookie)
    share_player_caches(ydl)
    return ydl


def refused(ydl, info):
    """Whether this visitor of YouTube would get only the first minute. Better
    to know that now than when somebody has clicked."""
    now = time.time()
    if info.get("extractor_key") != "Youtube" or now < max(ydl.swoop_checked + CHECK_AGAIN, visitor["hopeless_until"]):
        return False
    link = next((f for f in info.get("formats") or [] if f.get("protocol") == "https" and f.get("filesize")), None)
    if not link or (link.get("available_at") or 0) > now:
        return False  # there's no telling
    try:
        from yt_dlp.networking import Request

        last = link["filesize"] - 1
        headers = {**(link.get("http_headers") or {}), "Range": f"bytes={last}-{last}"}
        ydl.urlopen(Request(link["url"], headers=headers, extensions={"timeout": 4})).close()
    except Exception as e:
        return getattr(e, "status", None) == 403
    if (info.get("duration") or 0) > 120:  # of a short one everybody gets all
        ydl.swoop_checked = now
        with idle_lock:
            if ydl.swoop_number == visitor["number"]:
                cookies = [c for c in ydl.cookiejar if c.domain.endswith("youtube.com")]
                visitor.update(cookies=cookies, checked=now)
    return False


def change_visitor():
    with idle_lock:
        visitor.update(cookies=[], checked=0, number=visitor["number"] + 1)
        old = [ydl for waiting in idle.values() for ydl in waiting]
        idle.clear()
    for ydl in old:
        ydl.close()


def give_back(key, ydl):
    with idle_lock:
        if "--cookies" not in key and ydl.swoop_number == visitor["number"]:
            if len(idle) >= 8 and key not in idle:
                idle.clear()
            waiting = idle.setdefault(key, [])
            if len(waiting) < 4:
                waiting.append(ydl)
                return
    ydl.close()


def single_video(ydl, info):
    """A page with several videos comes back as a list: its first one."""
    for _ in range(4):
        if not info or info.get("_type") not in ("playlist", "multi_video"):
            return info
        entries = [e for e in (info.get("entries") or []) if e]
        if not entries:
            return info
        info = entries[0]
        if info.get("_type") in ("url", "url_transparent"):
            info = ydl.process_ie_result(info, download=False)
    return info


def pick_formats(ydl, info, wanted):
    """Which formats yt-dlp itself would download for each quality."""
    picks = {}
    formats = info.get("formats") or []
    heights = sorted({f["height"] for f in formats if isinstance(f.get("height"), int) and f.get("vcodec") != "none"})
    for how in wanted:
        for h in heights if "{h}" in how["id"] else [""]:
            fill = {k: v.replace("{h}", str(h)) for k, v in how.items() if v}
            try:
                ydl.params["format_sort"] = [s for s in fill.get("sort", "").split(",") if s]
                ydl.params["merge_output_format"] = fill.get("merge")
                copies = [dict(f) for f in formats]
                ydl.sort_formats({"formats": copies, "_format_sort_fields": info.get("_format_sort_fields")})
                chosen = ydl._select_formats(copies, ydl.build_format_selector(fill["format"]))
                if chosen:
                    best = chosen[-1]
                    parts = best.get("requested_formats") or [best]
                    picks[fill["id"]] = {"formats": [f["format_id"] for f in parts], "ext": best.get("ext")}
            except Exception:
                pass  # Swoop then leaves that quality to yt-dlp
    return picks


def look_up(request):
    log, key, ydl = Log(), (bool(request.get("js", True)), *request["args"]), None
    try:
        for left in (4, 3, 2, 1, 0):
            ydl = borrow(key, log)
            info = single_video(ydl, ydl.extract_info(request["url"], download=False))
            if not info:
                raise ValueError("No video formats found")
            if not left or not refused(ydl, info):
                break
            ydl.close()
            if ydl.swoop_checked:
                change_visitor()  # it was the one that used to get everything
            if left == 1:
                visitor["hopeless_until"] = time.time() + CHECK_AGAIN
        ydl.post_extract(info)
        info = ydl.sanitize_info(info)
        for name in UNUSED:
            info.pop(name, None)
        if info.get("formats"):
            info["formats"] = [f for f in info["formats"] if f.get("ext") != "mhtml"]
        sort, merge = ydl.params.get("format_sort"), ydl.params.get("merge_output_format")
        picks = pick_formats(ydl, info, request.get("picks") or [])
        ydl.params.update(format_sort=sort, merge_output_format=merge)
        give_back(key, ydl)
        return {"ok": True, "info": info, "picks": picks}
    except BaseException as e:
        if not log.failed():
            log.error(f"ERROR: {str(e) or type(e).__name__}")
        try:
            if ydl:
                ydl.close()
        except Exception:
            pass
        return {"ok": False, "stderr": "\n".join(log.lines)}


def answer(request):
    try:
        reply = look_up(request)
        reply["id"] = request["id"]
        send(reply)
    except Exception as e:
        send({"id": request.get("id"), "ok": False, "stderr": f"ERROR: {e}"})


def warm_up():
    """Loads what the first lookup would otherwise wait for."""
    try:
        import yt_dlp

        with yt_dlp.YoutubeDL({"quiet": True, "logger": Log()}) as ydl:
            share_player_caches(ydl)
            ydl._request_director  # noqa: B018  (builds the network handlers)
    except Exception:
        pass


def serve():
    global out
    # Answers go to the real stdout; whatever yt-dlp or a plugin prints must
    # not end up between them.
    out = sys.stdout.buffer
    sys.stdout = sys.stderr
    try:
        import yt_dlp  # noqa: F401
        from yt_dlp.version import __version__
    except Exception as e:  # a damaged install: Swoop repairs it
        send({"ready": False, "error": f"{type(e).__name__}: {e}"})
        os._exit(1)
    send({"ready": True, "version": __version__})
    pool = ThreadPoolExecutor(max_workers=THREADS)
    pool.submit(warm_up)
    for line in sys.stdin.buffer:
        try:
            request = json.loads(line)
        except ValueError:
            continue
        if request.get("refused"):
            change_visitor()
        else:
            pool.submit(answer, request)
    os._exit(0)  # don't wait for lookups nobody will read


if __name__ == "__main__":
    serve()
else:
    # A standalone yt-dlp.exe can't run a script, but it loads plugins. As one,
    # this adds a "site" whose only page is the helper.
    from yt_dlp.extractor.common import InfoExtractor

    class SwoopHelperIE(InfoExtractor):
        _VALID_URL = r"swoop:serve"

        def _real_extract(self, url):
            serve()
