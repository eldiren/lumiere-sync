import assert from 'node:assert/strict';
import { test } from 'node:test';
import { buildCookieHeader, cookieMatchesUrl, getCookieHeader } from '../src/lib/cookies.js';
import { createFakeChrome, names } from '../test-support/fake-chrome.mjs';

const c = (over) => ({ name: 'n', value: 'v', domain: 'example.com', hostOnly: true, path: '/', secure: false, ...over });
const NOW = 1_000_000;

test('header joins matching cookies, longest path first, stable otherwise', () => {
  const cookies = [
    c({ name: 'a', value: '1' }),
    c({ name: 'b', value: '2', path: '/files' }),
    c({ name: 'c', value: '3' }),
  ];
  assert.equal(buildCookieHeader(cookies, 'https://example.com/files/x.zip', NOW), 'b=2; a=1; c=3');
});

test('domain rules: host-only versus domain cookies', () => {
  const url = 'https://dl.example.com/x';
  assert.equal(cookieMatchesUrl(c({ domain: 'example.com', hostOnly: true }), url, NOW), false);
  assert.equal(cookieMatchesUrl(c({ domain: '.example.com', hostOnly: false }), url, NOW), true);
  assert.equal(cookieMatchesUrl(c({ domain: 'dl.example.com', hostOnly: true }), url, NOW), true);
  assert.equal(cookieMatchesUrl(c({ domain: '.other.test', hostOnly: false }), url, NOW), false);
  assert.equal(cookieMatchesUrl(c({ domain: '.ample.com', hostOnly: false }), 'https://example.com/', NOW), false);
});

test('path rules follow RFC 6265', () => {
  const at = (path, url) => cookieMatchesUrl(c({ path }), url, NOW);
  assert.equal(at('/files', 'https://example.com/files'), true);
  assert.equal(at('/files', 'https://example.com/files/a.zip'), true);
  assert.equal(at('/files/', 'https://example.com/files/a.zip'), true);
  assert.equal(at('/files', 'https://example.com/filesystem'), false);
  assert.equal(at('/other', 'https://example.com/files'), false);
});

test('secure cookies only over https; expired cookies never', () => {
  assert.equal(cookieMatchesUrl(c({ secure: true }), 'http://example.com/', NOW), false);
  assert.equal(cookieMatchesUrl(c({ secure: true }), 'https://example.com/', NOW), true);
  assert.equal(cookieMatchesUrl(c({ expirationDate: NOW - 1 }), 'https://example.com/', NOW), false);
  assert.equal(cookieMatchesUrl(c({ expirationDate: NOW + 60 }), 'https://example.com/', NOW), true);
});

test('odd input: nameless cookies, unsafe characters, non-http URLs, no cookies', () => {
  assert.equal(buildCookieHeader([c({ name: '', value: 'bare' })], 'https://example.com/', NOW), 'bare');
  assert.equal(buildCookieHeader([c({ value: 'a\r\nX-Evil: 1' }), c({ name: 'ok', value: '1' })], 'https://example.com/', NOW), 'ok=1');
  assert.equal(buildCookieHeader([c()], 'ftp://example.com/', NOW), '');
  assert.equal(buildCookieHeader([], 'https://example.com/', NOW), '');
  assert.equal(buildCookieHeader(undefined, 'https://example.com/', NOW), '');
});

test('getCookieHeader asks only for the download URL and only with permission', async () => {
  const jar = [c({ name: 'sid', value: 'abc' }), c({ name: 'other', value: 'x', domain: 'other.test' })];
  const url = 'https://example.com/a.zip';

  const denied = createFakeChrome({ cookies: jar });
  assert.equal(await getCookieHeader(denied, url), '');
  assert.equal(names(denied).includes('cookies.getAll'), false);

  const wrongSite = createFakeChrome({ cookies: jar, permissions: ['cookies'], origins: ['*://other.test/*'] });
  assert.equal(await getCookieHeader(wrongSite, url), '');
  assert.equal(names(wrongSite).includes('cookies.getAll'), false);

  const allowed = createFakeChrome({ cookies: jar, permissions: ['cookies'], origins: ['*://example.com/*'] });
  assert.equal(await getCookieHeader(allowed, url, { storeId: '1' }), 'sid=abc');
  assert.deepEqual(allowed.calls.find((call) => call[0] === 'cookies.getAll')[1], { url, storeId: '1' });

  // Switched off in the settings
  assert.equal(await getCookieHeader(allowed, url, { enabled: false }), '');
});

test('getCookieHeader never throws', async () => {
  const chrome = createFakeChrome({ permissions: ['cookies'], origins: ['*://*/*'] });
  chrome.cookies.getAll = async () => { throw new Error('boom'); };
  assert.equal(await getCookieHeader(chrome, 'https://example.com/'), '');
  delete chrome.cookies;
  assert.equal(await getCookieHeader(chrome, 'https://example.com/'), '');
});
