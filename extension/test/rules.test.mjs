import assert from 'node:assert/strict';
import { test } from 'node:test';
import { decideCapture, itemFileName, itemSize, modifierMatches } from '../src/lib/rules.js';
import { mergeSettings } from '../src/lib/settings.js';

const MIB = 1024 * 1024;
const settings = (capture = {}) => mergeSettings(null, {
  capture: { enabled: true, extensions: ['zip', 'iso', 'mp4'], minSizeKib: 1024, ...capture },
});
const item = (over = {}) => ({
  id: 1,
  url: 'https://files.example.com/get?id=5',
  finalUrl: 'https://cdn.example.net/store/archive.zip',
  filename: 'C:\\Users\\me\\Downloads\\archive.zip',
  referrer: 'https://www.example.com/page',
  totalBytes: 50 * MIB,
  mime: 'application/zip',
  state: 'in_progress',
  incognito: false,
  ...over,
});
const decide = (itemOver, captureOver, extra = {}) => decideCapture({
  item: item(itemOver), settings: settings(captureOver), selfId: 'self', now: 1000, ...extra,
});

test('a matching download is captured', () => {
  assert.deepEqual(decide(), { capture: true, reason: 'match' });
});

test('capture is off by default', () => {
  const result = decideCapture({ item: item(), settings: mergeSettings(null, null) });
  assert.deepEqual(result, { capture: false, reason: 'disabled' });
});

test('type rule: extension from the file name, then from the URL', () => {
  assert.equal(decide({ filename: 'C:\\d\\notes.txt' }).reason, 'type');
  assert.equal(decide({ filename: 'video.MP4' }).capture, true);
  // Chrome: relative suggested name; Firefox: absolute path
  assert.equal(decide({ filename: 'sub/dir/disk.iso' }).capture, true);
  assert.equal(decide({ filename: '/home/me/Downloads/disk.iso' }).capture, true);
  // No name yet: fall back to the final URL, then the original URL
  assert.equal(decide({ filename: '' }).capture, true);
  assert.equal(decide({ filename: '', finalUrl: 'https://cdn.example.net/blob' }).reason, 'type');
  assert.equal(decide({ filename: '', finalUrl: '', url: 'https://x.example/a.iso' }).capture, true);
  // The name wins over the URL
  assert.equal(decide({ filename: 'page.html', finalUrl: 'https://x.example/a.zip' }).reason, 'type');
});

test('type rule: an empty list means every type', () => {
  assert.equal(decide({ filename: 'notes.txt' }, { extensions: [] }).capture, true);
  assert.equal(decide({ filename: '', finalUrl: 'https://x.example/blob' }, { extensions: [] }).capture, true);
});

test('size rule', () => {
  assert.equal(decide({ totalBytes: 1024 * 1024 - 1 }).reason, 'size');
  assert.equal(decide({ totalBytes: 1024 * 1024 }).capture, true);
  assert.equal(decide({ totalBytes: 10 }, { minSizeKib: 0 }).capture, true);
  // Unknown size (-1 or 0) passes the size rule
  assert.equal(decide({ totalBytes: -1 }).capture, true);
  assert.equal(decide({ totalBytes: 0 }).capture, true);
  assert.equal(itemSize({ totalBytes: -1, fileSize: 2048 }), 2048);
  assert.equal(itemSize({ totalBytes: -1 }), null);
});

test('site rules: per-site off switch and only-these-sites', () => {
  assert.equal(decide({}, { excludedSites: ['example.com'] }).reason, 'excluded-site'); // referrer
  assert.equal(decide({}, { excludedSites: ['cdn.example.net'] }).reason, 'excluded-site'); // final URL
  assert.equal(decide({}, { excludedSites: ['files.example.com'] }).reason, 'excluded-site'); // URL
  assert.equal(decide({}, { excludedSites: ['other.test'] }).capture, true);
  assert.equal(decide({}, { onlySites: ['other.test'] }).reason, 'not-listed-site');
  assert.equal(decide({}, { onlySites: ['example.com'] }).capture, true);
  assert.equal(decide({ referrer: '' }, { onlySites: ['www.example.com'] }).reason, 'not-listed-site');
  // Excluded wins over listed
  assert.equal(decide({}, { onlySites: ['example.com'], excludedSites: ['www.example.com'] }).reason, 'excluded-site');
});

test('one-time bypass applies only to a download that would have been captured', () => {
  assert.deepEqual(decide({}, {}, { bypassUntil: 2000 }), { capture: false, reason: 'bypass' });
  assert.equal(decide({}, {}, { bypassUntil: 999 }).capture, true); // expired
  assert.equal(decide({ filename: 'a.txt' }, {}, { bypassUntil: 2000 }).reason, 'type'); // not consumed
});

test('never captured: other schemes, finished or own downloads, private windows', () => {
  assert.equal(decide({ url: 'blob:https://example.com/1', finalUrl: 'blob:https://example.com/1' }).reason, 'scheme');
  assert.equal(decide({ url: 'data:application/zip;base64,AAAA', finalUrl: '' }).reason, 'scheme');
  assert.equal(decide({ state: 'complete' }).reason, 'state');
  assert.equal(decide({ state: 'interrupted' }).reason, 'state');
  assert.equal(decide({ byExtensionId: 'self' }).reason, 'own');
  assert.equal(decide({ byExtensionId: 'someone-else' }).capture, true);
  assert.equal(decide({ incognito: true }).reason, 'private');
});

test('itemFileName', () => {
  assert.equal(itemFileName({ filename: 'C:\\a\\b.zip' }), 'b.zip');
  assert.equal(itemFileName({ filename: '', finalUrl: 'https://x.example/p/c%20d.zip?x=1' }), 'c d.zip');
  assert.equal(itemFileName({ filename: '', url: 'https://x.example/' }), '');
});

test('modifierMatches needs exactly the configured key', () => {
  assert.equal(modifierMatches('alt', { alt: true, ctrl: false, shift: false, meta: false }), true);
  assert.equal(modifierMatches('alt', { alt: true, shift: true }), false);
  assert.equal(modifierMatches('alt', { ctrl: true }), false);
  assert.equal(modifierMatches('none', { alt: true }), false);
  assert.equal(modifierMatches('shift', { shift: true }), true);
  assert.equal(modifierMatches('alt', { alt: 'yes' }), false);
  assert.equal(modifierMatches('alt', null), false);
});
