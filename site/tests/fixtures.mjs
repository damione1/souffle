// SPDX-License-Identifier: GPL-3.0-or-later
// Placeholder languages for the tests: the English copy, pseudo-translated.
import { execFile } from 'node:child_process';
import { cp, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { requiredFiles } from '../i18n/load.js';
import registry from '../i18n/registry.js';

export const site = fileURLToPath(new URL('..', import.meta.url));
const locales = join(site, 'i18n/locales');
const latin = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz';
const cyrillic = 'АБЦДЕФГХІЙКЛМНОПЩРСТУВШЖИЗабцдефгхійклмнопщрстувшжиз';
const letters = { uk: cyrillic, ru: cyrillic.replaceAll('І', 'Ы').replaceAll('і', 'ы') };
const structural = new Set(['id', 'icon', 'mock', 'kind', 'who', 'colour', 'presence', 'code']);

function pseudo(value, { code, dir }, key = '') {
  if (Array.isArray(value)) return value.map((item) => pseudo(item, { code, dir }, key));
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([name, item]) => [name, pseudo(item, { code, dir }, name)]));
  }
  if (typeof value !== 'string' || structural.has(key)) return value;
  const local = value.replaceAll('href="/docs/', `href="/${dir}docs/`);
  if (!letters[code]) return local;
  return local.split(/(<code>.*?<\/code>|<[^>]*>|&\w+;|Soufflé|Mac\b)/s).map((part, index) => index % 2 ? part
    : part.replace(/[A-Za-z]/g, (letter) => letters[code][latin.indexOf(letter)])).join('');
}

/** A locales directory with the real en and fr plus a placeholder for each code. */
export async function fixtureLocales(codes) {
  const root = await mkdtemp(join(tmpdir(), 'site-locales-'));
  const dir = join(root, 'locales');
  for (const code of ['en', 'fr']) await cp(join(locales, code), join(dir, code), { recursive: true });
  for (const code of codes) {
    const language = registry.find((entry) => entry.code === code);
    await mkdir(join(dir, code), { recursive: true });
    for (const file of requiredFiles) {
      const english = JSON.parse(await readFile(join(locales, 'en', file), 'utf8'));
      await writeFile(join(dir, code, file), JSON.stringify(pseudo(english, language)));
    }
  }
  return { dir, root, remove: () => rm(root, { recursive: true, force: true }) };
}

/** Builds the site from `dir` into `output`, never into _site, without the network. */
export function build(dir, output, variables = {}) {
  const env = { ...process.env, SITE_LOCALES_DIR: dir, ...variables, GA_MEASUREMENT_ID: 'G-TEST123',
    NODE_OPTIONS: `--import ${new URL('./offline-release.mjs', import.meta.url).href}` };
  return promisify(execFile)(process.execPath, ['node_modules/@11ty/eleventy/cmd.cjs', '--quiet', `--output=${output}`], { cwd: site, env });
}
