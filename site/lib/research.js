// SPDX-License-Identifier: GPL-3.0-or-later
/** Studies: one directory each in research/. See research/README.md to add one. */
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { compare, defaultCode, describe, loadLocales } from "../i18n/load.js";

// Tests build the site with extra studies through this override.
const researchDir = () => process.env.SITE_RESEARCH_DIR || fileURLToPath(new URL("../research", import.meta.url));
const read = (...path) => JSON.parse(readFileSync(join(...path), "utf8"));
/** The study behind the home page, the comparisons and /benchmark/. */
export const mainSlug = read(fileURLToPath(new URL("../src/_data/site.json", import.meta.url))).mainStudy;

// Every study answers these questions, under these addresses.
export const requiredSections = ["abstract", "method", "results", "limits", "reproduce", "interest"];

export const readResults = (slug) => read(researchDir(), slug, "results.json");

function readStudy(slug, languages) {
  const dir = join(researchDir(), slug);
  const fail = (problem) => { throw new Error(`Study "${slug}": ${problem}`); };
  if (!/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(slug)) fail("the directory name is its address, in lower-case words joined by hyphens");
  const publication = read(dir, "publication.json");
  const { status, versions } = publication;
  if (!["draft", "published"].includes(status)) fail("status must be draft or published");
  if (!versions?.length || versions.some(({ version, date }) => !version || !/^\d{4}-\d{2}-\d{2}$/.test(date))) fail("every version needs a number and a date");
  const texts = Object.fromEntries(languages.map(({ code, dir: prefix }) => {
    if (!existsSync(join(dir, `${code}.json`))) fail(`missing ${code}.json`);
    const text = read(dir, `${code}.json`);
    const problems = compare(read(dir, `${defaultCode}.json`), text, { file: `${code}.json`, dir: prefix });
    if (problems.length) fail(problems.join("\n  - "));
    return [code, text];
  }));
  const text = texts[defaultCode];
  const ids = text.sections.map(({ id }) => id);
  const missing = requiredSections.filter((id) => !ids.includes(id));
  if (missing.length) fail(`missing sections: ${missing.join(", ")}`);
  if (versions.some(({ version }) => !text.versions[version])) fail("every version needs a note in the texts");
  const results = existsSync(join(dir, "results.json")) ? readResults(slug) : null;
  if (text.benchmark && !results) fail("a study on the Benchmark needs results.json");
  return { ...publication, slug, texts, results, main: slug === mainSlug, path: `research/${slug}/`,
    benchmarkPath: text.benchmark ? slug === mainSlug ? "benchmark/" : `benchmark/${slug}/` : null,
    published: versions[0].date, current: versions.at(-1) };
}

/** Published studies, the latest first. Drafts appear only with SITE_DRAFTS. */
export function loadStudies() {
  const languages = loadLocales().filter(({ hasBenchmark }) => hasBenchmark);
  const slugs = readdirSync(researchDir(), { withFileTypes: true }).filter((entry) => entry.isDirectory()).map(({ name }) => name);
  if (!slugs.includes(mainSlug)) throw new Error(`Missing main study: ${mainSlug}`);
  return slugs.filter((slug) => process.env.SITE_DRAFTS || read(researchDir(), slug, "publication.json").status !== "draft")
    .map((slug) => readStudy(slug, languages))
    .sort((a, b) => b.published.localeCompare(a.published) || a.slug.localeCompare(b.slug));
}

const inEveryLanguage = (studies) => {
  const languages = loadLocales().filter(({ hasBenchmark }) => hasBenchmark).map(describe);
  return studies.flatMap((study) => languages.map((loc) => ({ study, loc })));
};
export const studyPages = () => inEveryLanguage(loadStudies());
export const benchmarkPages = () => inEveryLanguage(loadStudies().filter(({ benchmarkPath }) => benchmarkPath));
