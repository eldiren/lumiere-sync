// Loads the real background script against a fake Chromium API (service worker flavour:
// `chrome` global, downloads.onDeterminingFilename present) and drives it through its events.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createFakeChrome, fakeEvent, names, sleep } from '../test-support/fake-chrome.mjs';

const chrome = createFakeChrome({ withDeterminingFilename: true });
chrome.webRequest = { onHeadersReceived: fakeEvent() };
globalThis.chrome = chrome;
await import('../src/background.js');

const OWN_PAGE = { id: chrome.runtime.id, url: chrome.runtime.getURL('popup/popup.html') };
const WEB_PAGE = { id: chrome.runtime.id, url: 'https://www.example.com/page', tab: { id: 5 } };

function message(msg, sender = OWN_PAGE) {
  return new Promise((resolve) => {
    const [keepOpen] = chrome.runtime.onMessage.emit(msg, sender, resolve);
    assert.equal(keepOpen, true, 'listener keeps the channel open for the async answer');
  });
}

async function setUser(user) {
  await chrome.storage.local.set({ userSettings: user });
  chrome.storage.onChanged.emit({ userSettings: {} }, 'local');
}

function nativeMessages(type) {
  return chrome.calls.filter((call) => call[0] === 'sendNativeMessage' && call[2].type === type).map((call) => call[2]);
}

const reset = () => { chrome.calls.length = 0; };
const ITEM = {
  id: 11, url: 'https://files.example.com/big.zip', finalUrl: 'https://files.example.com/big.zip',
  filename: 'big.zip', referrer: 'https://www.example.com/page', totalBytes: 80_000_000,
  mime: 'application/zip', state: 'in_progress', incognito: false,
};

/** Fires onDeterminingFilename and resolves when `suggest` has been called. */
function determine(item) {
  chrome.downloadItems.set(item.id, { ...item });
  let calls = 0;
  let done;
  const settled = new Promise((resolve) => { done = resolve; });
  const [async] = chrome.downloads.onDeterminingFilename.emit(item, (...args) => {
    calls += 1;
    assert.deepEqual(args, [], 'the file name is left as the browser chose it');
    done();
  });
  assert.equal(async, true);
  return settled.then(async () => { await sleep(20); return calls; });
}

test('listeners are registered at start-up', () => {
  assert.equal(chrome.contextMenus.onClicked.count(), 1);
  assert.equal(chrome.runtime.onMessage.count(), 1);
  assert.equal(chrome.runtime.onInstalled.count(), 1);
  assert.equal(chrome.downloads.onDeterminingFilename.count(), 1);
  assert.equal(chrome.downloads.onCreated.count(), 0, 'Chromium uses onDeterminingFilename only');
  assert.equal(chrome.webRequest.onHeadersReceived.count(), 1);
  // Granting a permission later must not register anything twice.
  chrome.permissions.onAdded.emit({ permissions: ['downloads'] });
  assert.equal(chrome.downloads.onDeterminingFilename.count(), 1);
  assert.equal(chrome.webRequest.onHeadersReceived.count(), 1);
});

test('install creates the three context menu entries', async () => {
  chrome.runtime.onInstalled.emit({ reason: 'install' });
  await sleep(20);
  assert.deepEqual(chrome.contextMenus.items.map((item) => [item.id, item.contexts]), [
    ['ls-link', ['link']],
    ['ls-media', ['video', 'audio', 'image']],
    ['ls-selection', ['selection']],
  ]);
  assert.equal(chrome.contextMenus.items[0].title, 'menuLink');
});

test('status: unreachable app, then a running one', async () => {
  chrome.native = () => { throw new Error('Specified native messaging host not found.'); };
  assert.deepEqual(await message({ type: 'status' }), { reachable: false, code: 'unreachable' });
  chrome.native = (msg) => (msg.type === 'ping' ? { type: 'pong', version: '1.0.0', protocol: 1 } : null);
  assert.deepEqual(await message({ type: 'status' }), { reachable: true, version: '1.0.0', compatible: true });
  chrome.native = () => ({ type: 'pong', version: '9.0.0', protocol: 2 });
  assert.equal((await message({ type: 'status' })).compatible, false);
});

test('context menu on a link sends one download message', async () => {
  reset();
  chrome.native = () => ({ type: 'ok', id: 1 });
  chrome.contextMenus.onClicked.emit(
    { menuItemId: 'ls-link', linkUrl: 'https://files.example.com/a.zip', pageUrl: 'https://www.example.com/page', frameUrl: 'https://frame.example.com/inner' },
    { id: 5, url: 'https://www.example.com/page' },
  );
  await sleep(30);
  const [sent] = nativeMessages('download');
  assert.equal(sent.url, 'https://files.example.com/a.zip');
  assert.equal(sent.referrer, 'https://frame.example.com/inner');
  assert.equal(sent.pageUrl, 'https://www.example.com/page');
  assert.equal(sent.userAgent, navigator.userAgent);
  assert.equal(sent.cookies, '', 'no cookie permission was granted');
  assert.equal(sent.kind, 'file');
  assert.equal(names(chrome).includes('cookies.getAll'), false);
});

test('context menu on media and on a selection', async () => {
  reset();
  chrome.contextMenus.onClicked.emit({ menuItemId: 'ls-media', srcUrl: 'https://cdn.example.net/live/index.m3u8', pageUrl: 'https://www.example.com/' }, { id: 5 });
  await sleep(30);
  assert.equal(nativeMessages('download')[0].kind, 'hls');

  reset();
  chrome.contextMenus.onClicked.emit({
    menuItemId: 'ls-selection',
    selectionText: 'first https://a.example/1.zip, then https://a.example/2.zip and https://a.example/1.zip again',
    pageUrl: 'https://www.example.com/',
  }, { id: 5 });
  await sleep(50);
  assert.deepEqual(nativeMessages('download').map((m) => m.url), ['https://a.example/1.zip', 'https://a.example/2.zip']);
});

test('a blob: video from the context menu is not sent', async () => {
  reset();
  chrome.contextMenus.onClicked.emit({ menuItemId: 'ls-media', srcUrl: 'blob:https://www.example.com/uuid', pageUrl: 'https://www.example.com/' }, { id: 5 });
  await sleep(30);
  assert.deepEqual(nativeMessages('download'), []);
});

test('cookies are sent once the user granted the cookies permission for that host', async () => {
  reset();
  chrome.granted.permissions.add('cookies');
  chrome.granted.origins.add('*://files.example.com/*');
  chrome.cookies.getAll = async (query) => {
    chrome.calls.push(['cookies.getAll', query]);
    return [{ name: 'sid', value: 'abc', domain: 'files.example.com', hostOnly: true, path: '/', secure: true }];
  };
  chrome.contextMenus.onClicked.emit({ menuItemId: 'ls-link', linkUrl: 'https://files.example.com/a.zip', pageUrl: 'https://www.example.com/' }, { id: 5 });
  await sleep(30);
  assert.equal(nativeMessages('download')[0].cookies, 'sid=abc');
  // A link to another host gets nothing: no access to it.
  reset();
  chrome.contextMenus.onClicked.emit({ menuItemId: 'ls-link', linkUrl: 'https://other.test/a.zip', pageUrl: 'https://www.example.com/' }, { id: 5 });
  await sleep(30);
  assert.equal(nativeMessages('download')[0].cookies, '');
  assert.equal(names(chrome).includes('cookies.getAll'), false);
});

test('capture is off by default: a download is left alone and the app is not asked', async () => {
  reset();
  assert.equal(await determine(ITEM), 1);
  assert.deepEqual(names(chrome), []);
});

test('capture on: accepted download is cancelled, suggest is called once', async () => {
  await setUser({ capture: { enabled: true, extensions: ['zip'], minSizeKib: 1024 } });
  reset();
  chrome.native = () => ({ type: 'ok', id: 77 });
  assert.equal(await determine(ITEM), 1);
  assert.equal(nativeMessages('download').length, 1);
  assert.equal(nativeMessages('download')[0].filename, 'big.zip');
  const order = names(chrome).filter((n) => n === 'sendNativeMessage' || n.startsWith('downloads.'));
  assert.deepEqual(order, ['sendNativeMessage', 'downloads.cancel', 'downloads.erase']);
});

test('capture on, app gone: download untouched, suggest still called once', async () => {
  reset();
  chrome.native = () => { throw new Error('Specified native messaging host not found.'); };
  assert.equal(await determine({ ...ITEM, id: 12 }), 1);
  assert.equal(nativeMessages('download').length, 1);
  assert.deepEqual(names(chrome).filter((n) => n.startsWith('downloads.')), []);
  assert.equal(chrome.downloadItems.get(12).state, 'in_progress');
});

test('rules are applied: wrong type, excluded site, own download', async () => {
  reset();
  chrome.native = () => ({ type: 'ok', id: 1 });
  await determine({ ...ITEM, id: 13, filename: 'readme.txt' });
  await determine({ ...ITEM, id: 14, byExtensionId: chrome.runtime.id });
  await setUser({ capture: { enabled: true, extensions: ['zip'], excludedSites: ['example.com'] } });
  await determine({ ...ITEM, id: 15 });
  assert.deepEqual(nativeMessages('download'), []);
  await setUser({ capture: { enabled: true, extensions: ['zip'], minSizeKib: 1024 } });
});

test('holding the bypass key keeps exactly one download in the browser', async () => {
  reset();
  chrome.native = () => ({ type: 'ok', id: 1 });
  // Wrong key: nothing armed
  await message({ type: 'modifier-click', alt: false, ctrl: true, shift: false, meta: false }, WEB_PAGE);
  await determine({ ...ITEM, id: 20 });
  assert.equal(nativeMessages('download').length, 1);

  reset();
  await message({ type: 'modifier-click', alt: true, ctrl: false, shift: false, meta: false }, WEB_PAGE);
  await determine({ ...ITEM, id: 21 });
  assert.deepEqual(nativeMessages('download'), [], 'bypassed');
  assert.equal(chrome.downloadItems.get(21).state, 'in_progress');
  await determine({ ...ITEM, id: 22 });
  assert.equal(nativeMessages('download').length, 1, 'the next one is captured again');
});

test('"let the browser handle the next download" from the popup and from the shortcut', async () => {
  reset();
  assert.deepEqual(await message({ type: 'bypass-next' }), { ok: true });
  await determine({ ...ITEM, id: 23 });
  assert.deepEqual(nativeMessages('download'), []);

  chrome.commands.onCommand.emit('bypass-next-download');
  await sleep(20);
  await determine({ ...ITEM, id: 24 });
  assert.deepEqual(nativeMessages('download'), []);
  await determine({ ...ITEM, id: 25 });
  assert.equal(nativeMessages('download').length, 1);
});

test('web pages cannot use the messages meant for the extension pages', async () => {
  reset();
  for (const type of ['status', 'bypass-next', 'refresh-config', 'media', 'download-media']) {
    assert.equal(await message({ type, tabId: 1, url: 'https://x.example/a.mp4' }, WEB_PAGE), null, type);
  }
  assert.equal(await message({ type: 'status' }, { id: 'another-extension', url: OWN_PAGE.url }), null);
  assert.equal(await message(null), null);
  assert.deepEqual(names(chrome), []);
  await determine({ ...ITEM, id: 26 });
  assert.equal(nativeMessages('download').length, 1, 'a page could not arm the bypass');
});

test('app defaults arrive through the config message; user choices win', async () => {
  chrome.native = (msg) => (msg.type === 'config'
    ? { type: 'config', capture: { enabled: false, extensions: ['iso'], minSizeKib: 4096, excludedSites: ['bank.example'] } }
    : { type: 'ok', id: 1 });
  assert.deepEqual(await message({ type: 'refresh-config' }), { ok: true });
  const stored = (await chrome.storage.local.get('appConfig')).appConfig;
  assert.deepEqual(stored.capture.excludedSites, ['bank.example']);
  chrome.storage.onChanged.emit({ appConfig: {} }, 'local');
  reset();
  // User said: enabled, zip, 1024 KiB. Only the untouched key (excludedSites) comes from the app.
  await determine({ ...ITEM, id: 30 });
  assert.equal(nativeMessages('download').length, 1);
  reset();
  await determine({ ...ITEM, id: 31, referrer: 'https://www.bank.example/statements' });
  assert.deepEqual(nativeMessages('download'), []);
});

const headers = (object) => Object.entries(object).map(([name, value]) => ({ name, value }));
async function observe(details) {
  await Promise.all(chrome.webRequest.onHeadersReceived.emit({ method: 'GET', statusCode: 200, ...details }));
}

test('media detection: only on sites the user enabled, per tab, reset on navigation', async () => {
  await setUser({ capture: { enabled: true, extensions: ['zip'] }, detectSites: ['video.example'] });
  const video = { 'Content-Type': 'video/mp4', 'Content-Length': '9000000' };

  await observe({ tabId: 1, type: 'main_frame', url: 'https://www.video.example/watch?v=1', responseHeaders: [] });
  await observe({ tabId: 1, type: 'media', url: 'https://cdn.example.net/v/clip.mp4', initiator: 'https://www.video.example', responseHeaders: headers(video) });
  await observe({ tabId: 1, type: 'xmlhttprequest', url: 'https://cdn.example.net/hls/master.m3u8', initiator: 'https://player.example.org', responseHeaders: headers({ 'Content-Type': 'application/vnd.apple.mpegurl' }) });
  await observe({ tabId: 1, type: 'xmlhttprequest', url: 'https://cdn.example.net/hls/seg1.ts', responseHeaders: headers({ 'Content-Type': 'video/mp2t' }) });
  await observe({ tabId: 1, type: 'media', url: 'https://cdn.example.net/v/clip.mp4', responseHeaders: headers(video) });
  // Another tab on a site without detection
  await observe({ tabId: 2, type: 'main_frame', url: 'https://other.test/', responseHeaders: [] });
  await observe({ tabId: 2, type: 'media', url: 'https://cdn.example.net/v/other.mp4', initiator: 'https://other.test', responseHeaders: headers(video) });
  // Requests that belong to no tab
  await observe({ tabId: -1, type: 'media', url: 'https://cdn.example.net/v/bg.mp4', responseHeaders: headers(video) });

  const first = await message({ type: 'media', tabId: 1 });
  assert.deepEqual(first.items.map((item) => [item.kind, item.url]), [
    ['file', 'https://cdn.example.net/v/clip.mp4'],
    ['hls', 'https://cdn.example.net/hls/master.m3u8'],
  ]);
  assert.equal(first.items[0].referrer, 'https://www.video.example/');
  assert.deepEqual((await message({ type: 'media', tabId: 2 })).items, []);

  // The popup can download what was detected, and nothing else.
  reset();
  chrome.native = () => ({ type: 'ok', id: 5 });
  assert.equal((await message({ type: 'download-media', tabId: 1, url: 'https://cdn.example.net/hls/master.m3u8' })).outcome, 'app');
  const [sent] = nativeMessages('download');
  assert.equal(sent.kind, 'hls');
  assert.equal(sent.pageUrl, 'https://www.video.example/watch?v=1');
  assert.equal(sent.referrer, 'https://player.example.org/');
  assert.equal((await message({ type: 'download-media', tabId: 1, url: 'https://evil.example/not-detected.mp4' })).outcome, 'failed');
  assert.equal(nativeMessages('download').length, 1);

  // An app refusal (for example DRM) reaches the popup as text.
  chrome.native = () => ({ type: 'error', message: 'DRM-protected stream' });
  const refused = await message({ type: 'download-media', tabId: 1, url: 'https://cdn.example.net/hls/master.m3u8' });
  assert.deepEqual(refused, { outcome: 'refused', message: 'DRM-protected stream' });
  assert.equal((await message({ type: 'media', tabId: 1 })).lastResult.text, 'resultRefused:DRM-protected stream');

  await observe({ tabId: 1, type: 'main_frame', url: 'https://www.video.example/watch?v=2', responseHeaders: [] });
  assert.deepEqual((await message({ type: 'media', tabId: 1 })).items, []);

  chrome.tabs.onRemoved.emit(2);
});

test('detected media stays in session storage only', async () => {
  await sleep(300);
  assert.ok(chrome.storage.session.data.has('media'));
  const persistent = JSON.stringify([...chrome.storage.local.data.entries()]);
  assert.equal(persistent.includes('cdn.example.net'), false, 'no media address is written to disk');
  assert.equal(persistent.includes('files.example.com'), false, 'no download address is written to disk');
});
