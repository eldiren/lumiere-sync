// Turns the one source manifest (src/manifest.json, written for Chromium) into the manifest of
// each browser, and checks a finished manifest against what this project promises.
import { createHash } from 'node:crypto';

export const BROWSERS = ['chrome', 'edge', 'firefox'];
export const FIREFOX_ID = 'lumiere-sync@lumiere-sync.app';
/** optional_host_permissions needs Firefox 128; it is also the oldest release that still updates. */
export const FIREFOX_MIN_VERSION = '128.0';
export const HOST_NAME = 'com.lumiere_sync.host';
export const REQUIRED_PERMISSIONS = ['nativeMessaging', 'contextMenus', 'storage', 'activeTab'];
export const OPTIONAL_PERMISSIONS = ['downloads', 'cookies', 'webRequest', 'scripting'];

/** Reads `version` from the `[workspace.package]` table of the root Cargo.toml (PKG-4). */
export function cargoVersion(cargoToml) {
  let inTable = false;
  for (const raw of cargoToml.split(/\r?\n/)) {
    const line = raw.trim();
    const table = /^\[([^\]]+)\]$/.exec(line);
    if (table) {
      inTable = table[1].trim() === 'workspace.package';
      continue;
    }
    if (!inTable) continue;
    const match = /^version\s*=\s*"([^"]+)"/.exec(line);
    if (match) return match[1];
  }
  throw new Error('No version found under [workspace.package] in Cargo.toml');
}

/**
 * Browsers accept one to four dot-separated integers only. "1.2.3-beta.1" becomes
 * version "1.2.3" and (Chromium only) version_name "1.2.3-beta.1".
 */
export function manifestVersion(version) {
  const match = /^(\d+)\.(\d+)\.(\d+)(?:[-+].+)?$/.exec(version);
  if (!match) throw new Error(`Not a semantic version: ${version}`);
  const numeric = `${Number(match[1])}.${Number(match[2])}.${Number(match[3])}`;
  for (const part of numeric.split('.')) {
    if (Number(part) > 65535) throw new Error(`Version part too large for a browser: ${version}`);
  }
  return { version: numeric, versionName: numeric === version ? null : version };
}

/** Chromium extension ID from the manifest `key` (base64 DER SubjectPublicKeyInfo). */
export function extensionIdFromKey(keyBase64) {
  const digest = createHash('sha256').update(Buffer.from(keyBase64, 'base64')).digest('hex');
  return [...digest.slice(0, 32)].map((c) => String.fromCharCode(97 + parseInt(c, 16))).join('');
}

/**
 * @param {object} base parsed src/manifest.json
 * @param {'chrome'|'edge'|'firefox'} browser
 * @param {string} version from Cargo.toml
 * @param {{includeKey?: boolean}} options includeKey=false for a store upload: the stores sign
 *   with their own key and refuse or ignore ours
 */
export function buildManifest(base, browser, version, { includeKey = true } = {}) {
  if (!BROWSERS.includes(browser)) throw new Error(`Unknown browser: ${browser}`);
  const manifest = structuredClone(base);
  const { version: numeric, versionName } = manifestVersion(version);
  manifest.version = numeric;

  if (browser === 'firefox') {
    delete manifest.key;
    delete manifest.minimum_chrome_version;
    // Firefox has no extension service worker: the same module runs as an event page.
    manifest.background = { scripts: [base.background.service_worker], type: 'module' };
    manifest.browser_specific_settings = {
      gecko: {
        id: FIREFOX_ID,
        strict_min_version: FIREFOX_MIN_VERSION,
        data_collection_permissions: { required: ['none'] },
      },
    };
  } else {
    if (versionName) manifest.version_name = versionName;
    if (!includeKey) delete manifest.key;
  }
  return manifest;
}

/** @returns {string[]} problems; empty if the manifest is acceptable */
export function validateManifest(manifest, browser, { expectKey = true, files = null } = {}) {
  const problems = [];
  const need = (condition, text) => { if (!condition) problems.push(`${browser}: ${text}`); };
  const list = (value) => (Array.isArray(value) ? value : []);

  need(manifest.manifest_version === 3, 'manifest_version must be 3');
  need(typeof manifest.name === 'string' && manifest.name.length > 0, 'name is missing');
  need(/^\d+(\.\d+){0,3}$/.test(manifest.version || ''), 'version must be 1-4 dot-separated integers');
  need(manifest.version !== '0.0.0', 'version is still the placeholder');
  need(manifest.default_locale === 'en', 'default_locale must be "en"');
  need(typeof manifest.description === 'string', 'description is missing');
  for (const size of ['16', '32', '48', '128']) {
    need(manifest.icons && typeof manifest.icons[size] === 'string', `icon ${size} is missing`);
  }
  need(manifest.action && manifest.action.default_popup, 'action.default_popup is missing');
  need(manifest.options_ui && manifest.options_ui.page, 'options_ui.page is missing');

  const required = list(manifest.permissions);
  const optional = list(manifest.optional_permissions);
  need(JSON.stringify([...required].sort()) === JSON.stringify([...REQUIRED_PERMISSIONS].sort()),
    `permissions must be exactly ${REQUIRED_PERMISSIONS.join(', ')} (found ${required.join(', ')})`);
  need(JSON.stringify([...optional].sort()) === JSON.stringify([...OPTIONAL_PERMISSIONS].sort()),
    `optional_permissions must be exactly ${OPTIONAL_PERMISSIONS.join(', ')}`);
  for (const permission of optional) {
    need(!required.includes(permission), `${permission} is both required and optional`);
  }
  need(required.every((p) => !/[:/*<]/.test(p)), 'permissions must not contain host patterns');
  need(list(manifest.host_permissions).length === 0, 'host_permissions must be empty: site access is optional');
  need(list(manifest.optional_host_permissions).length > 0, 'optional_host_permissions is missing');
  need(manifest.content_scripts === undefined, 'no static content_scripts: they would need site access at install');
  need(manifest.externally_connectable === undefined, 'externally_connectable must not be set');
  need(manifest.web_accessible_resources === undefined, 'web_accessible_resources must not be set');
  need(manifest.update_url === undefined, 'update_url must not be set');
  const csp = manifest.content_security_policy;
  need(csp === undefined || !/unsafe-eval|https?:/.test(JSON.stringify(csp)), 'CSP must not allow remote or eval code');

  const background = manifest.background || {};
  if (browser === 'firefox') {
    need(Array.isArray(background.scripts) && background.scripts.length > 0, 'background.scripts is required');
    need(background.service_worker === undefined, 'background.service_worker is not supported by Firefox');
    const gecko = manifest.browser_specific_settings && manifest.browser_specific_settings.gecko;
    need(gecko && gecko.id === FIREFOX_ID, `browser_specific_settings.gecko.id must be ${FIREFOX_ID}`);
    need(gecko && typeof gecko.strict_min_version === 'string', 'gecko.strict_min_version is missing');
    need(gecko && gecko.data_collection_permissions
      && JSON.stringify(gecko.data_collection_permissions.required) === '["none"]',
    'gecko.data_collection_permissions.required must be ["none"]');
    need(manifest.key === undefined, 'key is a Chromium field');
    need(manifest.minimum_chrome_version === undefined, 'minimum_chrome_version is a Chromium field');
  } else {
    need(typeof background.service_worker === 'string', 'background.service_worker is required');
    need(background.scripts === undefined, 'background.scripts must not be set');
    need(manifest.browser_specific_settings === undefined, 'browser_specific_settings is a Firefox field');
    if (expectKey) {
      need(typeof manifest.key === 'string' && manifest.key.length > 300, 'key (public key) is missing');
      need(!/PRIVATE/.test(manifest.key || ''), 'key must be the PUBLIC key');
    } else {
      need(manifest.key === undefined, 'key must be absent in a store build');
    }
  }
  need(background.type === 'module', 'background.type must be "module"');

  if (files) {
    const referenced = [
      ...Object.values(manifest.icons || {}),
      ...Object.values((manifest.action && manifest.action.default_icon) || {}),
      manifest.action && manifest.action.default_popup,
      manifest.options_ui && manifest.options_ui.page,
      background.service_worker,
      ...list(background.scripts),
      '_locales/en/messages.json',
    ].filter(Boolean);
    for (const file of referenced) need(files.has(file), `referenced file is missing: ${file}`);
  }
  return problems;
}
