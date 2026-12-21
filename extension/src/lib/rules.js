// Decides whether a browser download is handed to the app. Pure.
import { extensionOf, fileNameFromUrl, hostInList, hostOf, normalizeHttpUrl } from './urls.js';

/** Best file name known for a download item (may be ''). */
export function itemFileName(item) {
  const fromPath = (item.filename || '').split(/[\\/]/).pop() || '';
  if (fromPath) return fromPath;
  return fileNameFromUrl(item.finalUrl || '') || fileNameFromUrl(item.url || '');
}

/** Size in bytes, or null when the browser does not know it. */
export function itemSize(item) {
  for (const value of [item.totalBytes, item.fileSize]) {
    if (typeof value === 'number' && Number.isFinite(value) && value > 0) return value;
  }
  return null;
}

/**
 * @returns {{capture: boolean, reason: string}} reason is one of: disabled, scheme, state, own,
 * private, excluded-site, not-listed-site, type, size, bypass, match.
 * `bypass` means the download matched every rule and the one-time bypass was armed: the caller
 * must disarm it.
 */
export function decideCapture({ item, settings, now = Date.now(), bypassUntil = 0, selfId = '' }) {
  const no = (reason) => ({ capture: false, reason });
  const capture = settings && settings.capture;
  if (!capture || !capture.enabled) return no('disabled');
  const url = normalizeHttpUrl(item.finalUrl || '') || normalizeHttpUrl(item.url || '');
  if (!url) return no('scheme'); // blob:, data:, file: and the like cannot be handed over
  if (item.state && item.state !== 'in_progress') return no('state');
  if (item.byExtensionId && item.byExtensionId === selfId) return no('own');
  if (item.incognito) return no('private');

  const hosts = [hostOf(item.referrer || ''), hostOf(item.url || ''), hostOf(item.finalUrl || '')]
    .filter(Boolean);
  if (hosts.some((host) => hostInList(host, capture.excludedSites))) return no('excluded-site');
  if (capture.onlySites && capture.onlySites.length > 0
    && !hosts.some((host) => hostInList(host, capture.onlySites))) {
    return no('not-listed-site');
  }

  if (capture.extensions && capture.extensions.length > 0) {
    const ext = extensionOf(itemFileName(item));
    if (!ext || !capture.extensions.includes(ext)) return no('type');
  }

  const size = itemSize(item);
  // Unknown size passes: the type rule already matched and many servers send no length.
  if (size !== null && size < (capture.minSizeKib || 0) * 1024) return no('size');

  if (bypassUntil && now < bypassUntil) return no('bypass');
  return { capture: true, reason: 'match' };
}

/** True if the held keys are exactly the configured bypass modifier. */
export function modifierMatches(setting, keys) {
  if (!setting || setting === 'none' || !keys) return false;
  const held = ['alt', 'ctrl', 'shift', 'meta'].filter((name) => keys[name] === true);
  return held.length === 1 && held[0] === setting;
}
