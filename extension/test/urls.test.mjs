import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  extensionOf, extractUrls, fileNameFromUrl, hostInList, hostOf, isHlsUrl, mergeUrls,
  normalizeHttpUrl, normalizeSite, originPattern, siteMatches,
} from '../src/lib/urls.js';

test('extractUrls finds http and https URLs in a selection', () => {
  const text = 'Get it from https://example.com/a.zip or http://files.example.org/b.iso?x=1&y=2 today';
  assert.deepEqual(extractUrls(text), [
    'https://example.com/a.zip',
    'http://files.example.org/b.iso?x=1&y=2',
  ]);
});

test('extractUrls strips trailing punctuation and brackets', () => {
  assert.deepEqual(extractUrls('See https://example.com/file.zip.'), ['https://example.com/file.zip']);
  assert.deepEqual(extractUrls('(https://example.com/file.zip)'), ['https://example.com/file.zip']);
  assert.deepEqual(extractUrls('"https://example.com/a.zip", <https://example.com/b.zip>;'), [
    'https://example.com/a.zip', 'https://example.com/b.zip',
  ]);
  assert.deepEqual(extractUrls('Link: https://example.com/x!?'), ['https://example.com/x']);
});

test('extractUrls keeps balanced parentheses that belong to the URL', () => {
  assert.deepEqual(
    extractUrls('(see https://en.wikipedia.org/wiki/Light_(disambiguation))'),
    ['https://en.wikipedia.org/wiki/Light_(disambiguation)'],
  );
});

test('extractUrls accepts bare www hosts as https and removes duplicates', () => {
  assert.deepEqual(extractUrls('www.example.com/a.zip and https://www.example.com/a.zip'), [
    'https://www.example.com/a.zip',
  ]);
  assert.deepEqual(extractUrls('www. is not a host, nor is www.x'), []);
});

test('extractUrls ignores other schemes and plain words', () => {
  assert.deepEqual(extractUrls('ftp://example.com/a javascript:alert(1) file:///c:/x mailto:a@b.c'), []);
  assert.deepEqual(extractUrls(''), []);
  assert.deepEqual(extractUrls(null), []);
  assert.deepEqual(extractUrls('no links here'), []);
});

test('extractUrls handles several lines and caps the result', () => {
  assert.deepEqual(extractUrls('https://a.example/1\nhttps://a.example/2\r\n\thttps://a.example/3'), [
    'https://a.example/1', 'https://a.example/2', 'https://a.example/3',
  ]);
  const many = Array.from({ length: 300 }, (_, i) => `https://a.example/${i}`).join(' ');
  assert.equal(extractUrls(many).length, 100);
});

test('mergeUrls combines text URLs and link URLs without duplicates or bad schemes', () => {
  assert.deepEqual(
    mergeUrls(['https://a.example/1'], ['https://a.example/1', 'javascript:void(0)', 'https://a.example/2', '']),
    ['https://a.example/1', 'https://a.example/2'],
  );
  assert.deepEqual(mergeUrls(undefined, [undefined, 'blob:https://a.example/uuid']), []);
});

test('normalizeHttpUrl accepts only http(s)', () => {
  assert.equal(normalizeHttpUrl(' https://Example.com '), 'https://example.com/');
  for (const bad of ['blob:https://x/1', 'data:text/plain,hi', 'file:///etc/passwd', 'about:blank', '', null, 5]) {
    assert.equal(normalizeHttpUrl(bad), null);
  }
});

test('file names and extensions', () => {
  assert.equal(fileNameFromUrl('https://example.com/dir/My%20File.ZIP?token=1#x'), 'My File.ZIP');
  assert.equal(fileNameFromUrl('https://example.com/'), '');
  assert.equal(extensionOf('My File.ZIP'), 'zip');
  assert.equal(extensionOf('C:\\Users\\me\\Downloads\\a.tar.gz'), 'gz');
  assert.equal(extensionOf('/home/me/.bashrc'), '');
  assert.equal(extensionOf('noext'), '');
  assert.equal(extensionOf('trailing.'), '');
});

test('site matching includes subdomains but not look-alikes', () => {
  assert.equal(siteMatches('example.com', 'example.com'), true);
  assert.equal(siteMatches('dl.example.com', 'example.com'), true);
  assert.equal(siteMatches('dl.example.com', '*.Example.com'), true);
  assert.equal(siteMatches('dl.example.com', 'https://example.com/path'), true);
  assert.equal(siteMatches('badexample.com', 'example.com'), false);
  assert.equal(siteMatches('example.com.evil.test', 'example.com'), false);
  assert.equal(siteMatches('example.com', ''), false);
  assert.equal(hostInList('a.example.com', ['other.test', 'example.com']), true);
  assert.equal(hostInList('a.example.com', []), false);
  assert.equal(normalizeSite('  HTTPS://Sub.Example.com:8443/x '), 'sub.example.com');
  assert.equal(normalizeSite('not a host'), '');
});

test('hostOf, originPattern, isHlsUrl', () => {
  assert.equal(hostOf('https://CDN.example.com/x'), 'cdn.example.com');
  assert.equal(hostOf('nonsense'), '');
  assert.equal(originPattern('example.com'), '*://example.com/*');
  assert.equal(isHlsUrl('https://example.com/live/master.M3U8?sig=1'), true);
  assert.equal(isHlsUrl('https://example.com/video.mp4?x=.m3u8'), false);
});
