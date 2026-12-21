#!/usr/bin/env node
// Builds the Chrome, Edge and Firefox packages from src/. Needs only Node.js 18 or newer.
//
//   node extension/build.mjs [--browser <name>]... [--store] [--help]
//
// Writes  extension/dist/<browser>/                              unpacked, loadable extension
//         extension/dist/LumiereSync-extension-<browser>-<version>.zip
// The version comes from [workspace.package] in the root Cargo.toml and nowhere else.
import {
  cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync,
} from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import { ICON_SIZES, iconProblems } from './scripts/make-icons.mjs';
import {
  BROWSERS, buildManifest, cargoVersion, extensionIdFromKey, validateManifest,
} from './scripts/manifest.mjs';
import { createZip } from './scripts/zip.mjs';

const HELP = `Usage: node build.mjs [options]

  --browser <name>   chrome, edge or firefox; may be repeated (default: all three)
  --store            leave the "key" field out of the Chrome and Edge manifests, for uploading
                     to the stores (they assign the ID). The default keeps it, so that an
                     unpacked or self-distributed build has the ID listed in ids.json.
  --help             show this text
`;

const root = dirname(fileURLToPath(import.meta.url));

function parseArgs(argv) {
  const options = { browsers: [], store: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--help' || arg === '-h') {
      process.stdout.write(HELP);
      process.exit(0);
    } else if (arg === '--store') {
      options.store = true;
    } else if (arg === '--browser') {
      const name = argv[i += 1];
      if (!BROWSERS.includes(name)) throw new Error(`--browser needs one of: ${BROWSERS.join(', ')}`);
      options.browsers.push(name);
    } else {
      throw new Error(`Unknown argument: ${arg}\n\n${HELP}`);
    }
  }
  if (options.browsers.length === 0) options.browsers = [...BROWSERS];
  return options;
}

function listFiles(dir, base = dir) {
  const out = [];
  for (const name of readdirSync(dir).sort()) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) out.push(...listFiles(full, base));
    else out.push(relative(base, full).split('\\').join('/'));
  }
  return out;
}

function main() {
  const options = parseArgs(process.argv.slice(2));
  const version = cargoVersion(readFileSync(join(root, '..', 'Cargo.toml'), 'utf8'));
  const src = join(root, 'src');
  const base = JSON.parse(readFileSync(join(src, 'manifest.json'), 'utf8'));
  const dist = join(root, 'dist');

  // The PNGs are checked in, made from the app's icon by script/lib/make-icons.py.
  const iconErrors = iconProblems();
  if (iconErrors.length) {
    throw new Error(`${iconErrors.join('; ')}. Run: script/lib/make-icons.py`);
  }

  const ids = JSON.parse(readFileSync(join(root, 'ids.json'), 'utf8'));
  const devId = extensionIdFromKey(base.key);
  if (!ids.chrome.includes(devId) || !ids.edge.includes(devId)) {
    throw new Error(`ids.json does not list ${devId}, the ID that the manifest key produces`);
  }

  for (const browser of options.browsers) {
    const out = join(dist, browser);
    rmSync(out, { recursive: true, force: true });
    mkdirSync(out, { recursive: true });
    cpSync(src, out, { recursive: true });
    mkdirSync(join(out, 'icons'), { recursive: true });
    for (const size of ICON_SIZES) {
      cpSync(join(root, 'icons', `icon-${size}.png`), join(out, 'icons', `icon-${size}.png`));
    }
    const includeKey = !options.store;
    const manifest = buildManifest(base, browser, version, { includeKey });
    writeFileSync(join(out, 'manifest.json'), `${JSON.stringify(manifest, null, 2)}\n`);

    const files = listFiles(out);
    const problems = validateManifest(manifest, browser, { expectKey: includeKey, files: new Set(files) });
    if (problems.length) throw new Error(`Invalid manifest:\n  ${problems.join('\n  ')}`);

    const zipName = `LumiereSync-extension-${browser}-${version}.zip`;
    const zip = createZip(files.map((name) => ({ name, data: readFileSync(join(out, name)) })));
    writeFileSync(join(dist, zipName), zip);
    console.log(`${browser}: ${files.length} files, ${join(dist, zipName)} (${zip.length} bytes)`);
  }
  if (options.store) console.log('Store build: "key" left out of the Chrome and Edge manifests.');
  else console.log(`Chrome/Edge extension ID of this build: ${devId}`);
}

try {
  main();
} catch (error) {
  console.error(`build failed: ${error.message}`);
  process.exit(1);
}
