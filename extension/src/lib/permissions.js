// Which browser permission each optional feature needs. The manifest lists exactly these.
import { originPattern } from './urls.js';

export const ALL_SITES = '*://*/*';

export const REQUIRED_PERMISSIONS = ['nativeMessaging', 'contextMenus', 'storage', 'activeTab'];
export const OPTIONAL_PERMISSIONS = ['downloads', 'cookies', 'webRequest', 'scripting'];

export const FEATURES = Object.freeze({
  /** Automatic capture of browser downloads. */
  capture: { permissions: ['downloads'], needsSite: false },
  /** Sending the cookies that belong to a download. */
  cookies: { permissions: ['cookies'], needsSite: true },
  /** Hold-a-key bypass (a small content script reports the modifier keys of a click). */
  bypassKey: { permissions: ['scripting'], needsSite: true },
  /** Media and HLS detection. */
  detect: { permissions: ['webRequest'], needsSite: true },
});

/**
 * Argument for permissions.request / contains / remove.
 * @param {string[]} features keys of FEATURES
 * @param {string|null} host a host name, '*' for all sites, or null for no site access
 */
export function permissionsFor(features, host = null) {
  const permissions = [];
  let needsSite = false;
  for (const name of features) {
    const feature = FEATURES[name];
    if (!feature) throw new Error(`Unknown feature: ${name}`);
    for (const permission of feature.permissions) {
      if (!permissions.includes(permission)) permissions.push(permission);
    }
    needsSite = needsSite || feature.needsSite;
  }
  const request = { permissions };
  if (needsSite && host) request.origins = [host === '*' ? ALL_SITES : originPattern(host)];
  return request;
}

/** Features that use site access, given the current settings. */
export function siteFeatures(settings) {
  const features = [];
  if (settings.sendCookies) features.push('cookies');
  if (settings.capture.enabled && settings.bypassModifier !== 'none') features.push('bypassKey');
  return features;
}
