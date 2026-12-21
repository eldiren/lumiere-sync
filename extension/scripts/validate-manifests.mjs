#!/usr/bin/env node
// Validates the three built manifests in dist/. Run `node build.mjs` first.
// Usage: node scripts/validate-manifests.mjs [--store]
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  BROWSERS, cargoVersion, extensionIdFromKey, manifestVersion, validateManifest,
} from './manifest.mjs';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const store = process.argv.includes('--store');
const unknown = process.argv.slice(2).filter((arg) => arg !== '--store');
if (unknown.length) {
  console.error(`Unknown argument: ${unknown[0]}`);
  process.exit(2);
}

function listFiles(dir, base = dir) {
  const out = [];
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) out.push(...listFiles(full, base));
    else out.push(relative(base, full).split('\\').join('/'));
  }
  return out;
}

const version = cargoVersion(readFileSync(join(root, '..', 'Cargo.toml'), 'utf8'));
const ids = JSON.parse(readFileSync(join(root, 'ids.json'), 'utf8'));
const problems = [];

for (const browser of BROWSERS) {
  const dir = join(root, 'dist', browser);
  const file = join(dir, 'manifest.json');
  if (!existsSync(file)) {
    problems.push(`${browser}: ${file} not found (run node build.mjs)`);
    continue;
  }
  const manifest = JSON.parse(readFileSync(file, 'utf8'));
  const files = new Set(listFiles(dir));
  problems.push(...validateManifest(manifest, browser, { expectKey: !store, files }));
  if (manifest.version !== manifestVersion(version).version) {
    problems.push(`${browser}: version ${manifest.version} does not match Cargo.toml ${version}`);
  }
  if (browser === 'firefox') {
    const id = manifest.browser_specific_settings?.gecko?.id;
    if (!ids.firefox.includes(id)) problems.push(`firefox: ID ${id} is not in ids.json`);
  } else if (manifest.key) {
    const id = extensionIdFromKey(manifest.key);
    if (!ids[browser].includes(id)) problems.push(`${browser}: ID ${id} is not in ids.json`);
  }
  // Every message the manifest refers to must exist.
  const messages = JSON.parse(readFileSync(join(dir, '_locales', 'en', 'messages.json'), 'utf8'));
  for (const match of JSON.stringify(manifest).matchAll(/__MSG_(\w+)__/g)) {
    if (!messages[match[1]]) problems.push(`${browser}: message ${match[1]} is not defined`);
  }
  if (!existsSync(join(root, 'dist', `LumiereSync-extension-${browser}-${version}.zip`))) {
    problems.push(`${browser}: package zip is missing`);
  }
  // Remote code is not allowed (UI-15, store policies).
  for (const name of files) {
    if (!/\.(js|html)$/.test(name)) continue;
    const text = readFileSync(join(dir, name), 'utf8');
    if (/<script[^>]+src\s*=\s*["']https?:/i.test(text) || /\bimport\s*\(?\s*["']https?:/.test(text)
      || /\beval\s*\(|new\s+Function\s*\(/.test(text)) {
      problems.push(`${browser}: ${name} loads remote code or uses eval`);
    }
    if (/\bfetch\s*\(|XMLHttpRequest|WebSocket\s*\(|sendBeacon/.test(text)) {
      problems.push(`${browser}: ${name} opens a network connection`);
    }
  }
}

if (problems.length) {
  console.error(problems.join('\n'));
  process.exit(1);
}
console.log(`ok: ${BROWSERS.join(', ')} manifests are valid for version ${version}`);
