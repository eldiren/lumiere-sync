import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  MAX_PER_TAB, MediaStore, classifyResponse, detectionEnabled, headerValue, responseSize,
} from '../src/lib/media.js';

const h = (object) => Object.entries(object).map(([name, value]) => ({ name, value }));
const response = (url, headers = {}, over = {}) => ({
  url, method: 'GET', statusCode: 200, type: 'media', tabId: 1, responseHeaders: h(headers), ...over,
});

test('HLS playlists by extension or by content type', () => {
  const byExt = classifyResponse(response('https://cdn.example.net/live/master.m3u8?token=1', { 'Content-Type': 'text/plain' }));
  assert.equal(byExt.kind, 'hls');
  assert.equal(byExt.filename, 'master.m3u8');
  assert.equal(byExt.size, null);
  for (const type of ['application/vnd.apple.mpegurl', 'application/x-mpegURL', 'audio/mpegurl; charset=utf-8']) {
    const found = classifyResponse(response('https://cdn.example.net/playlist?id=3', { 'content-type': type }));
    assert.equal(found.kind, 'hls', type);
  }
});

test('direct media files by content type', () => {
  const video = classifyResponse(response('https://cdn.example.net/v/clip.mp4', {
    'Content-Type': 'video/mp4', 'Content-Length': '5000000',
  }));
  assert.deepEqual(video, {
    kind: 'file', media: 'video', url: 'https://cdn.example.net/v/clip.mp4', mime: 'video/mp4',
    size: 5000000, filename: 'clip.mp4',
  });
  const audio = classifyResponse(response('https://cdn.example.net/get?id=9', {
    'Content-Type': 'audio/mpeg', 'Content-Length': '4000000', 'Content-Disposition': 'attachment; filename="My Song.mp3"',
  }));
  assert.equal(audio.media, 'audio');
  assert.equal(audio.filename, 'My Song.mp3');
});

test('a range answer reports the size of the whole file', () => {
  const found = classifyResponse(response('https://cdn.example.net/clip.webm', {
    'Content-Type': 'video/webm', 'Content-Length': '1000', 'Content-Range': 'bytes 0-999/7340032',
  }, { statusCode: 206 }));
  assert.equal(found.size, 7340032);
  assert.equal(responseSize(h({ 'Content-Length': '1000' }), 206), null);
  assert.equal(responseSize(h({ 'Content-Range': 'bytes 0-999/*', 'Content-Length': '1000' }), 206), null);
  assert.equal(responseSize(h({ 'Content-Length': 'abc' }), 200), null);
});

test('generic content type counts only with a media extension', () => {
  const octet = { 'Content-Type': 'application/octet-stream', 'Content-Length': '9000000' };
  assert.equal(classifyResponse(response('https://cdn.example.net/a.mkv', octet)).kind, 'file');
  assert.equal(classifyResponse(response('https://cdn.example.net/a.flac', octet)).media, 'audio');
  assert.equal(classifyResponse(response('https://cdn.example.net/a.zip', octet)), null);
  assert.equal(classifyResponse(response('https://cdn.example.net/a.mp4', {})).kind, 'file');
  // An HTML page with a media-looking name is not media
  assert.equal(classifyResponse(response('https://example.com/watch.mp4', { 'Content-Type': 'text/html' })), null);
});

test('stream segments, manifests of other formats and tiny files are ignored', () => {
  const big = { 'Content-Length': '2000000' };
  assert.equal(classifyResponse(response('https://cdn.example.net/seg-001.ts', { 'Content-Type': 'video/mp2t', ...big })), null);
  assert.equal(classifyResponse(response('https://cdn.example.net/seg-001.ts', { 'Content-Type': 'application/octet-stream', ...big })), null);
  assert.equal(classifyResponse(response('https://cdn.example.net/chunk.m4s', { 'Content-Type': 'video/mp4', ...big })), null);
  assert.equal(classifyResponse(response('https://cdn.example.net/manifest.mpd', { 'Content-Type': 'application/dash+xml' })), null);
  assert.equal(classifyResponse(response('https://cdn.example.net/enc.key', { 'Content-Type': 'application/octet-stream' })), null);
  assert.equal(classifyResponse(response('https://cdn.example.net/click.mp3', { 'Content-Type': 'audio/mpeg', 'Content-Length': '2000' })), null);
  // Unknown size is kept
  assert.equal(classifyResponse(response('https://cdn.example.net/stream.mp3', { 'Content-Type': 'audio/mpeg' })).size, null);
});

test('only successful GET answers over http(s)', () => {
  const headers = { 'Content-Type': 'video/mp4', 'Content-Length': '5000000' };
  assert.equal(classifyResponse(response('https://e.test/a.mp4', headers, { method: 'POST' })), null);
  assert.equal(classifyResponse(response('https://e.test/a.mp4', headers, { method: 'HEAD' })), null);
  for (const statusCode of [204, 301, 304, 403, 404, 416, 500]) {
    assert.equal(classifyResponse(response('https://e.test/a.mp4', headers, { statusCode })), null);
  }
  assert.equal(classifyResponse(response('blob:https://e.test/uuid', headers)), null);
  assert.equal(classifyResponse(response('data:video/mp4;base64,AAAA', headers)), null);
  assert.equal(classifyResponse(null), null);
  assert.equal(classifyResponse({ url: 'https://e.test/a.mp4', statusCode: 200 }).kind, 'file');
});

test('ordinary page resources are not media', () => {
  for (const [url, type] of [
    ['https://e.test/app.js', 'text/javascript'], ['https://e.test/api/items', 'application/json'],
    ['https://e.test/logo.png', 'image/png'], ['https://e.test/style.css', 'text/css'],
    ['https://e.test/font.woff2', 'font/woff2'], ['https://e.test/subs.vtt', 'text/vtt'],
  ]) {
    assert.equal(classifyResponse(response(url, { 'Content-Type': type, 'Content-Length': '900000' })), null, url);
  }
});

test('headerValue is case-insensitive and tolerant', () => {
  assert.equal(headerValue(h({ 'CONTENT-TYPE': 'video/mp4' }), 'content-type'), 'video/mp4');
  assert.equal(headerValue(undefined, 'content-type'), '');
  assert.equal(headerValue([{ name: 'X', binaryValue: [1] }, null], 'x'), '');
});

test('file name from Content-Disposition, RFC 5987 form first', () => {
  const found = classifyResponse(response('https://e.test/dl', {
    'Content-Type': 'video/mp4',
    'Content-Disposition': "attachment; filename=\"fallback.mp4\"; filename*=UTF-8''caf%C3%A9.mp4",
  }));
  assert.equal(found.filename, 'caf\u00e9.mp4');
});

test('detection is limited to sites the user enabled', () => {
  const settings = { detectSites: ['video.example'] };
  assert.equal(detectionEnabled('video.example', settings), true);
  assert.equal(detectionEnabled('www.video.example', settings), true);
  assert.equal(detectionEnabled('other.test', settings), false);
  assert.equal(detectionEnabled('', settings), false);
  assert.equal(detectionEnabled('video.example', { detectSites: [] }), false);
  assert.equal(detectionEnabled('video.example', null), false);
});

test('MediaStore: per tab, no duplicates, capped, cleared on navigation', () => {
  const store = new MediaStore();
  store.navigate(1, 'video.example', 'https://video.example/watch');
  assert.equal(store.add(1, { url: 'https://cdn/a.mp4' }), true);
  assert.equal(store.add(1, { url: 'https://cdn/a.mp4' }), false);
  assert.equal(store.add(2, { url: 'https://cdn/b.mp4' }), true);
  assert.deepEqual(store.list(1), [{ url: 'https://cdn/a.mp4' }]);
  assert.equal(store.siteOf(1), 'video.example');
  assert.equal(store.pageOf(1), 'https://video.example/watch');
  assert.deepEqual(store.list(3), []);

  // Survives a round trip through session storage
  const copy = new MediaStore(JSON.parse(JSON.stringify(store)));
  assert.deepEqual(copy.list(1), store.list(1));
  assert.equal(copy.siteOf(1), 'video.example');

  store.navigate(1, 'other.test', 'https://other.test/');
  assert.deepEqual(store.list(1), []);
  assert.equal(store.siteOf(1), 'other.test');

  for (let i = 0; i < MAX_PER_TAB + 10; i += 1) store.add(5, { url: `https://cdn/${i}.mp4` });
  assert.equal(store.list(5).length, MAX_PER_TAB);

  store.remove(2);
  assert.deepEqual(store.list(2), []);
  assert.equal(store.siteOf(2), '');
});
