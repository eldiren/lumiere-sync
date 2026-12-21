import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { inflateRawSync } from 'node:zlib';
import { iconProblems } from '../scripts/make-icons.mjs';
import {
  BROWSERS, FIREFOX_ID, OPTIONAL_PERMISSIONS, REQUIRED_PERMISSIONS, buildManifest, cargoVersion,
  extensionIdFromKey, manifestVersion, validateManifest,
} from '../scripts/manifest.mjs';
import { crc32 } from '../scripts/png.mjs';
import { createZip } from '../scripts/zip.mjs';
import * as runtime from '../src/lib/permissions.js';
import { HOST_NAME } from '../src/lib/messages.js';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const base = JSON.parse(readFileSync(join(root, 'src', 'manifest.json'), 'utf8'));
const ids = JSON.parse(readFileSync(join(root, 'ids.json'), 'utf8'));

function sourceFiles(dir) {
  const out = [];
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) out.push(...sourceFiles(full));
    else out.push(full);
  }
  return out;
}

for (const browser of BROWSERS) {
  test(`${browser}: generated manifest is valid`, () => {
    const manifest = buildManifest(base, browser, '1.2.3');
    assert.deepEqual(validateManifest(manifest, browser), []);
    assert.equal(manifest.manifest_version, 3);
    assert.equal(manifest.version, '1.2.3');
    for (const key of ['name', 'description', 'default_locale', 'icons', 'action', 'options_ui', 'background']) {
      assert.ok(manifest[key], `${key} is present`);
    }
  });

  test(`${browser}: only the required permissions are required`, () => {
    const manifest = buildManifest(base, browser, '1.2.3');
    assert.deepEqual([...manifest.permissions].sort(), [...REQUIRED_PERMISSIONS].sort());
    assert.deepEqual([...manifest.optional_permissions].sort(), [...OPTIONAL_PERMISSIONS].sort());
    for (const permission of ['downloads', 'cookies', 'webRequest', 'scripting', 'tabs', 'history', 'webNavigation']) {
      assert.equal(manifest.permissions.includes(permission), false, `${permission} must not be required`);
    }
    for (const permission of ['nativeMessaging', 'contextMenus', 'storage']) {
      assert.equal(manifest.permissions.includes(permission), true);
      assert.equal(manifest.optional_permissions.includes(permission), false);
    }
    // No site access at install time, in any form
    assert.equal(manifest.host_permissions, undefined);
    assert.equal(manifest.content_scripts, undefined);
    assert.equal(manifest.permissions.some((p) => /[*:/<]/.test(p)), false);
    assert.deepEqual(manifest.optional_host_permissions, ['*://*/*']);
  });
}

test('chrome and edge: service worker, public key, stable ID', () => {
  for (const browser of ['chrome', 'edge']) {
    const manifest = buildManifest(base, browser, '1.2.3');
    assert.deepEqual(manifest.background, { service_worker: 'background.js', type: 'module' });
    assert.equal(manifest.browser_specific_settings, undefined);
    assert.deepEqual(ids[browser], [extensionIdFromKey(manifest.key)]);
    assert.match(ids[browser][0], /^[a-p]{32}$/);
  }
});

test('the manifest key is a 2048-bit RSA PUBLIC key, not the private one', () => {
  const der = Buffer.from(base.key, 'base64');
  assert.equal(der.length, 294); // SubjectPublicKeyInfo of RSA 2048
  assert.equal(der.subarray(0, 4).toString('hex'), '30820122');
  // rsaEncryption OID 1.2.840.113549.1.1.1
  assert.ok(der.includes(Buffer.from('2a864886f70d010101', 'hex')));
  for (const file of sourceFiles(root).filter((f) => !f.includes('dist'))) {
    if (!/\.(json|js|mjs|md|html|txt|pem|key)$/.test(file)) continue;
    assert.equal(/-----BEGIN [A-Z ]*PRIVATE KEY-----/.test(readFileSync(file, 'utf8')), false, `${file} contains a private key`);
  }
});

test('store builds leave the key out', () => {
  const manifest = buildManifest(base, 'chrome', '1.2.3', { includeKey: false });
  assert.equal(manifest.key, undefined);
  assert.deepEqual(validateManifest(manifest, 'chrome', { expectKey: false }), []);
  assert.notDeepEqual(validateManifest(manifest, 'chrome', { expectKey: true }), []);
});

test('firefox: event page, gecko ID, no Chromium-only keys', () => {
  const manifest = buildManifest(base, 'firefox', '1.2.3');
  assert.deepEqual(manifest.background, { scripts: ['background.js'], type: 'module' });
  assert.equal(manifest.background.service_worker, undefined);
  assert.equal(manifest.browser_specific_settings.gecko.id, FIREFOX_ID);
  assert.equal(FIREFOX_ID, 'lumiere-sync@lumiere-sync.app');
  assert.deepEqual(ids.firefox, [FIREFOX_ID]);
  assert.deepEqual(manifest.browser_specific_settings.gecko.data_collection_permissions, { required: ['none'] });
  assert.equal(manifest.key, undefined);
  assert.equal(manifest.minimum_chrome_version, undefined);
  assert.equal(manifest.version_name, undefined);
});

test('building one browser does not change the source manifest', () => {
  const before = JSON.stringify(base);
  buildManifest(base, 'firefox', '1.2.3');
  assert.equal(JSON.stringify(base), before);
});

test('the validator catches the mistakes that matter', () => {
  const broken = (change, browser = 'chrome') => {
    const manifest = buildManifest(base, browser, '1.2.3');
    change(manifest);
    return validateManifest(manifest, browser).join('\n');
  };
  assert.match(broken((m) => m.permissions.push('downloads')), /permissions must be exactly|both required and optional/);
  assert.match(broken((m) => { m.permissions.push('<all_urls>'); }), /host patterns|exactly/);
  assert.match(broken((m) => { m.host_permissions = ['*://*/*']; }), /host_permissions must be empty/);
  assert.match(broken((m) => { m.content_scripts = [{ matches: ['<all_urls>'], js: ['x.js'] }]; }), /content_scripts/);
  assert.match(broken((m) => { m.manifest_version = 2; }), /manifest_version/);
  assert.match(broken((m) => { m.version = '1.2.3-beta'; }), /version/);
  assert.match(broken((m) => { delete m.key; }), /key/);
  assert.match(broken((m) => { m.background = { scripts: ['background.js'] }; }), /service_worker/);
  assert.match(broken((m) => { m.background.service_worker = 'background.js'; }, 'firefox'), /service_worker is not supported/);
  assert.match(broken((m) => { m.browser_specific_settings.gecko.id = 'other@example.org'; }, 'firefox'), /gecko\.id/);
  assert.match(broken((m) => { m.content_security_policy = { extension_pages: "script-src 'self' https://cdn.example.com" }; }), /CSP/);
  const missing = validateManifest(buildManifest(base, 'chrome', '1.2.3'), 'chrome', { files: new Set(['background.js']) });
  assert.ok(missing.some((p) => p.includes('popup/popup.html')));
});

test('version comes from [workspace.package] in Cargo.toml', () => {
  const toml = '[workspace]\nmembers = ["a"]\n\n[workspace.package]\nversion = "2.5.1"\nedition = "2024"\n\n[workspace.dependencies]\nfoo = { version = "9.9.9" }\n';
  assert.equal(cargoVersion(toml), '2.5.1');
  assert.equal(cargoVersion('[package]\nversion = "0.0.1"\n[workspace.package]\r\nversion = "3.0.0"\r\n'), '3.0.0');
  assert.throws(() => cargoVersion('[package]\nversion = "1.0.0"\n'), /workspace\.package/);
  // The real file
  const real = cargoVersion(readFileSync(join(root, '..', 'Cargo.toml'), 'utf8'));
  assert.match(real, /^\d+\.\d+\.\d+/);
});

test('pre-release versions map to a numeric version plus version_name', () => {
  assert.deepEqual(manifestVersion('1.0.0'), { version: '1.0.0', versionName: null });
  assert.deepEqual(manifestVersion('1.0.0-beta.2'), { version: '1.0.0', versionName: '1.0.0-beta.2' });
  assert.throws(() => manifestVersion('1.0'), /semantic/);
  assert.throws(() => manifestVersion('70000.0.0'), /too large/);
  assert.equal(buildManifest(base, 'chrome', '1.0.0-rc.1').version_name, '1.0.0-rc.1');
  assert.equal(buildManifest(base, 'chrome', '1.0.0').version_name, undefined);
  assert.equal(buildManifest(base, 'firefox', '1.0.0-rc.1').version, '1.0.0');
});

test('extension ID derivation matches the documented algorithm', () => {
  // SHA-256 of the key bytes, first 16 bytes, hex digits mapped to a-p.
  const id = extensionIdFromKey(Buffer.from('test').toString('base64'));
  // sha256("test") = 9f86d081884c7d659a2feaa0c55ad015...
  assert.equal(id, 'jpignaibiiemhngfjkcpokkamffknabf');
});

test('permission lists in the code match the manifest', () => {
  assert.deepEqual(runtime.REQUIRED_PERMISSIONS, REQUIRED_PERMISSIONS);
  assert.deepEqual(runtime.OPTIONAL_PERMISSIONS, OPTIONAL_PERMISSIONS);
  assert.deepEqual(base.optional_host_permissions, [runtime.ALL_SITES]);
  const used = new Set(Object.values(runtime.FEATURES).flatMap((feature) => feature.permissions));
  assert.deepEqual([...used].sort(), [...OPTIONAL_PERMISSIONS].sort());
  assert.deepEqual(runtime.permissionsFor(['capture']), { permissions: ['downloads'] });
  assert.deepEqual(runtime.permissionsFor(['cookies', 'bypassKey'], 'example.com'),
    { permissions: ['cookies', 'scripting'], origins: ['*://example.com/*'] });
  assert.deepEqual(runtime.permissionsFor(['detect'], '*'), { permissions: ['webRequest'], origins: ['*://*/*'] });
  assert.throws(() => runtime.permissionsFor(['nope']));
  assert.equal(HOST_NAME, 'com.lumiere_sync.host');
});

test('every message key used in the source exists, and none is unused', () => {
  const messages = JSON.parse(readFileSync(join(root, 'src', '_locales', 'en', 'messages.json'), 'utf8'));
  const used = new Set();
  for (const file of sourceFiles(join(root, 'src'))) {
    if (!/\.(js|html|json)$/.test(file) || file.endsWith('messages.json')) continue;
    const text = readFileSync(file, 'utf8');
    for (const m of text.matchAll(/data-i18n="(\w+)"/g)) used.add(m[1]);
    for (const m of (file.endsWith('.html') ? text : '').matchAll(/data-i18n-attr="([^"]+)"/g)) {
      for (const pair of m[1].split(';')) used.add(pair.split(':')[1].trim());
    }
    for (const m of text.matchAll(/\bt\(\s*'(\w+)'/g)) used.add(m[1]);
    for (const m of text.matchAll(/__MSG_(\w+)__/g)) used.add(m[1]);
  }
  // Keys chosen at run time in options.js (siteList labels)
  for (const key of ['removeAccessFor', 'removeDetectFor']) used.add(key);
  for (const key of used) assert.ok(messages[key], `message "${key}" is missing`);
  for (const key of Object.keys(messages)) assert.ok(used.has(key), `message "${key}" is unused`);
  for (const [key, entry] of Object.entries(messages)) {
    assert.equal(typeof entry.message, 'string', key);
    assert.ok(entry.message.length > 0, key);
  }
  assert.ok(messages.extDescription.message.length <= 132, 'store description limit');
  assert.equal(messages.menuLink.message, 'Download with Lumiere Sync');
});

test('pages load no remote resources and no inline script', () => {
  for (const file of sourceFiles(join(root, 'src')).filter((f) => f.endsWith('.html'))) {
    const html = readFileSync(file, 'utf8');
    assert.equal(/(src|href)\s*=\s*["'](https?:)?\/\//i.test(html), false, `${file} loads a remote resource`);
    assert.equal(/<script(?![^>]*\bsrc=)[^>]*>/i.test(html), false, `${file} has an inline script`);
    assert.equal(/\son\w+\s*=/i.test(html), false, `${file} has an inline event handler`);
    assert.match(html, /color-scheme/);
  }
  for (const file of sourceFiles(join(root, 'src')).filter((f) => f.endsWith('.js'))) {
    const code = readFileSync(file, 'utf8');
    assert.equal(/\bfetch\s*\(|XMLHttpRequest|new\s+WebSocket|sendBeacon|\beval\s*\(|new\s+Function\b/.test(code), false,
      `${file} must not open network connections or evaluate code`);
  }
});

test('icons: every PNG is there, of its size and with transparency', () => {
  assert.deepEqual(iconProblems(), []);
});

test('zip writer: readable archive, deterministic, safe names', () => {
  const entries = [
    { name: 'manifest.json', data: Buffer.from('{"a":1}') },
    { name: 'lib/text.js', data: Buffer.from('x'.repeat(5000)) },
  ];
  const zip = createZip(entries);
  assert.ok(zip.equals(createZip([...entries].reverse())), 'order of input does not matter');

  // Read it back through the central directory.
  const end = zip.length - 22;
  assert.equal(zip.readUInt32LE(end), 0x06054b50);
  assert.equal(zip.readUInt16LE(end + 10), 2);
  let pos = zip.readUInt32LE(end + 16);
  const seen = {};
  for (let i = 0; i < 2; i += 1) {
    assert.equal(zip.readUInt32LE(pos), 0x02014b50);
    const method = zip.readUInt16LE(pos + 10);
    const crc = zip.readUInt32LE(pos + 16);
    const packed = zip.readUInt32LE(pos + 20);
    const nameLength = zip.readUInt16LE(pos + 28);
    const local = zip.readUInt32LE(pos + 42);
    const name = zip.subarray(pos + 46, pos + 46 + nameLength).toString('utf8');
    assert.equal(zip.readUInt32LE(local), 0x04034b50);
    const start = local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28);
    const body = zip.subarray(start, start + packed);
    const data = method === 8 ? inflateRawSync(body) : body;
    assert.equal(crc32(data), crc);
    seen[name] = data.toString();
    pos += 46 + nameLength;
  }
  assert.deepEqual(seen, { 'lib/text.js': 'x'.repeat(5000), 'manifest.json': '{"a":1}' });
  assert.throws(() => createZip([{ name: '../evil', data: Buffer.alloc(0) }]), /Bad archive path/);
  assert.throws(() => createZip([{ name: 'a\\b', data: Buffer.alloc(0) }]), /Bad archive path/);
});
