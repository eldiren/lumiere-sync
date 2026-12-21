// The extension's icons are made from the app's icon, resources/icons/png/icon-1024.png, by
// script/lib/make-icons.py, which writes icons/icon-<size>.png. This module checks them.
// Usage: node scripts/make-icons.mjs   (exits 1 if an icon is missing or not what it should be)
import { existsSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const ICON_SIZES = [16, 32, 48, 128];
const iconsDir = join(dirname(fileURLToPath(import.meta.url)), '..', 'icons');

/** What is wrong with each icon file, or an empty list. */
export function iconProblems() {
  const problems = [];
  for (const size of ICON_SIZES) {
    const file = join(iconsDir, `icon-${size}.png`);
    if (!existsSync(file)) {
      problems.push(`${file} is missing`);
      continue;
    }
    const png = readFileSync(file);
    if (png.length < 26 || png.subarray(0, 8).toString('hex') !== '89504e470d0a1a0a') {
      problems.push(`${file} is not a PNG`);
    } else if (png.readUInt32BE(16) !== size || png.readUInt32BE(20) !== size) {
      problems.push(`${file} is ${png.readUInt32BE(16)}x${png.readUInt32BE(20)}, not ${size}x${size}`);
    } else if (png[25] !== 6) {
      problems.push(`${file} has no transparency (RGBA)`);
    }
  }
  return problems;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const problems = iconProblems();
  for (const p of problems) console.error(p);
  if (problems.length) {
    console.error('Regenerate them with script/lib/make-icons.py.');
    process.exit(1);
  }
}
