// The same background script as an event page in Firefox: `browser` global, no
// downloads.onDeterminingFilename, optional APIs absent until granted.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createFakeChrome, names, sleep } from '../test-support/fake-chrome.mjs';

const browser = createFakeChrome({ withDownloads: false });
browser.runtime.getBrowserInfo = async () => ({ name: 'Firefox' });
delete browser.storage.session; // older Firefox: falls back to memory
globalThis.browser = browser;
await import('../src/background.js');

const ITEM = {
  id: 3, url: 'https://files.example.com/disk.iso', filename: '/home/me/Downloads/disk.iso',
  referrer: 'https://www.example.com/', totalBytes: -1, mime: 'application/x-iso9660-image',
  state: 'in_progress', incognito: false, cookieStoreId: 'firefox-container-2',
};

test('loads without the optional APIs', () => {
  assert.equal(browser.downloads, undefined);
  assert.equal(browser.contextMenus.onClicked.count(), 1);
});

test('granting "downloads" later registers onCreated exactly once', () => {
  const granted = createFakeChrome();
  browser.downloads = granted.downloads;
  browser.downloads.cancel = async (id) => { browser.calls.push(['downloads.cancel', id]); browser.downloadItems.get(id).state = 'interrupted'; };
  browser.downloads.search = async ({ id }) => (browser.downloadItems.has(id) ? [{ ...browser.downloadItems.get(id) }] : []);
  browser.downloads.erase = async ({ id }) => { browser.calls.push(['downloads.erase', id]); browser.downloadItems.delete(id); };
  browser.permissions.onAdded.emit({ permissions: ['downloads'] });
  browser.permissions.onAdded.emit({ permissions: ['downloads'] });
  assert.equal(browser.downloads.onCreated.count(), 1);
});

test('capture through onCreated: accepted, with the container cookie store', async () => {
  await browser.storage.local.set({ userSettings: { capture: { enabled: true, extensions: ['iso'] } } });
  browser.storage.onChanged.emit({ userSettings: {} }, 'local');
  browser.granted.permissions.add('cookies');
  browser.granted.origins.add('*://*/*');
  browser.native = () => ({ type: 'ok', id: 'job-1' });
  browser.downloadItems.set(ITEM.id, { ...ITEM });
  browser.downloads.onCreated.emit(ITEM);
  await sleep(50);
  const sent = browser.calls.find((call) => call[0] === 'sendNativeMessage')[2];
  assert.equal(sent.filename, 'disk.iso');
  assert.equal(sent.size, null);
  assert.deepEqual(browser.calls.find((call) => call[0] === 'cookies.getAll')[1], {
    url: 'https://files.example.com/disk.iso', storeId: 'firefox-container-2', firstPartyDomain: null,
  });
  assert.deepEqual(names(browser).filter((n) => n.startsWith('downloads.')), ['downloads.cancel', 'downloads.erase']);
});

test('capture through onCreated: app gone, the download is not touched', async () => {
  browser.calls.length = 0;
  browser.native = () => { throw new Error('No such native application com.lumiere_sync.host'); };
  browser.downloadItems.set(4, { ...ITEM, id: 4 });
  browser.downloads.onCreated.emit({ ...ITEM, id: 4 });
  await sleep(50);
  assert.equal(names(browser).includes('sendNativeMessage'), true);
  assert.deepEqual(names(browser).filter((n) => n.startsWith('downloads.')), []);
  assert.equal(browser.downloadItems.get(4).state, 'in_progress');
});

test('private-window downloads are never captured', async () => {
  browser.calls.length = 0;
  browser.native = () => ({ type: 'ok', id: 1 });
  browser.downloads.onCreated.emit({ ...ITEM, id: 5, incognito: true });
  await sleep(30);
  assert.deepEqual(names(browser), []);
});
