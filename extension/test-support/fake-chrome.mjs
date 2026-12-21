// A small stand-in for the browser's extension API, for tests.
export function fakeEvent() {
  const listeners = [];
  return {
    addListener: (fn) => { listeners.push(fn); },
    removeListener: (fn) => { const i = listeners.indexOf(fn); if (i >= 0) listeners.splice(i, 1); },
    hasListener: (fn) => listeners.includes(fn),
    emit: (...args) => listeners.map((fn) => fn(...args)),
    count: () => listeners.length,
  };
}

function storageArea() {
  const data = new Map();
  return {
    data,
    async get(keys) {
      const out = {};
      const list = keys === undefined || keys === null ? [...data.keys()] : [].concat(keys);
      for (const key of list) if (data.has(key)) out[key] = structuredClone(data.get(key));
      return out;
    },
    async set(items) {
      for (const [key, value] of Object.entries(items)) data.set(key, structuredClone(value));
    },
    async remove(keys) {
      for (const key of [].concat(keys)) data.delete(key);
    },
  };
}

/**
 * @param {object} options
 *   native: (message) => response | Promise | throws    behaviour of the native host
 *   permissions: string[], origins: string[]             what the user granted
 *   withDownloads / withDeterminingFilename              which optional APIs exist
 */
export function createFakeChrome(options = {}) {
  const calls = [];
  const log = (name, ...args) => { calls.push([name, ...args]); };
  const granted = { permissions: new Set(options.permissions || []), origins: new Set(options.origins || []) };
  const downloadItems = new Map();
  const cookieJar = options.cookies || [];
  const noHost = () => { throw new Error('Specified native messaging host not found.'); };

  const chrome = {
    calls,
    granted,
    downloadItems,
    native: options.native || noHost,
    runtime: {
      id: 'self-extension-id',
      getURL: (path) => `chrome-extension://self-extension-id/${path}`,
      sendNativeMessage(host, message) {
        log('sendNativeMessage', host, message);
        return new Promise((resolve, reject) => {
          try {
            resolve(chrome.native(message));
          } catch (error) {
            reject(error);
          }
        });
      },
      onInstalled: fakeEvent(),
      onStartup: fakeEvent(),
      onMessage: fakeEvent(),
      openOptionsPage: async () => {},
    },
    i18n: { getMessage: (key, subs) => (subs ? `${key}:${[].concat(subs).join(',')}` : key) },
    storage: { local: storageArea(), session: storageArea(), onChanged: fakeEvent() },
    permissions: {
      async contains(request) {
        return (request.permissions || []).every((p) => granted.permissions.has(p))
          && (request.origins || []).every((o) => granted.origins.has(o) || granted.origins.has('*://*/*'));
      },
      onAdded: fakeEvent(),
      onRemoved: fakeEvent(),
    },
    contextMenus: {
      items: [],
      async removeAll() { chrome.contextMenus.items.length = 0; },
      create(item) { chrome.contextMenus.items.push(item); },
      onClicked: fakeEvent(),
    },
    action: { async setBadgeText(details) { log('setBadgeText', details); } },
    commands: { onCommand: fakeEvent() },
    tabs: {
      onRemoved: fakeEvent(),
      async create(details) {
        log('tabs.create', details);
        if (options.tabsFail) throw new Error('no window');
        return { id: 99 };
      },
      async get(id) { return { id }; },
    },
    cookies: {
      async getAll(query) {
        log('cookies.getAll', query);
        return cookieJar;
      },
      async getAllCookieStores() { return []; },
    },
  };

  if (options.withDownloads !== false) {
    chrome.downloads = {
      onCreated: fakeEvent(),
      async cancel(id) {
        log('downloads.cancel', id);
        if (options.cancelFails) throw new Error('cancel failed');
        const item = downloadItems.get(id);
        if (item && item.state === 'in_progress') item.state = 'interrupted';
      },
      async erase(query) {
        log('downloads.erase', query);
        downloadItems.delete(query.id);
      },
      async search(query) {
        const item = downloadItems.get(query.id);
        return item ? [{ ...item }] : [];
      },
      async pause(id) { log('downloads.pause', id); },
      async resume(id) { log('downloads.resume', id); },
      async download(details) {
        log('downloads.download', details);
        if (options.downloadFails) throw new Error('download failed');
        return 1000;
      },
    };
    if (options.withDeterminingFilename) chrome.downloads.onDeterminingFilename = fakeEvent();
  }
  return chrome;
}

export const names = (chrome) => chrome.calls.map((call) => call[0]);
export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
