// SPDX-License-Identifier: GPL-3.0-or-later
import test from 'node:test';
import assert from 'node:assert/strict';
import { access, cp, mkdir, mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { loadLocales, localesDir } from '../i18n/load.js';
import { figure } from '../lib/benchmark.js';
import { snapshot } from '../lib/published.js';
import { loadStudies, requiredSections } from '../lib/research.js';
import { build, site } from './fixtures.mjs';

const output = join(site, '_site');
const languages = { en: '', fr: 'fr/' };
const read = (...path) => readFile(join(...path), 'utf8');
const page = (root, ...path) => read(root, ...path, 'index.html');

test('a published study keeps its numbers and its words until it gets a new version', async () => {
  for (const { slug, path, versions, current, results } of loadStudies()) {
    const records = join(site, 'tests/published', slug);
    assert.deepEqual((await readdir(records)).sort(), versions.map(({ version }) => `${version}.json`).sort(), `${slug}: one record per version, see research/README.md`);
    const recorded = JSON.parse(await read(records, `${current.version}.json`));
    const now = snapshot({ output, path, results: results && join(site, 'research', slug, 'results.json'), languages });
    const advice = `${slug} changed after version ${current.version}: add a version, see research/README.md`;
    assert.equal(now.results, recorded.results, advice);
    for (const code of Object.keys(recorded.text)) assert.deepEqual(now.text[code], recorded.text[code], `${advice} (${code})`);
  }
});

test('the old address of the study leads to the new one, and is gone everywhere else', async () => {
  const rules = (await read(output, '_redirects')).trim().split('\n').map((line) => line.split(' '));
  assert.deepEqual(rules.map(([from]) => from).sort(), ['/benchmark/study', '/benchmark/study/', '/fr/benchmark/study', '/fr/benchmark/study/']);
  for (const [from, to, status] of rules) {
    assert.equal(status, '301');
    assert.equal(to.startsWith('/fr/'), from.startsWith('/fr/'));
    await access(join(output, to, 'index.html'));
    await assert.rejects(access(join(output, from, 'index.html')), from);
  }
  assert.ok(!(await read(output, 'sitemap.xml')).includes('benchmark/study'));
  const files = (await readdir(output, { recursive: true })).filter((name) => name.endsWith('.html'));
  for (const file of files) assert.doesNotMatch(await read(output, file), /href="[^"]*benchmark\/study/, file);
});

test('every internal link of the results pages leads to a page and to an existing anchor', async () => {
  const pages = (await readdir(output, { recursive: true })).filter((name) => /^(?:fr\/)?(?:index|(?:benchmark|research)\/.*index)\.html$/.test(name));
  assert.ok(pages.length >= 14, String(pages.length));
  for (const file of pages) {
    for (const [, path, anchor] of (await read(output, file)).matchAll(/<a [^>]*href="(\/[^"#]*)(?:#([^"]*))?"/g)) {
      const target = await page(output, path).catch(() => assert.fail(`${file} links to ${path}`));
      if (anchor) assert.ok(target.includes(` id="${anchor}"`), `${file} links to ${path}#${anchor}`);
    }
  }
});

test('the study page is dated, versioned and honest about what it is', async () => {
  const { current } = loadStudies().find(({ slug }) => slug === 'synthetic-speech-benchmark');
  for (const [code, dir] of Object.entries(languages)) {
    const html = await page(output, dir, 'research/synthetic-speech-benchmark');
    const [article] = [...html.matchAll(/<script type="application\/ld\+json">(.*?)<\/script>/gs)].map((match) => JSON.parse(match[1])).filter((schema) => schema['@type'] === 'Article');
    assert.deepEqual([article.datePublished, article.dateModified, article.version, article.inLanguage, article.author.name], ['2026-12-27', current.date, current.version, code, 'Damien Goehrig']);
    assert.ok(html.includes('<meta property="og:type" content="article">'));
    assert.ok((await read(output, 'sitemap.xml')).includes(`<loc>https://usesouffle.app/${dir}research/synthetic-speech-benchmark/</loc>\n    <lastmod>${current.date}</lastmod>`));
    for (const path of ['research', 'research/synthetic-speech-benchmark']) {
      const other = await page(output, dir, path);
      assert.doesNotMatch(other, /ScholarlyArticle|affiliation/i);
      const title = other.match(/<title>(.*?)<\/title>/)[1], description = other.match(/name="description" content="(.*?)"/)[1].replace(/&#39;/g, "'");
      assert.ok(title.length <= 60 && description.length <= 160, `${code} ${path}: ${title.length}, ${description.length}`);
    }
  }
});

test('the Benchmark offers a choice of dataset only when there are several', async () => {
  const datasets = loadStudies().filter(({ texts }) => texts.en.benchmark).length;
  for (const dir of Object.values(languages)) assert.equal((await page(output, dir, 'benchmark')).includes('bm-datasets'), datasets > 1);
});

// Invented for this test: accuracy only, in two languages, with another suggested model order.
const row = (key, errors, versusStart = null) => ({ key, rate: errors / 10, low: errors / 10 - 1, high: errors / 10 + 1, errors, words: 1000, versusStart });
const invented = {
  models: [{ key: 'nano', name: 'Cohere Transcribe 2.0 Nano' }, { key: 'whisper-turbo', name: 'Whisper Large V3 Turbo' }],
  facts: { outputsClean: { value: 4321, digits: 0 }, sentences: { value: 77, digits: 0 } },
  languages: ['fr', 'de'].map((code) => ({ code, start: 'nano', versus: {}, rows: [row('nano', 71), row('whisper-turbo', 42, { gap: -2.9, low: -4, high: -1.8, p: 0.001, verdict: 'fewer' })] })),
};
const inventedText = (language, prefix) => ({
  name: `Invented ${language}`, title: `Invented title ${language}`, description: 'Invented description', h1: `Invented study ${language}`,
  caution: 'Invented caution', findings: ['{sentences} invented sentences'], figure: 'accuracy:fr', dataset: 'Invented data', topics: ['Invented'],
  versions: { '1.0': 'First', '1.1': 'Corrected' }, notice: ['Invented notice'],
  sections: requiredSections.map((id) => ({ id, h: id, blocks: id === 'results' ? [{ figure: 'accuracy:fr' }, { figure: 'detail:fr' }] : [{ p: `Invented ${id}, <a href="/${prefix}docs/">docs</a>` }] })),
  benchmark: { title: `Invented results ${language}`, description: 'Invented', lede: 'Invented lede', caution: ['Invented caution'], notice: ['Invented notice'], advice: { nano: 'Invented advice' }, interval: 'Invented interval', limits: ['Invented limit'] },
});

async function withInvented(t, status) {
  const slug = 'synthetic-speech-benchmark';
  const root = await mkdtemp(join(tmpdir(), 'site-research-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const research = join(root, 'research'), dir = join(research, 'invented-dataset');
  // Only the first study, so that the ones published later do not matter here.
  await cp(join(site, 'research', slug), join(research, slug), { recursive: true });
  await mkdir(dir);
  const save = (name, value) => writeFile(join(dir, name), JSON.stringify(value));
  await save('publication.json', { status, versions: [{ version: '1.0', date: '2027-01-02' }, { version: '1.1', date: '2027-02-03' }],
    links: [{ label: 'doi:10.0000/invented', url: 'https://doi.org/10.0000/invented' }], references: [] });
  await save('results.json', invented);
  await save('en.json', inventedText('en', ''));
  await save('fr.json', inventedText('fr', 'fr/'));
  return { root, save, publish: async (name, variables = {}) => {
    const target = join(root, name);
    await build(localesDir(), target, { SITE_RESEARCH_DIR: research, ...variables });
    return target;
  } };
}

test('a second dataset needs only its directory, and never mixes with the first', async (t) => {
  const { publish, root } = await withInvented(t, 'published');
  const both = await publish('both');
  await rm(join(root, 'research/invented-dataset'), { recursive: true });
  await publish('alone');
  const added = 'research/invented-dataset', results = 'benchmark/invented-dataset';
  const sitemap = await read(both, 'sitemap.xml');
  for (const [code, dir] of Object.entries(languages)) {
    for (const path of [added, results]) {
      const html = await page(both, dir, path);
      assert.ok(html.includes(`<link rel="canonical" href="https://usesouffle.app/${dir}${path}/">`) && html.includes(`hreflang="fr" href="https://usesouffle.app/fr/${path}/"`));
      assert.ok(sitemap.includes(`<loc>https://usesouffle.app/${dir}${path}/</loc>\n    <lastmod>2027-02-03</lastmod>`));
      const text = html.slice(html.indexOf('<main>'), html.indexOf('</main>'));
      assert.doesNotMatch(text.replace(/<[^>]*>/g, ' '), /\{\w+\}|undefined|\bNaN\b|8[,\s]692/);
      const ids = [...html.matchAll(/ id="([^"]+)"/g)].map((match) => match[1]);
      assert.equal(ids.length, new Set(ids).size, path);
      for (const [, id] of html.matchAll(/(?:aria-labelledby|href)="#?(invented-dataset-[^"]+)"/g)) assert.ok(ids.includes(id), id);
    }
    const { ranking } = loadLocales().find((locale) => locale.code === code).benchmark;
    const other = await page(both, dir, results), main = await page(both, dir, 'benchmark');
    const choice = (html) => [...html.match(/<nav class="bm-datasets.*?<\/nav>/s)[0].matchAll(/href="([^"]+)"( aria-current="page")?/g)].map(([, href, current]) => [href, Boolean(current)]);
    assert.deepEqual(choice(other), [[`/${dir}${results}/`, true], [`/${dir}benchmark/`, false]]);
    assert.deepEqual(choice(main), [[`/${dir}${results}/`, false], [`/${dir}benchmark/`, true]]);
    // What it did not measure is said, and its languages are the only ones offered.
    assert.equal(other.split(ranking.notMeasured).length, 3);
    assert.ok(!main.includes(ranking.notMeasured));
    assert.deepEqual([...other.matchAll(/data-dictation-panel="([^"]+)"( hidden)?/g)].map(([, key, hidden]) => [key, Boolean(hidden)]), [['fr', false], ['de', true]]);
    assert.equal(other.match(/<option /g).length, 2);
    assert.ok(other.includes(loadLocales().find((locale) => locale.code === code).benchmark.labels.fewer));
    assert.ok(other.includes(`href="/${dir}${added}/"`) && !other.includes('Invented notice</li><li>Invented notice'));
    // Everything else about the first dataset stays as it was.
    const without = (html) => html.replace(/<nav class="bm-datasets.*?<\/nav>\s*<p.*?<\/p>/s, '').replace(/<h3 class="t-s">[^<]*<\/h3>\s*<ul class="bm-list docs-p t-xs measure"><li><a href="[^"]*invented-dataset\/">.*?<\/ul>/s, '').replace(/\s+/g, ' ');
    for (const path of ['', 'benchmark', 'benchmark/french', 'benchmark/parakeet-vs-whisper', 'benchmark/cohere-transcribe-nano', 'research/synthetic-speech-benchmark']) {
      assert.equal(without(await page(both, dir, path)), without(await page(join(root, 'alone'), dir, path)), `${code} ${path}`);
    }
    const list = await page(both, dir, 'research');
    assert.ok(list.indexOf(`Invented study ${code}`) < list.indexOf('synthetic-speech-benchmark/'), 'the latest study comes first');
    const [article] = [...(await page(both, dir, added)).matchAll(/<script type="application\/ld\+json">(.*?)<\/script>/gs)].map((match) => JSON.parse(match[1]));
    assert.deepEqual([article.datePublished, article.dateModified, article.version, article.sameAs], ['2027-01-02', '2027-02-03', '1.1', ['https://doi.org/10.0000/invented']]);
  }
});

test('a draft leaves no trace in the site, unless it is asked for', async (t) => {
  const { publish } = await withInvented(t, 'draft');
  const hidden = await publish('hidden');
  await assert.rejects(access(join(hidden, 'research/invented-dataset')));
  for (const file of (await readdir(hidden, { recursive: true })).filter((name) => /\.(?:html|xml)$/.test(name))) assert.doesNotMatch(await read(hidden, file), /invented-dataset|Invented study/, file);
  await access(join(await publish('preview', { SITE_DRAFTS: '1' }), 'research/invented-dataset/index.html'));
});

test('an incomplete study stops the build and names the problem', async (t) => {
  const { publish, save } = await withInvented(t, 'published');
  const failure = async (expected) => assert.match(await publish('broken').then(() => '', ({ stdout, stderr }) => stdout + stderr), expected);
  await save('fr.json', { ...inventedText('fr', 'fr/'), caution: '' });
  await failure(/Study "invented-dataset": fr\.json: caution is empty/);
  await save('fr.json', inventedText('fr', 'fr/'));
  const text = inventedText('en', '');
  await save('en.json', { ...text, sections: text.sections.filter(({ id }) => id !== 'limits') });
  await save('fr.json', { ...inventedText('fr', 'fr/'), sections: inventedText('fr', 'fr/').sections.filter(({ id }) => id !== 'limits') });
  await failure(/missing sections: limits/);
});

test('a model that beats the suggested one is never shown as "not separated" by default', () => {
  const [english] = loadLocales();
  const t = { ...english.copy, benchmark: english.benchmark };
  const results = structuredClone(invented);
  assert.match(figure('accuracy:fr', t, english, { slug: 'x', results }), /<strong>Fewer errors in this test<\/strong>/);
  delete results.languages[0].rows[1].versusStart.verdict;
  assert.throws(() => figure('accuracy:fr', t, english, { slug: 'x', results }), /needs a stated verdict/);
});
