// The "never lose a download" behaviour (spec UI-14), against a fake browser API.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { captureDownload, handOff, manualDownload, settleOnce } from '../src/lib/handoff.js';
import { createFakeChrome, names, sleep } from '../test-support/fake-chrome.mjs';

const ITEM = Object.freeze({
  id: 7,
  url: 'https://files.example.com/get?id=5',
  finalUrl: 'https://cdn.example.net/store/archive.zip',
  filename: 'C:\\Users\\me\\Downloads\\archive.zip',
  referrer: 'https://www.example.com/page',
  totalBytes: 5_000_000,
  mime: 'application/zip',
  state: 'in_progress',
});

function setup(options = {}) {
  const chrome = createFakeChrome(options);
  chrome.downloadItems.set(ITEM.id, { ...ITEM, ...(options.item || {}) });
  const deps = {
    api: chrome,
    userAgent: 'TestAgent/1.0',
    cookieHeader: options.cookieHeader || (async () => 'sid=abc'),
  };
  return { chrome, deps };
}

const downloadCalls = (chrome) => names(chrome).filter((name) => name.startsWith('downloads.'));

test('accepted: the browser download is cancelled only after the app said ok', async () => {
  let release;
  const { chrome, deps } = setup({ native: () => new Promise((resolve) => { release = resolve; }) });
  const pending = captureDownload(deps, ITEM, { timeoutMs: 1000 });
  await sleep(20);
  // The app has been asked and has not answered yet: nothing was done to the download.
  assert.deepEqual(names(chrome), ['sendNativeMessage']);
  assert.equal(chrome.downloadItems.get(ITEM.id).state, 'in_progress');

  release({ type: 'ok', id: 42 });
  const result = await pending;
  assert.equal(result.outcome, 'app');
  assert.equal(result.id, 42);
  assert.deepEqual(result.trace, ['handoff', 'accepted', 'cancel', 'erase']);
  assert.deepEqual(downloadCalls(chrome), ['downloads.cancel', 'downloads.erase']);
  assert.equal(chrome.downloadItems.has(ITEM.id), false);
});

test('the message for a captured download', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 1 }) });
  await captureDownload(deps, ITEM, { timeoutMs: 1000 });
  const [, host, message] = chrome.calls.find((call) => call[0] === 'sendNativeMessage');
  assert.equal(host, 'com.lumiere_sync.host');
  assert.deepEqual(message, {
    type: 'download',
    url: 'https://cdn.example.net/store/archive.zip',
    filename: 'archive.zip',
    referrer: 'https://www.example.com/page',
    userAgent: 'TestAgent/1.0',
    pageUrl: null,
    cookies: 'sid=abc',
    kind: 'file',
    size: 5_000_000,
    mime: 'application/zip',
    captured: true,
  });
});

const untouched = async (name, options, reason) => {
  await test(`${name}: the browser download is never touched`, async () => {
    const { chrome, deps } = setup(options);
    const result = await captureDownload(deps, ITEM, { timeoutMs: 40 });
    assert.equal(result.outcome, 'browser');
    assert.equal(result.reason, reason);
    assert.deepEqual(result.trace, ['handoff', 'released']);
    assert.deepEqual(downloadCalls(chrome), []); // no pause, cancel, erase or restart
    assert.equal(chrome.downloadItems.get(ITEM.id).state, 'in_progress');
  });
};

await untouched('app not installed', {}, 'unreachable');
await untouched('host crashes', { native: () => { throw new Error('Native host has exited.'); } }, 'unreachable');
await untouched('no answer in time', { native: () => new Promise(() => {}) }, 'timeout');
await untouched('app refuses', { native: () => ({ type: 'error', message: 'queue is full' }) }, 'refused');
await untouched('answer is not an object', { native: () => 'ok' }, 'invalid');
await untouched('answer has no job id', { native: () => ({ type: 'ok' }) }, 'invalid');
await untouched('answer of another type', { native: () => ({ type: 'pong', version: '1', protocol: 1 }) }, 'invalid');
await untouched('answer is undefined', { native: () => undefined }, 'invalid');
await untouched('cookie lookup hangs', {
  native: () => ({ type: 'ok', id: 1 }),
  cookieHeader: () => new Promise(() => {}),
}, 'timeout');

test('an ok that arrives after the time-out does not cancel anything', async () => {
  let release;
  const { chrome, deps } = setup({ native: () => new Promise((resolve) => { release = resolve; }) });
  const result = await captureDownload(deps, ITEM, { timeoutMs: 30 });
  assert.equal(result.outcome, 'browser');
  release({ type: 'ok', id: 9 });
  await sleep(30);
  assert.deepEqual(downloadCalls(chrome), []);
  assert.equal(chrome.downloadItems.get(ITEM.id).state, 'in_progress');
});

test('a failing cookie lookup does not stop the hand-off', async () => {
  const { chrome, deps } = setup({
    native: () => ({ type: 'ok', id: 1 }),
    cookieHeader: async () => { throw new Error('no access'); },
  });
  const result = await captureDownload(deps, ITEM, { timeoutMs: 1000 });
  assert.equal(result.outcome, 'app');
  assert.equal(chrome.calls.find((call) => call[0] === 'sendNativeMessage')[2].cookies, '');
});

test('accepted, but the browser had already finished: both keep the file, nothing is erased', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 3 }), item: { state: 'complete' } });
  const result = await captureDownload(deps, ITEM, { timeoutMs: 1000 });
  assert.equal(result.outcome, 'both');
  assert.deepEqual(downloadCalls(chrome), ['downloads.cancel']);
  assert.equal(chrome.downloadItems.get(ITEM.id).state, 'complete');
});

test('accepted, but cancelling fails: the browser download keeps running', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 3 }), cancelFails: true });
  const result = await captureDownload(deps, ITEM, { timeoutMs: 1000 });
  assert.equal(result.outcome, 'both');
  assert.deepEqual(result.trace, ['handoff', 'accepted', 'cancel-failed', 'kept']);
  assert.equal(chrome.downloadItems.get(ITEM.id).state, 'in_progress');
  assert.equal(downloadCalls(chrome).includes('downloads.erase'), false);
});

test('accepted, and the download entry is already gone', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 3 }) });
  chrome.downloadItems.clear();
  const result = await captureDownload(deps, ITEM, { timeoutMs: 1000 });
  assert.equal(result.outcome, 'app');
});

test('a download that cannot be described to the app stays in the browser', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 3 }) });
  const blob = { ...ITEM, url: 'blob:https://example.com/1', finalUrl: 'blob:https://example.com/1' };
  const result = await captureDownload(deps, blob, { timeoutMs: 1000 });
  assert.equal(result.outcome, 'browser');
  assert.equal(result.reason, 'unsupported');
  assert.deepEqual(names(chrome), []); // not even sent
});

test('handOff never rejects', async () => {
  const chrome = createFakeChrome();
  chrome.runtime.sendNativeMessage = () => { throw new Error('API missing'); };
  const result = await handOff({ api: chrome, userAgent: '', cookieHeader: async () => '' },
    { url: 'https://example.com/a.zip' }, 50);
  assert.deepEqual(result, { status: 'failed', code: 'unreachable' });
});

test('settleOnce calls settle exactly once: on success, on failure and at the hard limit', async () => {
  let count = 0;
  assert.equal(await settleOnce(async () => 'done', () => { count += 1; }, 1000), 'done');
  assert.equal(count, 1);

  count = 0;
  await settleOnce(async () => { throw new Error('x'); }, () => { count += 1; }, 1000);
  assert.equal(count, 1);

  count = 0;
  await settleOnce(() => { throw new Error('sync'); }, () => { count += 1; }, 1000);
  assert.equal(count, 1);

  // run() hangs: settle still happens, and only once even when run() finishes later
  count = 0;
  let finish;
  const pending = settleOnce(() => new Promise((resolve) => { finish = resolve; }), () => { count += 1; }, 30);
  await sleep(60);
  assert.equal(count, 1);
  finish();
  await pending;
  assert.equal(count, 1);

  // a throwing settle does not break the caller
  await settleOnce(async () => 1, () => { throw new Error('gone'); }, 1000);
});

// --- downloads the user asked for --------------------------------------------------------------

const REQUEST = Object.freeze({
  url: 'https://example.com/a.zip', filename: null, referrer: 'https://example.com/', pageUrl: 'https://example.com/',
  kind: 'file', size: null, mime: null,
});

test('manual: accepted by the app', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 'j1' }) });
  assert.deepEqual(await manualDownload(deps, REQUEST, { timeoutMs: 50 }), { outcome: 'app', id: 'j1' });
  assert.deepEqual(downloadCalls(chrome), []);
});

test('manual: refused by the app is reported, not retried in the browser', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'error', message: 'DRM-protected stream' }) });
  assert.deepEqual(await manualDownload(deps, REQUEST, { timeoutMs: 50 }),
    { outcome: 'refused', message: 'DRM-protected stream' });
  assert.deepEqual(names(chrome).filter((n) => n !== 'sendNativeMessage'), []);
});

test('manual: app unreachable, the browser downloads the file itself', async () => {
  const { chrome, deps } = setup({});
  assert.deepEqual(await manualDownload(deps, REQUEST, { timeoutMs: 50 }), { outcome: 'browser', code: 'unreachable' });
  assert.deepEqual(chrome.calls.find((call) => call[0] === 'downloads.download')[1], { url: REQUEST.url });
});

test('manual: time-out also falls back to the browser', async () => {
  const { deps } = setup({ native: () => new Promise(() => {}) });
  assert.deepEqual(await manualDownload(deps, REQUEST, { timeoutMs: 30 }), { outcome: 'browser', code: 'timeout' });
});

test('manual: without the downloads permission the address opens in a tab', async () => {
  const { chrome, deps } = setup({ withDownloads: false });
  assert.deepEqual(await manualDownload(deps, REQUEST, { timeoutMs: 50 }), { outcome: 'tab', code: 'unreachable' });
  assert.deepEqual(chrome.calls.find((call) => call[0] === 'tabs.create')[1], { url: REQUEST.url });
});

test('manual: a failing browser download falls through to a tab, then to an error', async () => {
  const first = setup({ downloadFails: true });
  assert.equal((await manualDownload(first.deps, REQUEST, { timeoutMs: 50 })).outcome, 'tab');
  const second = setup({ downloadFails: true, tabsFail: true });
  assert.deepEqual(await manualDownload(second.deps, REQUEST, { timeoutMs: 50 }), { outcome: 'failed', code: 'unreachable' });
});

test('manual: no tab fallback when it is switched off (several addresses at once)', async () => {
  const { chrome, deps } = setup({ withDownloads: false });
  assert.equal((await manualDownload(deps, REQUEST, { timeoutMs: 50, allowTab: false })).outcome, 'failed');
  assert.equal(names(chrome).includes('tabs.create'), false);
});

test('manual: HLS has no browser fallback', async () => {
  const { chrome, deps } = setup({});
  const result = await manualDownload(deps, { ...REQUEST, url: 'https://example.com/v/master.m3u8', kind: 'hls' }, { timeoutMs: 50 });
  assert.deepEqual(result, { outcome: 'failed', code: 'unreachable' });
  assert.deepEqual(names(chrome), ['sendNativeMessage']);
});

test('manual: a blob: address is not sent anywhere', async () => {
  const { chrome, deps } = setup({ native: () => ({ type: 'ok', id: 1 }) });
  const result = await manualDownload(deps, { ...REQUEST, url: 'blob:https://example.com/uuid' }, { timeoutMs: 50 });
  assert.deepEqual(result, { outcome: 'failed', code: 'unsupported' });
  assert.deepEqual(names(chrome), []);
});
