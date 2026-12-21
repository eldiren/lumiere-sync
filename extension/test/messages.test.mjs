import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  HOST_NAME, PROTOCOL_VERSION, buildConfigRequest, buildDownloadMessage, buildPing, cleanFileName,
  parseConfigResponse, parseDownloadResponse, parsePong,
} from '../src/lib/messages.js';
import { mergeSettings, patchUser, sanitizeAppConfig } from '../src/lib/settings.js';

test('host name and protocol version', () => {
  assert.equal(HOST_NAME, 'com.lumiere_sync.host');
  assert.equal(PROTOCOL_VERSION, 1);
  assert.deepEqual(buildPing(), { type: 'ping' });
  assert.deepEqual(buildConfigRequest(), { type: 'config' });
});

test('download message carries exactly the documented fields', () => {
  const message = buildDownloadMessage({
    url: 'https://cdn.example.net/a.zip',
    filename: 'C:\\Users\\me\\Downloads\\a.zip',
    referrer: 'https://www.example.com/page',
    userAgent: 'UA/1.0',
    pageUrl: 'https://www.example.com/page',
    cookies: 'sid=abc; theme=dark',
    kind: 'file',
    size: 1234.9,
    mime: 'Application/ZIP; charset=binary',
    storeId: 'internal-only',
  });
  assert.deepEqual(message, {
    type: 'download',
    url: 'https://cdn.example.net/a.zip',
    filename: 'a.zip',
    referrer: 'https://www.example.com/page',
    userAgent: 'UA/1.0',
    pageUrl: 'https://www.example.com/page',
    cookies: 'sid=abc; theme=dark',
    kind: 'file',
    size: 1234,
    mime: 'application/zip',
  });
  // Serialisable as it stands
  assert.deepEqual(JSON.parse(JSON.stringify(message)), message);
});

test('missing values become null, an empty string or the default kind', () => {
  const message = buildDownloadMessage({ url: 'http://example.com/x' });
  assert.deepEqual(message, {
    type: 'download', url: 'http://example.com/x', filename: null, referrer: null, userAgent: '',
    pageUrl: null, cookies: '', kind: 'file', size: null, mime: null,
  });
  assert.equal(buildDownloadMessage({ url: 'http://e.test/x', size: -1 }).size, null);
  assert.equal(buildDownloadMessage({ url: 'http://e.test/x', size: 0 }).size, null);
  assert.equal(buildDownloadMessage({ url: 'http://e.test/x', kind: 'weird' }).kind, 'file');
  assert.equal(buildDownloadMessage({ url: 'http://e.test/x.m3u8', kind: 'hls' }).kind, 'hls');
  assert.equal(buildDownloadMessage({ url: 'http://e.test/x', referrer: 'about:blank' }).referrer, null);
  assert.equal(buildDownloadMessage({ url: 'http://e.test/x', mime: 'not a mime' }).mime, null);
});

test('only http(s) URLs can be sent', () => {
  for (const url of ['blob:https://example.com/1', 'data:,x', 'file:///c:/x', 'javascript:1', '', undefined]) {
    assert.throws(() => buildDownloadMessage({ url }), /http/);
  }
});

test('optional headers: pairs only, no header injection, no duplicates of dedicated fields', () => {
  const message = buildDownloadMessage({
    url: 'https://example.com/x',
    headers: [
      ['Accept', '*/*'], ['X-Token', 'abc'], ['Cookie', 'no'], ['Referer', 'no'], ['User-Agent', 'no'],
      ['Bad Name', 'x'], ['X-Inject', 'a\r\nb'], ['only-one'], 'text', [1, 2],
    ],
  });
  assert.deepEqual(message.headers, [['Accept', '*/*'], ['X-Token', 'abc']]);
  assert.equal('headers' in buildDownloadMessage({ url: 'https://example.com/x', headers: [] }), false);
});

test('suggested file name is a bare name', () => {
  assert.equal(cleanFileName('../../etc/passwd'), 'passwd');
  assert.equal(cleanFileName('a\u0000b.zip'), 'ab.zip');
  assert.equal(cleanFileName('..'), null);
  assert.equal(cleanFileName(''), null);
  assert.equal(cleanFileName(undefined), null);
  assert.equal(cleanFileName('x'.repeat(400)).length, 255);
});

test('pong', () => {
  assert.deepEqual(parsePong({ type: 'pong', version: '1.0.0', protocol: 1 }),
    { ok: true, version: '1.0.0', protocol: 1, compatible: true });
  assert.equal(parsePong({ type: 'pong', version: '2.0.0', protocol: 2 }).compatible, false);
  for (const bad of [null, 'pong', [], { type: 'ok' }, { type: 'pong' }, { type: 'pong', version: 1, protocol: 1 }]) {
    assert.deepEqual(parsePong(bad), { ok: false });
  }
});

test('download answers', () => {
  assert.deepEqual(parseDownloadResponse({ type: 'ok', id: 42 }), { status: 'accepted', id: 42 });
  assert.deepEqual(parseDownloadResponse({ type: 'ok', id: 'job-7' }), { status: 'accepted', id: 'job-7' });
  assert.deepEqual(parseDownloadResponse({ type: 'error', message: 'DRM' }), { status: 'refused', message: 'DRM' });
  assert.deepEqual(parseDownloadResponse({ type: 'error' }), { status: 'refused', message: '' });
  // Anything else is not an acceptance
  for (const bad of [undefined, null, '', 'ok', [], {}, { type: 'ok' }, { type: 'ok', id: null }, { type: 'pong' }, { ok: true }]) {
    assert.deepEqual(parseDownloadResponse(bad), { status: 'invalid' });
  }
});

test('config answer feeds the defaults; the user settings stay on top', () => {
  const response = {
    type: 'config',
    capture: { enabled: true, extensions: ['.ZIP', 'iso', 7, 'bad ext!'], minSizeKib: 2048, excludedSites: ['https://Bank.example/login'] },
  };
  const app = sanitizeAppConfig(parseConfigResponse(response));
  assert.deepEqual(app, {
    capture: { enabled: true, extensions: ['zip', 'iso'], minSizeKib: 2048, excludedSites: ['bank.example'] },
  });
  assert.equal(mergeSettings(app, null).capture.minSizeKib, 2048);
  const merged = mergeSettings(app, { capture: { minSizeKib: 10 } });
  assert.equal(merged.capture.minSizeKib, 10);
  assert.deepEqual(merged.capture.extensions, ['zip', 'iso']);
  assert.equal(parseConfigResponse({ type: 'config' }), null);
  assert.equal(parseConfigResponse({ type: 'pong', capture: {} }), null);
  assert.deepEqual(sanitizeAppConfig({ capture: { enabled: 'yes', minSizeKib: -5 } }), {});
});

test('built-in defaults: capture off, Alt bypass; patchUser keeps other keys', () => {
  const defaults = mergeSettings(undefined, undefined);
  assert.equal(defaults.capture.enabled, false);
  assert.equal(defaults.bypassModifier, 'alt');
  assert.deepEqual(defaults.detectSites, []);
  let user = patchUser({}, { capture: { enabled: true } });
  user = patchUser(user, { capture: { excludedSites: ['Example.com', 'example.com'] } });
  user = patchUser(user, { bypassModifier: 'bogus', detectSites: ['video.example'] });
  assert.deepEqual(user, {
    capture: { enabled: true, excludedSites: ['example.com'] },
    detectSites: ['video.example'],
  });
});
