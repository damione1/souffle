// SPDX-License-Identifier: GPL-3.0-or-later
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { compare, leaves, loadLocales } from '../i18n/load.js';
import { fill } from '../lib/benchmark.js';
import registry from '../i18n/registry.js';
import { site } from './fixtures.mjs';

const locales = loadLocales();
const study = 'research/synthetic-speech-benchmark';
const paths = ['benchmark', 'research', study, 'benchmark/cohere-transcribe-nano', 'benchmark/parakeet-vs-whisper', 'benchmark/french'];
const data = JSON.parse(await readFile(join(site, 'research/synthetic-speech-benchmark/results.json'), 'utf8'));
const page = async (dir, path) => (await readFile(join(site, '_site', dir, path, 'index.html'), 'utf8')).replaceAll('&#39;', "'");
const suggested = { uk: 'parakeet-ultra', ru: 'gigaam' };
const panels = (html) => html.split('data-dictation-panel="').slice(1).map((part) => ({
  code: part.slice(0, part.indexOf('"')), hidden: /^[^>]* (?:hidden|data-off)/.test(part), best: part.match(/data-best="([^"]+)"/)[1], html: part,
}));

function checkPreselection(html, code, where) {
  const all = panels(html);
  assert.equal(all.length, data.languages.length, where);
  const shown = all.filter(({ hidden }) => !hidden);
  assert.deepEqual(shown.map((panel) => panel.code), [code], where);
  assert.match(html, new RegExp(`<option[^>]* value="${code}" selected>`), where);
  assert.equal(html.match(/<option [^>]* selected>/g).length, 1, where);
  const shortcuts = [...html.matchAll(/data-dictation-shortcut="([^"]+)" aria-pressed="([^"]+)"/g)].map((match) => match.slice(1));
  assert.deepEqual(shortcuts, [[code, 'true'], [code === 'en' ? 'fr' : 'en', 'false']], where);
  const { models } = locales.find((locale) => locale.code === code).copy;
  assert.ok(html.includes(`<select id="dictation-language" aria-label="${models.choose}, ${models.other}"`), where);
  assert.equal(html.match(/<option[ >]/g).length, data.languages.length, where);
  assert.ok(html.includes(`data-brief="${models.brief['pt-BR']}"`), where);
  assert.match(html, /<span class="bm-face" aria-hidden="true">/, where);
  for (const panel of all) assert.equal(panel.best, suggested[panel.code] ?? 'nano', `${where} ${panel.code}`);
  return shown[0].html;
}

test('every home page shows its own language and the model suggested for it', async () => {
  for (const { code, dir, copy } of locales) {
    const html = await page(dir, '');
    const shown = checkPreselection(html, code, code);
    const key = suggested[code] ?? 'nano';
    assert.ok(shown.includes(`>${data.models.find((model) => model.key === key).name}</h3>`), code);
    assert.ok(shown.includes(copy.models.languages[code]), code);
    assert.match(html, /<h2[^>]*><label id="dictation-question" for="dictation-language">/, code);
    for (const panel of panels(html)) {
      const { rows, reviewed } = data.languages.find((language) => language.code === panel.code);
      const names = rows.map((row) => data.models.find((model) => model.key === row.key).name);
      const start = data.models.find((model) => model.key === panel.best).name;
      const visible = panel.html;
      const listed = (part) => [...part.matchAll(/<th scope="row">([^<]+?) *</g)].map((match) => match[1]);
      assert.deepEqual([start, ...listed(visible)].sort(), names.sort(), `${code} ${panel.code}`);
      assert.ok(visible.includes(copy.models.gaps), `${code} ${panel.code}`);
      assert.ok(visible.includes(copy.models.waitIn), `${code} ${panel.code}`);
      assert.equal(visible.includes('GigaAM v4' + copy.models.waitEnglish.slice(1)) || visible.includes('GigaAM v4, Kyutai STT 2.6B EN' + copy.models.waitEnglish.slice(1)), names.includes('GigaAM v4'), `${code} ${panel.code}`);
      assert.equal(visible.includes(copy.models.digits), panel.code === 'ru', `${code} ${panel.code}`);
      assert.equal(panel.html.includes(copy.models.unreviewed), !reviewed, `${code} ${panel.code}`);
    }
  }
});

test('the benchmark pages exist only in the languages that have their texts', async () => {
  for (const { code, dir, hasBenchmark } of locales) {
    const home = await page(dir, '');
    for (const path of ['benchmark', 'research']) assert.ok(home.includes(`href="/${hasBenchmark ? dir : ''}${path}/"`), code);
    if (!hasBenchmark) {
      for (const path of paths) await assert.rejects(page(dir, path), code);
      continue;
    }
    checkPreselection(await page(dir, 'benchmark'), code, `${code} ranking`);
    for (const path of paths) {
      const html = await page(dir, path);
      const url = (other) => `https://usesouffle.app/${other}${path}/`;
      assert.ok(html.includes(`<link rel="canonical" href="${url(dir)}">`), `${code} ${path}`);
      for (const other of ['en', 'fr']) assert.ok(html.includes(`hreflang="${other}" href="${url(other === 'en' ? '' : 'fr/')}">`), `${path} to ${other}`);
      assert.ok(html.includes(`hreflang="x-default" href="${url('')}">`), path);
      const schemas = [...html.matchAll(/<script type="application\/ld\+json">(.*?)<\/script>/gs)].map((match) => JSON.parse(match[1]));
      const types = ['BreadcrumbList', ...(['benchmark', 'research'].includes(path) ? [] : ['Article']), ...(path === study && code === 'en' ? ['Dataset'] : [])];
      assert.deepEqual(schemas.map((schema) => schema['@type']).sort(), types.sort(), `${code} ${path}`);
      assert.equal(html.match(/<h1[ >]/g).length, 1, path);
      assert.equal(html.match(/rel="alternate" hreflang/g).length, locales.filter((locale) => locale.hasBenchmark).length + 1, path);
      for (const other of registry) {
        const target = locales.find((locale) => locale.code === other.code)?.hasBenchmark ? `${path}/` : '';
        assert.ok(html.includes(`<a href="/${other.dir}${target}" lang="${other.code}"`), `${path} links ${other.code}`);
      }
      const text = html.slice(html.indexOf('<main>'), html.indexOf('</main>')).replace(/<[^>]*>/g, ' ');
      assert.doesNotMatch(text, /\{\w+\}|undefined|\bNaN\b/, `${code} ${path}`);
      assert.doesNotMatch(text, /\bdraft\b|provisoire|\btied?\b|à égalité|most accurate|as accurate as|\bdéduit/i, `${code} ${path}`);
      assert.doesNotMatch(text, /[^&;<] 0[.,]000\b/, `${code} ${path}`);
      const ids = [...html.matchAll(/ id="([^"]+)"/g)].map((match) => match[1]);
      assert.equal(ids.length, new Set(ids).size, path);
      for (const [, id] of html.matchAll(/href="#([^"]+)"/g)) assert.ok(ids.includes(id), `${path} #${id}`);
    }
  }
});

test('the home, models guide and dictation pages link to the results, in English where there is no translation', async () => {
  for (const { code, dir, hasBenchmark, copy } of locales) {
    for (const path of ['', 'docs/models', 'dictation']) {
      const links = [...(await page(dir, path)).matchAll(/<a [^>]*href="([^"]*benchmark\/)"([^>]*)>([^<]*)/g)].map(([, href, attributes, label]) => [href, attributes.includes('hreflang="en"'), label.trim()]);
      const expected = hasBenchmark ? [`/${dir}benchmark/`, false, copy.models.results] : ['/benchmark/', true, `${copy.models.results} (English)`];
      assert.deepEqual(links, [expected], `${code} ${path}`);
    }
  }
});

test('the menu, the footer and the home page lead to the studies, in English where there is no translation', async () => {
  for (const { code, dir, hasBenchmark, copy } of locales) {
    const home = await page(dir, '');
    const links = [...home.matchAll(/<a [^>]*href="([^"]*research\/)"([^>]*)>([^<]*)/g)].map(([, href, attributes, label]) => [href, attributes.includes('hreflang="en"'), label.trim()]);
    const expected = (label) => hasBenchmark ? [`/${dir}research/`, false, label] : ['/research/', true, `${label} (English)`];
    assert.deepEqual(links, [copy.nav.research, copy.models.research, copy.nav.research].map(expected), code);
    const contact = await page(dir, 'contact');
    assert.equal(contact.split(`href="${expected('')[0]}"`).length, 3, `${code} contact`);
    // The figures come before the features, with the warning that changes how to read them.
    const section = home.slice(home.indexOf('id="models"'), home.indexOf('id="features"'));
    assert.ok(section.includes(copy.models.note) && section.includes(copy.models.tested), code);
    const shown = [...section.matchAll(/<dt class="t-2xs">[^<]*<\/dt><dd>([^<]*)<\/dd><\/div>/g)].slice(0, 3).map((match) => Number(match[1].replace(/\D/g, '')));
    assert.deepEqual(shown, [data.models.length, data.languages.length, data.facts.outputsClean.value], code);
    assert.ok(home.indexOf('class="act-solid"') < home.indexOf('id="models"'), `${code} download first`);
  }
});

test('the comparison pages say what the data say', () => {
  const read = (code, key) => data.languages.find((language) => language.code === code).rows.find((row) => row.key === key);
  const separated = (key) => data.languages.filter(({ start }) => start === 'nano').filter(({ code }) => read(code, key).versusStart.more).map(({ code }) => code);
  assert.deepEqual(separated('whisper-turbo'), ['es', 'pt-BR']);
  assert.deepEqual(separated('whisper-q5'), ['es', 'pt-BR']);
  assert.deepEqual(separated('parakeet-ultra'), []);
  assert.deepEqual(separated('parakeet-v3-nouveau'), ['de', 'es', 'pt-BR', 'nl', 'pl']);
  assert.deepEqual(['whisper-turbo', 'whisper-q5', 'parakeet-v3-nouveau'].map((key) => read('uk', key).versusStart.more), [true, true, false]);
  const french = data.languages.find(({ code }) => code === 'fr').rows;
  assert.equal(french.length, 6);
  assert.ok(french.every(({ versusStart, strict, rate, noise }) => !versusStart?.more && strict > rate && noise.low <= 0 && noise.high >= 0));
  assert.equal(new Set(['nano', 'parakeet-ultra', 'whisper-turbo'].map((key) => read('fr', key).errors)).size, 1);
  assert.equal(read('fr', 'whisper-q5').quiet.gap, read('fr', 'whisper-turbo').quiet.gap);
  assert.ok(data.autoLanguage.every(({ languages: { fr } }) => fr.auto === fr.set));
  // Any other digit in a sentence would be a result typed by hand.
  const known = /Transcribe 2\.0|Large V3|0\.6B v3|\bQ5\b|STT 1B|GigaAM v4|M4 Pro, 48 G[Bo]|95\s?%|(?:25|100) lang(?:uages|ues)|Nano's 14|les 14 de Nano|Turbo 100|Nano knows 14, Parakeet Ultra 25|en connaît 14, Parakeet Ultra 25|30 dB|2 points|\{\w+\}/g;
  for (const { code, benchmark } of locales.filter(({ hasBenchmark }) => hasBenchmark)) {
    for (const key of ['common', 'nano', 'versus', 'french']) {
      const { title, ...texts } = benchmark[key];
      for (const [path, text, name] of leaves(texts)) if (!['id', 'figure'].includes(name)) assert.doesNotMatch(text.replace(known, ''), /\d/, `${code} ${key}.${path}`);
      if (title) assert.ok(title.length <= 60 && texts.description.length <= 160, `${code} ${key}`);
    }
  }
});

test('numbers in sentences come from the data file', () => {
  const [english, french] = locales;
  assert.equal(fill('{memoryNanoMin} to {memoryNanoMax}', english), '1,449 to 1,808');
  assert.equal(fill('{ukrainianGap}', french), '2,5');
  assert.throws(() => fill('{unknown}', english), /Unknown benchmark number: unknown/);
  assert.match(compare({ p: 'a {waitNano}' }, { p: 'a 0,08' }, { file: 'x' })[0], /must keep the \{names\}/);
});