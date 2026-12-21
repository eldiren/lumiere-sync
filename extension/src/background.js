// Background service worker (Chrome, Edge) / event page (Firefox). Wiring only: the logic lives
// in lib/ and is unit-tested there. Listeners are registered synchronously at start-up so that
// the browser can wake this script for them.
import { api } from './lib/api.js';
import { getCookieHeader } from './lib/cookies.js';
import {
  CAPTURE_TIMEOUT_MS, SETTLE_GRACE_MS, captureDownload, manualDownload, settleOnce,
} from './lib/handoff.js';
import { MediaStore, OBSERVED_TYPES, classifyResponse, detectionEnabled } from './lib/media.js';
import {
  buildConfigRequest, buildPing, parseConfigResponse, parsePong,
} from './lib/messages.js';
import { sendNative } from './lib/native.js';
import { ALL_SITES } from './lib/permissions.js';
import { decideCapture, modifierMatches } from './lib/rules.js';
import { STORAGE_KEYS, loadState, sanitizeAppConfig } from './lib/settings.js';
import { extractUrls, hostOf, isHlsUrl, mergeUrls, normalizeHttpUrl } from './lib/urls.js';

const PING_TIMEOUT_MS = 3000;
const BYPASS_CLICK_MS = 5000; // a modifier-click arms the bypass for this long
const BYPASS_NEXT_MS = 60000; // "let the browser handle the next download"
const BYPASS_SCRIPT_ID = 'ls-bypass-key';
const MAX_SELECTION_URLS = 50;

const t = (key, substitutions) => api.i18n.getMessage(key, substitutions) || key;

// ---------------------------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------------------------

let statePromise = null;
function getState() {
  if (!statePromise) {
    statePromise = loadState(api).catch((error) => {
      statePromise = null;
      throw error;
    });
  }
  return statePromise;
}

// Kept in memory only (storage.session): detected media and the last result. Nothing about
// pages or downloads is written to disk by the extension.
const memory = new Map();
const session = {
  async get(key) {
    if (api.storage.session) return (await api.storage.session.get(key))[key];
    return memory.get(key);
  },
  async set(key, value) {
    if (api.storage.session) await api.storage.session.set({ [key]: value });
    else memory.set(key, value);
  },
};

let mediaStore = null;
const mediaReady = session.get('media').then(
  (data) => { mediaStore = new MediaStore(data); },
  () => { mediaStore = new MediaStore(); },
);
let mediaSaveTimer = null;
function saveMediaSoon() {
  if (mediaSaveTimer) return;
  mediaSaveTimer = setTimeout(() => {
    mediaSaveTimer = null;
    session.set('media', mediaStore.toJSON()).catch(() => {});
  }, 200);
}

function deps(settings) {
  return {
    api,
    userAgent: navigator.userAgent,
    cookieHeader: (url, storeId) => getCookieHeader(api, url, { storeId, enabled: settings.sendCookies }),
  };
}

async function flashBadge(text, tabId) {
  try {
    const target = typeof tabId === 'number' ? { tabId } : {};
    await api.action.setBadgeText({ ...target, text });
    setTimeout(() => {
      const restore = typeof tabId === 'number' && mediaStore ? mediaCountText(tabId) : '';
      Promise.resolve(api.action.setBadgeText({ ...target, text: restore })).catch(() => {});
    }, 4000);
  } catch {
    // Badge is decoration only.
  }
}

function mediaCountText(tabId) {
  const count = mediaStore ? mediaStore.list(tabId).length : 0;
  return count ? String(count) : '';
}

async function report(result, tabId) {
  const messages = {
    app: t('resultApp'),
    refused: result.message ? t('resultRefused', [result.message]) : t('resultRefusedNoReason'),
    browser: t('resultBrowser'),
    tab: t('resultTab'),
    failed: result.code === 'unsupported' ? t('resultUnsupported') : t('resultFailed'),
  };
  await session.set('lastResult', {
    outcome: result.outcome,
    text: messages[result.outcome] || '',
    at: Date.now(),
  }).catch(() => {});
  await flashBadge(result.outcome === 'app' ? '\u2713' : '!', tabId);
}

// ---------------------------------------------------------------------------------------------
// App: ping and defaults
// ---------------------------------------------------------------------------------------------

async function pingApp() {
  try {
    const pong = parsePong(await sendNative(api, buildPing(), PING_TIMEOUT_MS));
    if (!pong.ok) return { reachable: false, code: 'invalid' };
    return { reachable: true, version: pong.version, compatible: pong.compatible };
  } catch (error) {
    return { reachable: false, code: error.code || 'unreachable' };
  }
}

async function refreshAppConfig() {
  try {
    const config = parseConfigResponse(await sendNative(api, buildConfigRequest(), PING_TIMEOUT_MS));
    if (!config) return false;
    await api.storage.local.set({ [STORAGE_KEYS.app]: sanitizeAppConfig(config) });
    return true;
  } catch {
    return false; // The app is not there: keep the last known defaults.
  }
}

// ---------------------------------------------------------------------------------------------
// Context menu
// ---------------------------------------------------------------------------------------------

function createMenus() {
  Promise.resolve(api.contextMenus.removeAll()).then(() => {
    api.contextMenus.create({ id: 'ls-link', title: t('menuLink'), contexts: ['link'] });
    api.contextMenus.create({ id: 'ls-media', title: t('menuMedia'), contexts: ['video', 'audio', 'image'] });
    api.contextMenus.create({ id: 'ls-selection', title: t('menuSelection'), contexts: ['selection'] });
  }).catch(() => {});
}

// Runs in the page (only after a context-menu click, which grants activeTab, and only if the
// user already granted "scripting"). Returns the addresses of links inside the selection.
function collectSelectionLinks() {
  const urls = [];
  const selection = window.getSelection();
  if (!selection) return urls;
  for (let i = 0; i < selection.rangeCount; i += 1) {
    const range = selection.getRangeAt(i);
    const node = range.commonAncestorContainer;
    const root = node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement;
    if (!root) continue;
    const enclosing = root.closest('a[href]');
    if (enclosing) urls.push(enclosing.href);
    for (const anchor of root.querySelectorAll('a[href]')) {
      if (range.intersectsNode(anchor)) urls.push(anchor.href);
    }
  }
  return urls.slice(0, 200);
}

async function selectionLinks(info, tab) {
  if (!api.scripting || !tab || typeof tab.id !== 'number') return [];
  try {
    const results = await api.scripting.executeScript({
      target: { tabId: tab.id, frameIds: [info.frameId || 0] },
      func: collectSelectionLinks,
    });
    return (results && results[0] && Array.isArray(results[0].result)) ? results[0].result : [];
  } catch {
    return [];
  }
}

async function cookieStoreFor(tab) {
  if (!tab) return undefined;
  if (tab.cookieStoreId) return tab.cookieStoreId; // Firefox
  if (!tab.incognito || !api.cookies) return undefined;
  try {
    const stores = await api.cookies.getAllCookieStores();
    const store = stores.find((candidate) => candidate.tabIds.includes(tab.id));
    return store ? store.id : undefined;
  } catch {
    return undefined;
  }
}

async function onMenuClicked(info, tab) {
  const { settings } = await getState();
  const pageUrl = info.pageUrl || (tab && tab.url) || null;
  const referrer = info.frameUrl || pageUrl;
  const tabId = tab && typeof tab.id === 'number' ? tab.id : undefined;

  let urls = [];
  if (info.menuItemId === 'ls-link') urls = mergeUrls([info.linkUrl]);
  else if (info.menuItemId === 'ls-media') urls = mergeUrls([info.srcUrl]);
  else if (info.menuItemId === 'ls-selection') {
    urls = mergeUrls(extractUrls(info.selectionText || ''), await selectionLinks(info, tab));
  }
  urls = urls.slice(0, MAX_SELECTION_URLS);
  if (urls.length === 0) {
    // For example a blob: video (streamed media) or a selection without addresses.
    await report({ outcome: 'failed', code: 'unsupported' }, tabId);
    return;
  }

  const storeId = await cookieStoreFor(tab);
  let last = null;
  for (const url of urls) {
    last = await manualDownload(deps(settings), {
      url, filename: null, referrer, pageUrl, kind: isHlsUrl(url) ? 'hls' : 'file',
      size: null, mime: null, storeId,
    }, { allowTab: urls.length === 1 });
    // The app is not there: no point in waiting for the time-out once per address.
    if (last.outcome === 'failed' && urls.length > 1) break;
  }
  await report(last, tabId);
}

// ---------------------------------------------------------------------------------------------
// Automatic capture (needs the optional "downloads" permission)
// ---------------------------------------------------------------------------------------------

async function runCapture(item) {
  const { settings } = await getState();
  if (!settings.capture.enabled) return;
  const stored = await api.storage.local.get(STORAGE_KEYS.bypassUntil);
  const decision = decideCapture({
    item,
    settings,
    bypassUntil: stored[STORAGE_KEYS.bypassUntil] || 0,
    selfId: api.runtime.id,
  });
  if (decision.reason === 'bypass') {
    await api.storage.local.remove(STORAGE_KEYS.bypassUntil); // one download only
    return;
  }
  if (!decision.capture) return;
  const result = await captureDownload(deps(settings), item, { timeoutMs: CAPTURE_TIMEOUT_MS });
  if (result.outcome !== 'browser') await flashBadge('\u2713');
}

// Chrome and Edge: fires once the suggested file name is known. The file-name step (and with it
// any "Save as" dialog) waits until `suggest` is called, which settleOnce guarantees.
function onDeterminingFilename(item, suggest) {
  settleOnce(() => runCapture(item), () => suggest(), CAPTURE_TIMEOUT_MS + SETTLE_GRACE_MS);
  return true;
}

// Firefox has no onDeterminingFilename; its DownloadItem already carries the file name here.
function onDownloadCreated(item) {
  runCapture(item).catch(() => {});
}

// ---------------------------------------------------------------------------------------------
// Media detection (needs the optional "webRequest" permission and site access)
// ---------------------------------------------------------------------------------------------

async function onHeadersReceived(details) {
  if (typeof details.tabId !== 'number' || details.tabId < 0) return;
  await mediaReady;
  if (details.type === 'main_frame') {
    if (details.statusCode >= 300 && details.statusCode < 400) return;
    mediaStore.navigate(details.tabId, hostOf(details.url), normalizeHttpUrl(details.url) || '');
    saveMediaSoon();
    Promise.resolve(api.action.setBadgeText({ tabId: details.tabId, text: '' })).catch(() => {});
    return;
  }
  const { settings } = await getState();
  const from = details.documentUrl || details.originUrl || details.initiator || '';
  const site = mediaStore.siteOf(details.tabId) || hostOf(from);
  if (!detectionEnabled(site, settings)) return;
  const found = classifyResponse(details);
  if (!found) return;
  if (mediaStore.add(details.tabId, { ...found, referrer: normalizeHttpUrl(from) })) {
    saveMediaSoon();
    Promise.resolve(api.action.setBadgeText({ tabId: details.tabId, text: mediaCountText(details.tabId) }))
      .catch(() => {});
  }
}

// ---------------------------------------------------------------------------------------------
// Optional APIs: present only after the user granted the permission
// ---------------------------------------------------------------------------------------------

function ensureOptionalListeners() {
  const downloads = api.downloads;
  if (downloads) {
    if (downloads.onDeterminingFilename) {
      if (!downloads.onDeterminingFilename.hasListener(onDeterminingFilename)) {
        downloads.onDeterminingFilename.addListener(onDeterminingFilename);
      }
    } else if (!downloads.onCreated.hasListener(onDownloadCreated)) {
      downloads.onCreated.addListener(onDownloadCreated);
    }
  }
  const webRequest = api.webRequest;
  if (webRequest && !webRequest.onHeadersReceived.hasListener(onHeadersReceived)) {
    try {
      webRequest.onHeadersReceived.addListener(
        onHeadersReceived,
        { urls: [ALL_SITES], types: OBSERVED_TYPES },
        ['responseHeaders'],
      );
    } catch {
      // Without site access there is nothing to observe yet.
    }
  }
}

/** The bypass-key content script exists only while capture, the key and "scripting" are all on. */
async function syncBypassScript() {
  if (!api.scripting || !api.scripting.registerContentScripts) return;
  try {
    const { settings } = await getState();
    const wanted = settings.capture.enabled && settings.bypassModifier !== 'none';
    const existing = await api.scripting.getRegisteredContentScripts({ ids: [BYPASS_SCRIPT_ID] });
    if (wanted && existing.length === 0) {
      await api.scripting.registerContentScripts([{
        id: BYPASS_SCRIPT_ID,
        js: ['content/bypass.js'],
        matches: [ALL_SITES], // runs only where the user granted site access
        runAt: 'document_start',
        allFrames: true,
        persistAcrossSessions: true,
      }]);
    } else if (!wanted && existing.length > 0) {
      await api.scripting.unregisterContentScripts({ ids: [BYPASS_SCRIPT_ID] });
    }
  } catch {
    // Not fatal: the shortcut and the popup button still bypass capture.
  }
}

function armBypass(ms) {
  return api.storage.local.set({ [STORAGE_KEYS.bypassUntil]: Date.now() + ms });
}

// ---------------------------------------------------------------------------------------------
// Messages from the popup, the options page and the bypass content script
// ---------------------------------------------------------------------------------------------

function fromOwnPage(sender) {
  return Boolean(sender && sender.id === api.runtime.id && typeof sender.url === 'string'
    && sender.url.startsWith(api.runtime.getURL('')));
}

async function handleMessage(message, sender) {
  if (!message || typeof message.type !== 'string' || !sender || sender.id !== api.runtime.id) return null;

  if (message.type === 'modifier-click') {
    const { settings } = await getState();
    if (settings.capture.enabled && modifierMatches(settings.bypassModifier, message)) {
      await armBypass(BYPASS_CLICK_MS);
    }
    return null;
  }

  // Everything below is for the extension's own pages only.
  if (!fromOwnPage(sender)) return null;

  switch (message.type) {
    case 'status':
      return pingApp();
    case 'refresh-config':
      return { ok: await refreshAppConfig() };
    case 'bypass-next':
      await armBypass(BYPASS_NEXT_MS);
      return { ok: true };
    case 'media': {
      await mediaReady;
      return { items: mediaStore.list(message.tabId), lastResult: await session.get('lastResult') };
    }
    case 'download-media': {
      await mediaReady;
      // Only something this tab really loaded can be requested.
      const entry = mediaStore.list(message.tabId).find((item) => item.url === message.url);
      if (!entry) return { outcome: 'failed', code: 'unsupported' };
      const { settings } = await getState();
      let storeId;
      try {
        storeId = await cookieStoreFor(await api.tabs.get(message.tabId));
      } catch {
        storeId = undefined;
      }
      const result = await manualDownload(deps(settings), {
        url: entry.url,
        filename: entry.filename || null,
        referrer: entry.referrer || mediaStore.pageOf(message.tabId) || null,
        pageUrl: mediaStore.pageOf(message.tabId) || null,
        kind: entry.kind,
        size: entry.size,
        mime: entry.mime,
        storeId,
      });
      await report(result, message.tabId);
      return result;
    }
    default:
      return null;
  }
}

// ---------------------------------------------------------------------------------------------
// Listener registration (synchronous, top level)
// ---------------------------------------------------------------------------------------------

api.runtime.onInstalled.addListener(() => {
  createMenus();
  refreshAppConfig();
  syncBypassScript();
});
api.runtime.onStartup.addListener(() => {
  createMenus();
  refreshAppConfig();
});

api.contextMenus.onClicked.addListener((info, tab) => {
  onMenuClicked(info, tab).catch(() => report({ outcome: 'failed' }));
});

api.runtime.onMessage.addListener((message, sender, sendResponse) => {
  handleMessage(message, sender).then(sendResponse, () => sendResponse(null));
  return true;
});

if (api.commands) {
  api.commands.onCommand.addListener((command) => {
    if (command === 'bypass-next-download') armBypass(BYPASS_NEXT_MS).then(() => flashBadge('\u21b7'));
  });
}

api.storage.onChanged.addListener((changes, area) => {
  if (area !== 'local') return;
  if (changes[STORAGE_KEYS.user] || changes[STORAGE_KEYS.app]) {
    statePromise = null;
    syncBypassScript();
  }
});

api.permissions.onAdded.addListener(() => {
  ensureOptionalListeners();
  syncBypassScript();
});

api.tabs.onRemoved.addListener((tabId) => {
  mediaReady.then(() => {
    mediaStore.remove(tabId);
    saveMediaSoon();
  });
});

ensureOptionalListeners();
