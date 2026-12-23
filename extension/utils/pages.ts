/** Which address stands for the video a player shows. Swoop looks videos up by the address of their page. */

interface Site {
  host: RegExp;
  /** The part of the path that names the video; what follows doesn't matter. */
  path: RegExp;
  /** Query parameters that belong to the name. */
  keep?: string[];
}

/** Sites where many videos share a page (feeds, hover previews) or whose addresses carry things that don't matter. */
const SITES: Site[] = [
  { host: /(^|\.)youtube(-nocookie)?\.com$/, path: /^\/watch$/, keep: ["v"] },
  { host: /(^|\.)youtube(-nocookie)?\.com$/, path: /^\/(shorts|live|embed)\/[\w-]{11}/ },
  { host: /^youtu\.be$/, path: /^\/[\w-]{11}/ },
  { host: /(^|\.)vimeo\.com$/, path: /^\/(video\/|channels\/[^/]+\/|groups\/[^/]+\/videos\/)?\d{6,}(\/[0-9a-f]{8,})?/, keep: ["h"] },
  { host: /(^|\.)dailymotion\.com$/, path: /^\/(embed\/)?video\/\w+/ },
  { host: /^clips\.twitch\.tv$/, path: /^\/[\w-]{10,}/ },
  { host: /(^|\.)twitch\.tv$/, path: /^\/(videos\/\d+|[^/]+\/clip\/[\w-]+)/ },
  { host: /(^|\.)tiktok\.com$/, path: /^\/@[\w.-]*\/video\/\d+/ },
  { host: /(^|\.)instagram\.com$/, path: /^\/([\w.]+\/)?(p|reels?|tv)\/(?!audio\b)[\w-]{5,}/ },
  { host: /(^|\.)facebook\.com$/, path: /^\/watch\/?$/, keep: ["v"] },
  { host: /(^|\.)facebook\.com$/, path: /^\/(reel\/\d+|[^/]+\/videos\/([^/]+\/)?\d+|share\/[vr]\/\w+)/ },
  { host: /(^|\.)(x|twitter)\.com$/, path: /^\/\w+\/status\/\d+/ },
  { host: /(^|\.)reddit\.com$/, path: /^\/(r|user)\/[^/]+\/comments\/\w+/ },
  { host: /^bsky\.app$/, path: /^\/profile\/[^/]+\/post\/\w+/ },
  { host: /(^|\.)threads\.(com|net)$/, path: /^\/@[\w.]+\/post\/[\w-]+/ },
  { host: /(^|\.)bilibili\.com$/, path: /^\/video\/\w+/ },
];

function parse(url: string): URL | null {
  try {
    const u = new URL(url);
    return /^https?:$/.test(u.protocol) ? u : null;
  } catch {
    return null;
  }
}

/** The bare address of the video page `url` leads to, on the sites above; null for anything else. */
export function videoPageOf(url: string): string | null {
  const u = parse(url);
  if (!u) return null;
  for (const site of SITES) {
    const path = site.host.test(u.hostname) ? site.path.exec(u.pathname) : null;
    if (!path) continue;
    const query = new URLSearchParams();
    for (const k of site.keep ?? []) if (u.searchParams.get(k)) query.set(k, u.searchParams.get(k)!);
    // "/watch" without a video is a page of its own.
    if (site.keep?.includes("v") && !query.has("v")) continue;
    return `${u.origin}${path[0]}${query.size ? `?${query}` : ""}`;
  }
  return null;
}

/** A page's address without what changes while it stays the same video: trackers, a start time, the place on the page. */
export function tidyAddress(url: string): string {
  const known = videoPageOf(url);
  if (known) return known;
  const u = parse(url);
  if (!u) return url;
  if (!/^#!?\//.test(u.hash)) u.hash = "";
  const extra = [...u.searchParams.keys()].filter((k) => /^(utm_\w+|fbclid|gclid|igsh(id)?|mc_[ce]id)$/.test(k));
  for (const k of extra) u.searchParams.delete(k);
  return u.toString();
}

/** The page a player's own post or tile links to, where `el` is the player. */
export function linkedPage(el: Element): string | null {
  let at: Element | null = el;
  for (let up = 0; at && up < 24; up++) {
    const said = at.getAttribute("permalink");
    const own = said ? videoPageOf(new URL(said, at.ownerDocument.baseURI).href) : null;
    if (own) return own;
    const pages = new Map<string, Element>();
    for (const a of at.querySelectorAll<HTMLAnchorElement>("a[href]")) {
      const page = videoPageOf(a.href);
      if (page && !pages.has(page)) pages.set(page, a);
      if (pages.size > 3) return null; // the whole feed: too far up
    }
    if (pages.size) {
      // A post that quotes another has two; its date links to itself.
      const dated = [...pages].find(([, a]) => a.querySelector("time"));
      return (dated ?? [...pages][0]!)[0];
    }
    at = at.parentElement ?? ((at.getRootNode() as Partial<ShadowRoot>).host ?? null);
  }
  return null;
}

/** Whether a page says in its head that it's about one video, so that Swoop needn't wait for the player to show. */
export function saysVideo(doc: Document): boolean {
  if (doc.querySelector('meta[property^="og:video"], meta[name="twitter:player"], meta[property="og:type"][content^="video"]')) return true;
  // Lists of videos describe each of theirs.
  const described = [...doc.querySelectorAll('script[type="application/ld+json"]')].map((s) => s.textContent?.match(/"@type"\s*:\s*"VideoObject"/g)?.length ?? 0);
  return described.reduce((a, b) => a + b, 0) === 1;
}
