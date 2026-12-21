// URL helpers. Pure functions: no browser APIs, so they run under `node --test`.

const MAX_URLS = 100;
const TRAILING = /[.,;:!?'"»”’>\]}]+$/u;

/** Returns the URL as a normalised string if it is http(s), otherwise null. */
export function normalizeHttpUrl(value) {
  if (typeof value !== 'string') return null;
  const text = value.trim();
  if (!text) return null;
  let url;
  try {
    url = new URL(text);
  } catch {
    return null;
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return null;
  if (!url.hostname) return null;
  return url.href;
}

function trimCandidate(candidate) {
  let text = candidate;
  for (;;) {
    const before = text;
    text = text.replace(TRAILING, '');
    // A closing parenthesis belongs to the URL only if it closes one opened inside it.
    while (text.endsWith(')')) {
      const opens = (text.match(/\(/g) || []).length;
      const closes = (text.match(/\)/g) || []).length;
      if (closes > opens) text = text.slice(0, -1);
      else break;
    }
    if (text === before) return text;
  }
}

/**
 * Finds http(s) URLs in free text (a selection). Bare `www.` hosts are treated as https.
 * Returns unique URLs in order of appearance, at most MAX_URLS.
 */
export function extractUrls(text) {
  if (typeof text !== 'string' || !text) return [];
  const found = [];
  const seen = new Set();
  const pattern = /(?:https?:\/\/|www\.)[^\s<>"'`{}|\\^]+/giu;
  for (const match of text.matchAll(pattern)) {
    let candidate = trimCandidate(match[0]);
    if (/^www\./i.test(candidate)) {
      // Must look like a host: www.example.tld
      if (!/^www\.[^./]+\.[^./]+/i.test(candidate)) continue;
      candidate = `https://${candidate}`;
    }
    const url = normalizeHttpUrl(candidate);
    if (!url || seen.has(url)) continue;
    seen.add(url);
    found.push(url);
    if (found.length >= MAX_URLS) break;
  }
  return found;
}

/** Merges URL lists, keeping order, dropping duplicates and anything that is not http(s). */
export function mergeUrls(...lists) {
  const out = [];
  const seen = new Set();
  for (const list of lists) {
    for (const item of list || []) {
      const url = normalizeHttpUrl(item);
      if (!url || seen.has(url)) continue;
      seen.add(url);
      out.push(url);
      if (out.length >= MAX_URLS) return out;
    }
  }
  return out;
}

/** Lower-case host name of a URL, or '' if it cannot be parsed. */
export function hostOf(value) {
  if (typeof value !== 'string' || !value) return '';
  try {
    return new URL(value).hostname.toLowerCase();
  } catch {
    return '';
  }
}

/** Last path component of a local path or URL path ('' if none). */
export function baseName(path) {
  if (typeof path !== 'string') return '';
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || '';
}

/** File name taken from the path of a URL, percent-decoded ('' if none). */
export function fileNameFromUrl(value) {
  let url;
  try {
    url = new URL(value);
  } catch {
    return '';
  }
  const last = baseName(url.pathname);
  if (!last) return '';
  try {
    return decodeURIComponent(last);
  } catch {
    return last;
  }
}

/** Lower-case extension without the dot ('' if none). Accepts a file name or path. */
export function extensionOf(name) {
  const base = baseName(name || '');
  const dot = base.lastIndexOf('.');
  if (dot <= 0 || dot === base.length - 1) return '';
  const ext = base.slice(dot + 1).toLowerCase();
  return /^[a-z0-9_+-]{1,12}$/.test(ext) ? ext : '';
}

/**
 * Normalises what a user types as a site: "https://Example.com/x", "*.example.com" and
 * "example.com" all become "example.com". Returns '' if it is not a plausible host.
 */
export function normalizeSite(input) {
  if (typeof input !== 'string') return '';
  let text = input.trim().toLowerCase();
  if (!text) return '';
  if (/^[a-z][a-z0-9+.-]*:\/\//.test(text)) text = hostOf(text);
  text = text.replace(/^\*\./, '').replace(/^\.+/, '').replace(/[/:].*$/, '').replace(/\.+$/, '');
  if (!text || !/^[a-z0-9\u00a1-\uffff.-]+$/u.test(text) && !/^\[[0-9a-f:]+\]$/.test(text)) return '';
  return text;
}

/** True if `host` is the site or one of its subdomains. */
export function siteMatches(host, site) {
  const h = (host || '').toLowerCase();
  const s = normalizeSite(site);
  if (!h || !s) return false;
  return h === s || h.endsWith(`.${s}`);
}

export function hostInList(host, sites) {
  return Array.isArray(sites) && sites.some((site) => siteMatches(host, site));
}

/** Match pattern that covers exactly one host, for permission requests. */
export function originPattern(host) {
  return `*://${host}/*`;
}

export function isHlsUrl(value) {
  let url;
  try {
    url = new URL(value);
  } catch {
    return false;
  }
  return /\.m3u8$/i.test(url.pathname);
}
