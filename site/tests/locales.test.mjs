// SPDX-License-Identifier: GPL-3.0-or-later
import test from 'node:test';
import assert from 'node:assert/strict';
import { access, mkdir, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { leaves, loadLocales, readCatalogue, requiredFiles } from '../i18n/load.js';
import registry from '../i18n/registry.js';
import { build, fixtureLocales, site } from './fixtures.mjs';

const added = registry.map(({ code }) => code).filter((code) => code !== 'en' && code !== 'fr');
const landings = ['dictation', 'meetings'];
const integrations = readCatalogue().filter(({ group }) => group === 'integrations').map(({ slug }) => slug);
const pages = ['', 'contact/', 'docs/', 'docs/summaries/', 'docs/mcp-and-command-line/', 'docs/obsidian/', 'docs/herdr/', 'docs/audio-files/', ...landings.map((page) => `${page}/`)];

test('every language goes live from its own directory alone', async (t) => {
  const fixture = await fixtureLocales(added);
  t.after(fixture.remove);
  const output = join(fixture.root, 'out');
  await build(fixture.dir, output);
  const url = (dir, page) => `https://usesouffle.app/${dir}${page}`;

  const sitemap = await readFile(join(output, 'sitemap.xml'), 'utf8');
  for (const language of registry) {
    for (const page of pages) {
      const html = await readFile(join(output, language.dir, page, 'index.html'), 'utf8');
      const where = `${language.code} /${page}`;
      assert.ok(html.includes(`<html lang="${language.code}">`), where);
      assert.ok(html.includes(`page_locale: '${language.code}'`), where);
      assert.ok(html.includes(`<link rel="canonical" href="${url(language.dir, page)}">`), where);
      assert.ok(html.includes(`hreflang="x-default" href="${url('', page)}"`), where);
      assert.ok(html.includes(`<meta property="og:locale" content="${language.ogLocale}">`), where);
      assert.equal(html.match(/og:locale:alternate/g).length, registry.length - 1, where);
      const image = ['en', 'fr'].includes(language.code) ? language.code : 'en';
      assert.ok(html.includes(`<meta property="og:image" content="https://usesouffle.app/og-${image}.png">`), where);
      for (const other of registry) {
        assert.ok(html.includes(`<link rel="alternate" hreflang="${other.code}" href="${url(other.dir, page)}">`), `${where} to ${other.code}`);
        const current = other === language ? ' aria-current="true"' : '';
        assert.ok(html.includes(`<a href="/${other.dir}${page}" lang="${other.code}" hreflang="${other.code}"${current}>${other.label}</a>`), `${where} links ${other.code}`);
      }
      assert.equal(html.includes('/css/inter.css'), language.script === 'extended', `${where} font`);
      if (!page) assert.ok(html.includes(`"inLanguage":"${language.code}"`), where);
    }
    assert.ok(sitemap.includes(`<loc>${url(language.dir, 'docs/')}</loc>`), language.code);
    const privacy = await readFile(join(output, language.dir, 'docs/privacy-and-data/index.html'), 'utf8');
    for (const id of ['mcp', 'cli']) assert.equal(privacy.split(`id="${id}"`).length, 2, `${language.code} old #${id} address`);
    assert.ok(privacy.includes(`href="/${language.dir}docs/mcp-and-command-line/">`), language.code);
    const home = await readFile(join(output, language.dir, 'index.html'), 'utf8');
    const hub = await readFile(join(output, language.dir, 'docs/index.html'), 'utf8');
    for (const slug of integrations) {
      const link = `href="/${language.dir}docs/${slug}/"`;
      for (const html of [home, hub]) {
        const start = html.indexOf('id="integrations"');
        assert.ok(start > 0 && html.slice(start).includes(link), `${language.code} integration ${slug}`);
        assert.ok(!html.slice(0, start).includes(`class="guide-link" ${link}`), `${language.code} ${slug} is listed once`);
      }
    }
    for (const page of landings) {
      const where = `${language.code} /${page}/`;
      const html = await readFile(join(output, language.dir, page, 'index.html'), 'utf8');
      const guide = await readFile(join(output, language.dir, 'docs', page, 'index.html'), 'utf8');
      const link = `href="/${language.dir}${page}/"`;
      assert.ok(sitemap.includes(`<loc>${url(language.dir, `${page}/`)}</loc>`), where);
      assert.equal(html.match(/<h1[ >]/g).length, 1, where);
      assert.match(html, /class="act-solid" href="[^"]+\.dmg"/, where);
      assert.ok(!html.includes('application/ld+json'), where);
      assert.ok(html.includes(`href="/${language.dir}docs/${page}/"`), `${where} links its guide`);
      assert.ok(html.includes(`href="/${language.dir}${landings.find((other) => other !== page)}/"`), `${where} links the other page`);
      assert.ok(home.includes(link) && guide.includes(link), `${where} is linked from the home page and its guide`);
    }
    const missing = await readFile(join(output, language.dir, '404.html'), 'utf8');
    assert.ok(missing.includes('content="noindex"') && !missing.includes('rel="alternate"'), language.code);
    assert.ok(!sitemap.includes(`${language.dir}404`));
  }
  const urls = sitemap.match(/<loc>/g).length;
  const translated = sitemap.match(/<loc>[^<]*\/(?:benchmark|research)\//g).length;
  assert.ok(translated >= 12, String(translated));
  assert.equal(sitemap.match(/<xhtml:link /g).length, (urls - translated) * (registry.length + 1) + translated * 3);
  assert.ok(sitemap.includes(`hreflang="pt-BR" href="${url('pt-br/', 'docs/')}"`));
});

test('an incomplete or altered language stops the build and names the problem', async (t) => {
  const fixture = await fixtureLocales(['de', 'pt-BR']);
  t.after(fixture.remove);
  const path = join(fixture.dir, 'de/copy.json');
  const original = await readFile(path, 'utf8');
  const altered = async (change, expected) => {
    const copy = JSON.parse(original);
    change(copy);
    await writeFile(path, JSON.stringify(copy));
    assert.throws(() => loadLocales(fixture.dir), expected);
    await writeFile(path, original);
  };
  assert.equal(loadLocales(fixture.dir).length, 4);
  await altered((copy) => { delete copy.nav.docs; }, /"de" is incomplete[^]*copy\.json: missing nav\.docs/);
  await altered((copy) => { copy.nav.docs = ''; }, /nav\.docs is empty/);
  await altered((copy) => { copy.nav.extra = 'x'; }, /unexpected nav\.extra/);
  await altered((copy) => { copy.features.pop(); }, /missing features\.3\.title/);
  await altered((copy) => { copy.features[0].mock = 'x'; }, /features\.0\.mock must stay "dictation"/);
  await altered((copy) => { copy.cta.sub = 'x'; }, /cta\.sub must keep the HTML tags/);
  await altered((copy) => { copy.nav.docs = 'a \u2014 b'; }, /nav\.docs contains an em-dash/);

  const docs = join(fixture.dir, 'de/docs.json');
  const text = await readFile(docs, 'utf8');
  await writeFile(docs, text.replaceAll('/de/docs/', '/docs/'));
  assert.throws(() => loadLocales(fixture.dir), /must keep the links of the English copy, with internal ones under \/de\//);
  await writeFile(docs, text);

  const landing = join(fixture.dir, 'de/pages.json');
  const landingText = await readFile(landing, 'utf8');
  const partial = JSON.parse(landingText);
  delete partial.dictation.h1;
  await writeFile(landing, JSON.stringify(partial));
  assert.throws(() => loadLocales(fixture.dir), /pages\.json: missing dictation\.h1/);
  await rm(landing);
  assert.throws(() => loadLocales(fixture.dir), /"de" is incomplete: missing pages\.json/);
  await writeFile(landing, landingText);

  await rm(join(fixture.dir, 'de/contact.json'));
  assert.throws(() => loadLocales(fixture.dir), /"de" is incomplete: missing contact\.json/);
  const failure = await build(fixture.dir, join(fixture.root, 'out')).then(() => null, (error) => error);
  assert.match(`${failure?.stdout}${failure?.stderr}`, /"de" is incomplete: missing contact\.json/);
  await rm(join(fixture.dir, 'de'), { recursive: true });

  await rename(join(fixture.dir, 'pt-BR'), join(fixture.dir, 'other'));
  await rename(join(fixture.dir, 'other'), join(fixture.dir, 'pt-br'));
  assert.throws(() => loadLocales(fixture.dir), /Unknown language directory "pt-br"/);
  await rm(join(fixture.dir, 'pt-br'), { recursive: true });
  await mkdir(join(fixture.dir, 'nl'));
  assert.throws(() => loadLocales(fixture.dir), /"nl" is incomplete: missing copy\.json/);
});

test('the dictation and meetings pages have their own texts', async () => {
  const strings = (value) => [...leaves(value)].map(([, text]) => text).filter((text) => typeof text === 'string');
  const { models: tested } = JSON.parse(await readFile(join(site, 'research/synthetic-speech-benchmark/results.json'), 'utf8'));
  for (const { code, copy, docs, guides, pages: own } of loadLocales()) {
    assert.deepEqual(Object.keys(own), landings, code);
    for (const page of landings) {
      const { title, description } = own[page];
      assert.ok(title.length <= 60 && title.includes('Soufflé') && title.includes('Mac'), `${code} ${page} title: ${title}`);
      assert.ok(description.length <= 160, `${code} ${page} description: ${description.length}`);
    }
    const elsewhere = new Set(strings({ copy, docs, guides }));
    assert.deepEqual(strings(own).filter((text) => text.length > 40 && elsewhere.has(text)), [], code);
    const models = own.dictation.sections.find(({ id }) => id === 'models').rows.map(({ k }) => k);
    assert.deepEqual([...models].sort(), [...tested.map(({ name }) => name), 'Apple Speech'].sort(), code);
  }
});

test('extended-script languages only use letters their font has', async () => {
  const covered = new Set(JSON.parse(await readFile(join(site, 'tests/inter-coverage.json'), 'utf8')));
  const absent = (value) => [...new Set([...leaves(value)].flatMap(([, text]) => typeof text === 'string' ? [...text] : []))]
    .filter((character) => character !== '\n' && !covered.has(character.codePointAt(0)));
  assert.deepEqual(absent('ĄĆĘŁŃÓŚŹŻąćęłńóśźż ІЇЄҐіїєґ ЁЫЭЪёыэъ „”“»«’ʼ – … · → › ⌘⇧ ₴₽ №'), []);
  for (const language of loadLocales().filter(({ script }) => script === 'extended')) {
    assert.deepEqual(absent([language.copy, language.docs, language.guides, language.contact, language.pages, language.label]), [], language.code);
  }
  const faces = await readFile(join(site, 'src/css/inter-faces.css'), 'utf8');
  for (const [, file] of faces.matchAll(/url\("\/(fonts\/[^"]+)"\)/g)) await access(join(site, 'src', file));
});

test('the published languages are the directories present', async () => {
  for (const { code, dir } of loadLocales()) {
    await access(join(site, '_site', dir, 'index.html'));
    for (const file of requiredFiles) await access(join(site, 'i18n/locales', code, file));
  }
});
