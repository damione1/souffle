// SPDX-License-Identifier: GPL-3.0-or-later
import test from 'node:test';
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { appLabels, checkLabels, parsePo, readLabels, texts, unlistedUses } from '../i18n/app-labels.js';
import { loadLocales } from '../i18n/load.js';

const locales = loadLocales();
const english = texts(locales[0]);
const report = (code, problems) => `${code}: ${problems.length} problem(s)\n${problems.map((problem) => `  - ${problem}`).join('\n')}`;

for (const locale of locales) {
  test(`${locale.code} names the interface exactly as the app does`, () => {
    const { problems } = checkLabels({ code: locale.code, english, localized: texts(locale) });
    assert.equal(problems.length, 0, report(locale.code, problems));
  });
}

test('the header, tray and settings window use the same settings name', () => {
  for (const { code } of locales) {
    const { labels, problems } = appLabels(code, { labels: [
      { msgid: 'settings.window.title' },
      { msgid: 'app.header.settings' },
      { field: 'settings' },
    ] });
    assert.deepEqual(problems, [], code);
    const [window, header, tray] = labels;
    assert.deepEqual(header.forms, window.forms, code);
    assert.deepEqual(tray.forms, window.forms, code);
  }
});

test('the dictation page and guide name the app models and the demo uses a bare model label', () => {
  const engine = readFileSync(new URL('../../app/src/engine/mod.rs', import.meta.url), 'utf8');
  const models = [...engine.matchAll(/TranscriptionModelDescriptor\s*\{\s*id:[^,]+,\s*label: "([^"]+)"/g)]
    .map((match) => match[1]);
  for (const { code, copy, docs, pages } of locales) {
    const names = pages.dictation.sections.find(({ id }) => id === 'models').rows.map(({ k }) => k).slice(0, -1);
    const table = docs.sections.find(({ id }) => id === 'models').blocks.find(({ table }) => table).table;
    assert.deepEqual(table.map(([name]) => name), [...names, 'Apple Speech'], code);
    for (const name of names) {
      assert.ok(models.some((model) => name.endsWith(' ' + model)), code + ' ' + name);
    }
    assert.ok(models.includes(copy.mock.statusModel), code + ' ' + copy.mock.statusModel);
  }
});

test('every interface name in the English copy is listed or waived', () => {
  const uses = unlistedUses(english);
  assert.equal(uses.length, 0, `add a path or a reason to i18n/app-labels.json:\n${uses.join('\n')}`);
});

test('the label list holds nothing stale', () => {
  const config = readLabels();
  const { quoted } = checkLabels({ code: 'en', english, localized: english });
  assert.deepEqual([...quoted].filter(([, count]) => !count).map(([label]) => label), []);
  const all = [...english];
  const at = (path, prefix) => path === prefix || path.startsWith(`${prefix}.`);
  for (const prefix of config.demo) assert.ok(all.some(([path]) => at(path, prefix)), prefix);
  for (const { text, reason, paths } of config.verbatim) {
    assert.ok(reason && all.some(([path, value]) => (!paths || paths.includes(path)) && value.includes(text)), text);
  }
  for (const { text, reason } of config.emphasis) {
    assert.ok(reason && all.some(([, value]) => value.includes(`>${text}</`)), text);
  }
  for (const { text, reason, paths } of config.ignored) {
    for (const path of paths) assert.ok(reason && english.get(path)?.includes(text), `${text} at ${path}`);
  }
});

test('a wrong, missing or untranslated name is reported', () => {
  const french = texts(locales.find(({ code }) => code === 'fr'));
  const problemsWith = (path, change, reference = english) => {
    const localized = new Map(french);
    localized.set(path, change(french.get(path)));
    return checkLabels({ code: 'fr', english: reference, localized }).problems.join('\n');
  };
  assert.match(problemsWith('copy.mock.stop', () => 'Stopper'), /copy\.mock\.stop: the app says "Arrêter"/);
  assert.match(problemsWith('copy.mock.stop', (text) => `${text} ici`), /copy\.mock\.stop/);
  assert.match(problemsWith('docs.sections.2.blocks.0.p', (text) => text.replace('Paramètres → Système', 'Paramètres → Audio')), /must read "Système → Permissions → Vérifier les permissions"/i);
  assert.match(problemsWith('docs.sections.7.blocks.1.p', (text) => text.replace('<em>Reprendre</em>', "<em>Reprendre l'enregistrement</em>")), /the app says "Reprendre"/);
  assert.match(problemsWith('docs.sections.2.blocks.2.p', (text) => text.replace('Micro seul', 'Micro')), /the app says "Micro seul"/);
  assert.match(problemsWith('copy.mock.shortcutKeys.2', () => 'Espace'), /"Space" stays as it is/);
  assert.match(problemsWith('docs.sections.3.blocks.0.p', (text) => text.replace('⌘ ⇧ Space', '⌘ ⇧ Espace')), /"⌘ ⇧ Space" stays as it is/);
  assert.match(problemsWith('docs.sections.18.blocks.15.table.2.0', () => '<em>Échec</em>'), /"Query failed" stays as it is/);
  const extended = new Map(english).set('docs.intro', 'Press <em>Launch rocket</em> in Settings → Rocket.');
  const unknown = problemsWith('docs.intro', (text) => text, extended);
  assert.match(unknown, /"Launch rocket" in docs\.intro is neither a label nor waived/);
  assert.match(unknown, /unknown setting in docs\.intro/);
  assert.match(checkLabels({ code: 'xx', english, localized: english }).problems.join(), /the app has no translation file/);
  const stale = appLabels('fr', { labels: [{ en: 'Gone', msgid: 'missing.key' }] });
  assert.match(stale.problems.join(), /the app has no text for "Gone"/);
});

test('reads plural, multi-line and fuzzy gettext entries', () => {
  const po = parsePo('msgid "test.words"\nmsgid_plural "test.words.plural"\nmsgstr[0] "{n} word"\nmsgstr[1] "{n} words"\n\nmsgid ""\n"test."\n"longId"\nmsgstr "a \\"b\\""\n\n#, fuzzy\nmsgid "test.fuzzy"\nmsgstr "y"\n');
  assert.deepEqual(po.get('test.words'), ['{n} word', '{n} words']);
  assert.deepEqual(po.get('test.longId'), ['a "b"']);
  assert.deepEqual(po.get('test.fuzzy'), ['']);
});
