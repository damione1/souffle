// SPDX-License-Identifier: GPL-3.0-or-later
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import registry, { defaultCode } from "./registry.js";

export { defaultCode };

const root = dirname(fileURLToPath(import.meta.url));
// Tests build the site from fixture languages through this override.
export const localesDir = () => process.env.SITE_LOCALES_DIR || join(root, "locales");
export const requiredFiles = ["copy.json", "docs.json", "guides.json", "contact.json", "pages.json"];
// The Benchmark and Research pages exist only in the languages that have both files.
export const benchmarkFile = "benchmark.json";
export const researchFile = "research.json";

// Values the templates or scripts act on: identical in every language.
const structuralKeys = new Set(["id", "icon", "mock", "kind", "who", "colour", "presence", "figure"]);

export const readCatalogue = () => JSON.parse(readFileSync(join(root, "guides.json"), "utf8"));

/** Yields every leaf as [path, value, key]. */
export function* leaves(value, path = "", key = "") {
  if (value !== null && typeof value === "object") {
    const entries = Object.entries(value);
    if (!entries.length) yield [path, value, key];
    for (const [name, child] of entries) yield* leaves(child, path ? `${path}.${name}` : name, name);
  } else {
    yield [path, value, key];
  }
}

const matches = (text, pattern) => [...text.matchAll(pattern)].map((match) => match[1]).sort();
const tags = (text) => matches(text, /<(\/?[a-z][a-z0-9]*)/gi).join(" ");
const codes = (text) => matches(text, /<code>(.*?)<\/code>/gs).join("\n");
const links = (text) => matches(text, /href="([^"]*)"/g);
const names = (text) => [...new Set(matches(text, /\{(\w+)\}/g))].join(" ");
const localLinks = (text, dir) => links(text).map((href) => href.replace(/^\//, () => `/${dir}`)).sort();
const commands = (text) => text.split("\n").filter((line) => !line.startsWith("#")).join("\n");

/** Compares one language file with the English reference; returns the problems. */
export function compare(reference, candidate, { file, dir = "" }) {
  const problems = [];
  const expected = new Map([...leaves(reference)].map((leaf) => [leaf[0], leaf]));
  const actual = new Map([...leaves(candidate)].map((leaf) => [leaf[0], leaf]));
  for (const [path, [, value, key]] of expected) {
    if (!actual.has(path)) { problems.push(`${file}: missing ${path}`); continue; }
    const text = actual.get(path)[1];
    if (typeof value !== typeof text) problems.push(`${file}: ${path} must be a ${typeof value}`);
    else if (typeof value !== "string" || structuralKeys.has(key)) {
      if (JSON.stringify(value) !== JSON.stringify(text)) problems.push(`${file}: ${path} must stay ${JSON.stringify(value)}`);
    } else if (value.trim() && !text.trim()) problems.push(`${file}: ${path} is empty`);
    else if (key === "code") {
      if (commands(value) !== commands(text)) problems.push(`${file}: ${path} may only translate its # comment lines`);
    } else {
      if (tags(value) !== tags(text)) problems.push(`${file}: ${path} must keep the HTML tags of the English copy`);
      if (names(value) !== names(text)) problems.push(`${file}: ${path} must keep the {names} of the English copy`);
      if (codes(value) !== codes(text)) problems.push(`${file}: ${path} must keep the <code> contents of the English copy`);
      if (localLinks(value, dir).join("\n") !== links(text).join("\n")) problems.push(`${file}: ${path} must keep the links of the English copy${dir ? `, with internal ones under /${dir}` : ""}`);
    }
    if (typeof text === "string" && text.includes("\u2014")) problems.push(`${file}: ${path} contains an em-dash`);
  }
  for (const path of actual.keys()) if (!expected.has(path)) problems.push(`${file}: unexpected ${path}`);
  return problems;
}

function readLocale(dir, code) {
  const read = {};
  const optional = [benchmarkFile, researchFile].filter((file) => existsSync(join(dir, code, file)));
  if (optional.length === 1) throw new Error(`Language "${code}": ${benchmarkFile} and ${researchFile} go together`);
  for (const file of [...requiredFiles, ...optional]) {
    try { read[file] = JSON.parse(readFileSync(join(dir, code, file), "utf8")); }
    catch (error) { throw new Error(`Language "${code}": cannot read ${file}: ${error.message}`); }
  }
  return read;
}

/**
 * Active languages in registry order, each with its texts. A directory that is
 * unknown, incomplete or out of step with English stops the build.
 */
export function loadLocales(dir = localesDir()) {
  const present = readdirSync(dir).filter((name) => statSync(join(dir, name)).isDirectory());
  for (const name of present) {
    if (!registry.some(({ code }) => code === name)) {
      throw new Error(`Unknown language directory "${name}": expected one of ${registry.map(({ code }) => code).join(", ")} (exact case)`);
    }
  }
  const active = registry.filter(({ code }) => present.includes(code));
  for (const { code } of active) {
    const files = readdirSync(join(dir, code));
    const missing = requiredFiles.filter((file) => !files.includes(file));
    if (missing.length) throw new Error(`Language "${code}" is incomplete: missing ${missing.join(", ")}`);
  }
  if (active[0]?.code !== defaultCode) throw new Error(`The ${defaultCode} reference is missing`);

  const reference = readLocale(dir, defaultCode);
  return active.map((language) => {
    const files = language.code === defaultCode ? reference : readLocale(dir, language.code);
    if (files[benchmarkFile] && !reference[benchmarkFile]) throw new Error(`Language "${language.code}": ${benchmarkFile} needs an English reference`);
    const problems = Object.keys(files).flatMap((file) =>
      compare(reference[file], files[file], { file, dir: language.dir }));
    if (problems.length) {
      const shown = problems.slice(0, 40).map((problem) => `  - ${problem}`).join("\n");
      throw new Error(`Language "${language.code}" is incomplete or invalid (${problems.length} problem(s)):\n${shown}`);
    }
    const ogFile = join(dir, language.code, "og.png");
    const hasOgImage = existsSync(ogFile);
    return {
      ...language,
      ogFile: hasOgImage ? ogFile : null,
      ogImage: `/og-${hasOgImage ? language.code : defaultCode}.png`,
      ogImageAlt: (hasOgImage ? files : reference)["copy.json"].meta.imageAlt,
      copy: files["copy.json"],
      docs: files["docs.json"],
      guides: files["guides.json"],
      contact: files["contact.json"],
      pages: files["pages.json"],
      benchmark: files[benchmarkFile],
      research: files[researchFile],
      hasBenchmark: Boolean(files[benchmarkFile]),
    };
  });
}

/** The metadata templates need, without the texts. */
export const describe = ({ copy, docs, guides, contact, pages, benchmark, research, ogFile, ...language }) => language;
