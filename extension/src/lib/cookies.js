// Cookie header for one download: only what the browser itself would send to that URL.
import { hostOf, originPattern } from './urls.js';

function domainMatches(cookie, host) {
  const domain = String(cookie.domain || '').toLowerCase().replace(/^\./, '');
  if (!domain) return false;
  if (cookie.hostOnly) return host === domain;
  return host === domain || host.endsWith(`.${domain}`);
}

function pathMatches(cookiePath, requestPath) {
  const path = cookiePath || '/';
  if (requestPath === path) return true;
  if (!requestPath.startsWith(path)) return false;
  return path.endsWith('/') || requestPath[path.length] === '/';
}

export function cookieMatchesUrl(cookie, value, nowSeconds = Date.now() / 1000) {
  let url;
  try {
    url = new URL(value);
  } catch {
    return false;
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return false;
  if (!cookie || typeof cookie.value !== 'string') return false;
  if (cookie.secure && url.protocol !== 'https:') return false;
  if (typeof cookie.expirationDate === 'number' && cookie.expirationDate <= nowSeconds) return false;
  if (!domainMatches(cookie, url.hostname.toLowerCase())) return false;
  return pathMatches(cookie.path, url.pathname || '/');
}

/** "name=value; name2=value2" in the order a browser uses: longest path first. */
export function buildCookieHeader(cookies, url, nowSeconds = Date.now() / 1000) {
  if (!Array.isArray(cookies)) return '';
  return cookies
    .filter((cookie) => cookieMatchesUrl(cookie, url, nowSeconds))
    // Control characters and separators would corrupt the header; a browser never stores them.
    .filter((cookie) => !/[\u0000-\u001f\u007f;]/.test(`${cookie.name || ''}${cookie.value}`))
    .map((cookie, index) => ({ cookie, index }))
    .sort((a, b) => (b.cookie.path || '/').length - (a.cookie.path || '/').length || a.index - b.index)
    .map(({ cookie }) => (cookie.name ? `${cookie.name}=${cookie.value}` : cookie.value))
    .join('; ');
}

/**
 * Reads the cookies for `url` if, and only if, the user granted the `cookies` permission and
 * access to that host. Never throws: without access the download goes out without cookies.
 */
export async function getCookieHeader(api, url, { storeId, enabled = true } = {}) {
  try {
    if (!enabled || !api.cookies) return '';
    const host = hostOf(url);
    if (!host) return '';
    const allowed = await api.permissions.contains({
      permissions: ['cookies'],
      origins: [originPattern(host)],
    });
    if (!allowed) return '';
    const query = { url };
    if (storeId) query.storeId = storeId;
    // Firefox with first-party isolation rejects the call unless this key is present.
    if (api.runtime.getBrowserInfo) query.firstPartyDomain = null;
    const cookies = await api.cookies.getAll(query);
    return buildCookieHeader(cookies, url);
  } catch {
    return '';
  }
}
