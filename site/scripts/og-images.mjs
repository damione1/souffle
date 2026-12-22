// SPDX-License-Identifier: GPL-3.0-or-later
// Draws the social image of one or more languages from their own copy:
//
//   node scripts/og-images.mjs pt-BR uk
//
// Writes i18n/locales/<code>/og.png. Needs a local Chrome or Chromium; set
// CHROME to its executable if it is not the macOS default.
import { execFile } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { extname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { loadLocales, localesDir } from '../i18n/load.js';

const run = promisify(execFile);
const site = fileURLToPath(new URL('..', import.meta.url));
const chrome = process.env.CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const active = loadLocales();
const wanted = process.argv.slice(2);
const unknown = wanted.filter((code) => !active.some((locale) => locale.code === code));
if (!wanted.length || unknown.length) {
  console.error(`Usage: node scripts/og-images.mjs <code>... with codes among ${active.map(({ code }) => code).join(', ')}`);
  process.exit(1);
}

const work = await mkdtemp(join(tmpdir(), 'site-og-'));
const types = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.woff2': 'font/woff2' };
const server = createServer(async (request, response) => {
  try {
    const { pathname } = new URL(request.url, 'http://localhost');
    const body = await readFile(join(work, 'site', pathname));
    response.writeHead(200, { 'Content-Type': types[extname(pathname)] || 'application/octet-stream' }).end(body);
  } catch { response.writeHead(404).end(); }
});

try {
  await run(process.execPath, ['node_modules/@11ty/eleventy/cmd.cjs', '--quiet', `--output=${join(work, 'site')}`],
    { cwd: site, env: { ...process.env, SITE_OG: '1' } });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  for (const { code, dir } of active.filter((locale) => wanted.includes(locale.code))) {
    const file = join(localesDir(), code, 'og.png');
    await run(chrome, ['--headless=new', '--no-first-run', '--hide-scrollbars', '--force-prefers-reduced-motion',
      '--force-device-scale-factor=1', '--window-size=1200,630', '--virtual-time-budget=4000',
      `--user-data-dir=${join(work, 'chrome')}`, `--screenshot=${file}`,
      `http://127.0.0.1:${server.address().port}/${dir}og.html`], { timeout: 60_000 });
    console.log(file);
  }
} finally {
  server.close();
  await rm(work, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}
