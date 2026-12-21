// Finds direct media files and HLS playlists among observed responses. Pure.
// The extension never fetches or decrypts anything: DRM streams are refused by the app (XFER-9).
import { extensionOf, fileNameFromUrl, hostInList, normalizeHttpUrl } from './urls.js';

export const HLS_MIME = [
  'application/vnd.apple.mpegurl', 'application/x-mpegurl', 'audio/mpegurl', 'audio/x-mpegurl',
];
export const MEDIA_EXTENSIONS = [
  'mp4', 'm4v', 'webm', 'mkv', 'mov', 'ogv', 'mp3', 'm4a', 'aac', 'ogg', 'oga', 'opus', 'flac', 'wav',
];
/** Pieces of segmented streams: not files a user wants one by one. */
const SEGMENT_EXTENSIONS = ['ts', 'm4s', 'm4f', 'cmfv', 'cmfa', 'mpd', 'vtt', 'key'];
const SEGMENT_MIME = ['video/mp2t', 'video/iso.segment', 'audio/iso.segment', 'application/dash+xml'];
export const OBSERVED_TYPES = ['main_frame', 'media', 'xmlhttprequest', 'object', 'other'];
export const MIN_MEDIA_BYTES = 100 * 1024;
export const MAX_PER_TAB = 50;

export function headerValue(headers, name) {
  if (!Array.isArray(headers)) return '';
  const wanted = name.toLowerCase();
  for (const header of headers) {
    if (header && typeof header.name === 'string' && header.name.toLowerCase() === wanted) {
      return typeof header.value === 'string' ? header.value : '';
    }
  }
  return '';
}

/** Total size from Content-Range ("bytes 0-99/1234") or Content-Length; null if unknown. */
export function responseSize(headers, statusCode) {
  const range = /\/\s*(\d+)\s*$/.exec(headerValue(headers, 'content-range'));
  if (range) return Number(range[1]);
  if (statusCode === 206) return null; // a part: its length is not the file's length
  const length = headerValue(headers, 'content-length');
  return /^\d+$/.test(length.trim()) ? Number(length.trim()) : null;
}

function fileNameFromDisposition(value) {
  const star = /filename\*\s*=\s*(?:utf-8|iso-8859-1)''([^;]+)/i.exec(value);
  if (star) {
    try {
      return decodeURIComponent(star[1].trim());
    } catch {
      // Use the plain form below.
    }
  }
  const plain = /filename\s*=\s*(?:"((?:[^"\\]|\\.)*)"|([^;]+))/i.exec(value);
  if (!plain) return '';
  return (plain[1] !== undefined ? plain[1].replace(/\\(.)/g, '$1') : plain[2]).trim();
}

/**
 * @param details the object a webRequest.onHeadersReceived listener gets
 * @returns {null | {kind:'hls'|'file', media:'video'|'audio', url:string, mime:(string|null),
 *   size:(number|null), filename:string}}
 */
export function classifyResponse(details) {
  if (!details || (details.method && details.method !== 'GET')) return null;
  if (details.statusCode !== 200 && details.statusCode !== 206) return null;
  const url = normalizeHttpUrl(details.url);
  if (!url) return null;
  const headers = details.responseHeaders;
  const mime = headerValue(headers, 'content-type').split(';')[0].trim().toLowerCase() || null;
  const urlName = fileNameFromUrl(url);
  const ext = extensionOf(urlName);
  const filename = fileNameFromDisposition(headerValue(headers, 'content-disposition')) || urlName;

  if (ext === 'm3u8' || (mime && HLS_MIME.includes(mime))) {
    return { kind: 'hls', media: 'video', url, mime, size: null, filename };
  }
  if (SEGMENT_EXTENSIONS.includes(ext) || (mime && SEGMENT_MIME.includes(mime))) return null;

  const byMime = mime && (mime.startsWith('video/') || mime.startsWith('audio/'));
  // A generic type is trusted only together with a media extension.
  const generic = !mime || mime === 'application/octet-stream' || mime === 'binary/octet-stream';
  const byExt = MEDIA_EXTENSIONS.includes(ext) && generic;
  if (!byMime && !byExt) return null;

  const size = responseSize(headers, details.statusCode);
  if (size !== null && size < MIN_MEDIA_BYTES) return null;
  const audio = byMime ? mime.startsWith('audio/')
    : ['mp3', 'm4a', 'aac', 'ogg', 'oga', 'opus', 'flac', 'wav'].includes(ext);
  return { kind: 'file', media: audio ? 'audio' : 'video', url, mime, size, filename };
}

/** Detection runs only for sites the user switched it on for. */
export function detectionEnabled(host, settings) {
  return Boolean(host) && hostInList(host, settings && settings.detectSites);
}

/** Per-tab list of detected media; plain data so that it can be kept in session storage. */
export class MediaStore {
  constructor(data) {
    this.tabs = (data && data.tabs) || {};
    this.sites = (data && data.sites) || {};
    this.pages = (data && data.pages) || {};
  }

  /** A new top-level page in the tab: forget what the previous page loaded. */
  navigate(tabId, host, pageUrl = '') {
    this.sites[tabId] = host;
    this.pages[tabId] = pageUrl;
    delete this.tabs[tabId];
  }

  pageOf(tabId) {
    return this.pages[tabId] || '';
  }

  siteOf(tabId) {
    return this.sites[tabId] || '';
  }

  /** @returns {boolean} true if the entry is new */
  add(tabId, entry) {
    const list = this.tabs[tabId] || (this.tabs[tabId] = []);
    if (list.some((item) => item.url === entry.url)) return false;
    if (list.length >= MAX_PER_TAB) return false;
    list.push(entry);
    return true;
  }

  list(tabId) {
    return this.tabs[tabId] ? [...this.tabs[tabId]] : [];
  }

  remove(tabId) {
    delete this.tabs[tabId];
    delete this.sites[tabId];
    delete this.pages[tabId];
  }

  toJSON() {
    return { tabs: this.tabs, sites: this.sites, pages: this.pages };
  }
}
