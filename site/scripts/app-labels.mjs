// SPDX-License-Identifier: GPL-3.0-or-later
// Lists what the app calls each label the site quotes in one language, then
// checks that language's copy when it exists:
//
//   node scripts/app-labels.mjs de
import { appLabels, checkLabels, texts } from '../i18n/app-labels.js';
import { loadLocales } from '../i18n/load.js';

const [code] = process.argv.slice(2);
if (!code) {
  console.error('Usage: node scripts/app-labels.mjs <code>');
  process.exit(1);
}
const { labels, problems } = appLabels(code);
for (const { en, forms, heading, paths } of labels) {
  console.log(`${en} => ${forms.join(' / ')}${heading ? ' (any case)' : ''}${paths ? ` [${paths.join(' ')}]` : ''}`);
}
const locales = loadLocales();
const locale = locales.find((entry) => entry.code === code);
const found = locale ? checkLabels({ code, english: texts(locales[0]), localized: texts(locale) }).problems : problems;
for (const problem of found) console.error(`- ${problem}`);
if (!locale) console.error(`No copy yet in i18n/locales/${code}.`);
process.exitCode = found.length ? 1 : 0;
