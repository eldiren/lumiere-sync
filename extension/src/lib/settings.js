// Settings: built-in defaults < defaults sent by the app < what the user changed here.
import { normalizeSite } from './urls.js';

export const MODIFIERS = ['none', 'alt', 'ctrl', 'shift', 'meta'];

export const BUILTIN_DEFAULTS = Object.freeze({
  capture: Object.freeze({
    enabled: false,
    extensions: Object.freeze([
      '7z', 'apk', 'avi', 'bin', 'bz2', 'deb', 'dmg', 'exe', 'flac', 'gz', 'img', 'iso', 'm4a',
      'm4v', 'mkv', 'mov', 'mp3', 'mp4', 'msi', 'pkg', 'rar', 'rpm', 'tar', 'tgz', 'wav',
      'webm', 'xz', 'zip', 'zst',
    ]),
    minSizeKib: 1024,
    excludedSites: Object.freeze([]),
    onlySites: Object.freeze([]),
  }),
  bypassModifier: 'alt',
  sendCookies: true,
  detectSites: Object.freeze([]),
});

export const STORAGE_KEYS = Object.freeze({
  user: 'userSettings', // only the keys the user changed
  app: 'appConfig', // last `config` answer from the app
  bypassUntil: 'bypassUntil',
  lastResult: 'lastResult',
});

function cleanExtensions(list) {
  if (!Array.isArray(list)) return undefined;
  const out = [];
  for (const item of list) {
    if (typeof item !== 'string') continue;
    const ext = item.trim().toLowerCase().replace(/^\*?\./, '');
    if (/^[a-z0-9_+-]{1,12}$/.test(ext) && !out.includes(ext)) out.push(ext);
  }
  return out;
}

function cleanSites(list) {
  if (!Array.isArray(list)) return undefined;
  const out = [];
  for (const item of list) {
    const site = normalizeSite(item);
    if (site && !out.includes(site)) out.push(site);
  }
  return out;
}

function cleanSize(value) {
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) return undefined;
  return Math.min(Math.floor(value), 1024 * 1024 * 1024);
}

/** Keeps only known, well-typed keys. Used for the app's answer and for stored user settings. */
export function sanitizePartial(input) {
  const out = {};
  if (!input || typeof input !== 'object') return out;
  const capture = input.capture;
  if (capture && typeof capture === 'object') {
    const c = {};
    if (typeof capture.enabled === 'boolean') c.enabled = capture.enabled;
    const extensions = cleanExtensions(capture.extensions);
    if (extensions) c.extensions = extensions;
    const size = cleanSize(capture.minSizeKib);
    if (size !== undefined) c.minSizeKib = size;
    const excluded = cleanSites(capture.excludedSites);
    if (excluded) c.excludedSites = excluded;
    const only = cleanSites(capture.onlySites);
    if (only) c.onlySites = only;
    if (Object.keys(c).length) out.capture = c;
  }
  if (MODIFIERS.includes(input.bypassModifier)) out.bypassModifier = input.bypassModifier;
  if (typeof input.sendCookies === 'boolean') out.sendCookies = input.sendCookies;
  const detect = cleanSites(input.detectSites);
  if (detect) out.detectSites = detect;
  return out;
}

/** The app may only set capture defaults (see PROTOCOL.md). */
export function sanitizeAppConfig(response) {
  const partial = sanitizePartial({ capture: response && response.capture });
  if (partial.capture) delete partial.capture.onlySites;
  return partial;
}

function layer(base, over) {
  const out = { ...base, ...over };
  out.capture = { ...base.capture, ...(over && over.capture) };
  return out;
}

/** Effective settings. `appConfig` and `user` are partial and may be missing. */
export function mergeSettings(appConfig, user) {
  const merged = layer(layer(BUILTIN_DEFAULTS, sanitizePartial(appConfig)), sanitizePartial(user));
  return {
    capture: {
      enabled: merged.capture.enabled,
      extensions: [...merged.capture.extensions],
      minSizeKib: merged.capture.minSizeKib,
      excludedSites: [...merged.capture.excludedSites],
      onlySites: [...merged.capture.onlySites],
    },
    bypassModifier: merged.bypassModifier,
    sendCookies: merged.sendCookies,
    detectSites: [...merged.detectSites],
  };
}

/** Returns a new user-settings object with `patch` applied (capture keys merge one level deep). */
export function patchUser(user, patch) {
  const current = sanitizePartial(user);
  const next = { ...current, ...patch };
  if (patch && patch.capture) next.capture = { ...current.capture, ...patch.capture };
  return sanitizePartial(next);
}

export async function loadState(api) {
  const keys = [STORAGE_KEYS.user, STORAGE_KEYS.app];
  const stored = await api.storage.local.get(keys);
  const user = sanitizePartial(stored[STORAGE_KEYS.user]);
  const appConfig = sanitizePartial(stored[STORAGE_KEYS.app]);
  return { user, appConfig, settings: mergeSettings(appConfig, user) };
}

export function parseList(text) {
  return String(text || '')
    .split(/[\s,;]+/)
    .map((part) => part.trim())
    .filter(Boolean);
}
