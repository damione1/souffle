// SPDX-License-Identifier: GPL-3.0-or-later
// Checks that the site names the app's interface exactly as the app does.
//
// app-labels.json lists every interface label the English copy quotes, with
// the gettext entry or native string it comes from. A label is looked for:
//   - at each of its "paths";
//   - everywhere, when it is specific enough (several words, not a heading);
//   - in "Settings → …" chains, docs-tab lines, <em>, <strong>, table heads and
//     homepage mocks, where text that matches no label must be waived with a
//     reason.
// "verbatim" marks text that no language translates.
// "heading" marks labels the app shows in capitals: their case is free.
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { leaves } from "./load.js";

const root = dirname(fileURLToPath(import.meta.url));
// Overridden by tests only.
const appDir = () => process.env.SITE_APP_DIR || join(root, "../../app");

export const readLabels = () => JSON.parse(readFileSync(join(root, "app-labels.json"), "utf8"));

/** Reads a .po file into a map of "msgctxt\0msgid" to its msgstr list. */
export function parsePo(text) {
  const entries = new Map();
  for (const block of text.split(/\n\s*\n/)) {
    const fields = {};
    let field;
    for (const line of block.split("\n")) {
      const [, name, quoted] = line.match(/^(?:(msg[a-z_]+(?:\[\d+\])?)\s+)?(".*")\s*$/) || [];
      if (!quoted) continue;
      if (name) { field = name; fields[field] = ""; }
      fields[field] += JSON.parse(quoted);
    }
    if (!("msgid" in fields)) continue;
    const forms = Object.keys(fields).filter((name) => name.startsWith("msgstr")).map((name) => fields[name]);
    entries.set(`${fields.msgctxt ?? ""}\0${fields.msgid}`, /^#,.*\bfuzzy\b/m.test(block) ? [""] : forms);
  }
  return entries;
}

function nativeForms(label, code) {
  const table = join(appDir(), "src/i18n", `${code}.rs`);
  if (existsSync(table)) {
    const found = readFileSync(table, "utf8").match(new RegExp(`\\b${label.field}:\\s*("(?:[^"\\\\]|\\\\.)*")`));
    return found ? [JSON.parse(found[1])] : [""];
  }
  const literal = { en: label.en, fr: label.fr }[code];
  if (!literal) return [""];
  return readFileSync(join(appDir(), label.source), "utf8").includes(JSON.stringify(literal)) ? [literal] : [""];
}

/** The labels as the app shows them in one language, with what it lacks. */
export function appLabels(code, { labels } = readLabels()) {
  const file = join(appDir(), "souffle-slint/lang", code, "LC_MESSAGES/souffle-slint.po");
  if (!existsSync(file)) return { labels: [], problems: [`the app has no translation file at ${file}`] };
  const po = parsePo(readFileSync(file, "utf8"));
  const problems = [];
  const resolved = labels.map((label) => {
    const forms = label.field ? nativeForms(label, code)
      : [label.msgid].flat().map((msgid) => po.get(`${label.msgctxt}\0${msgid}`)).find(Boolean) ?? [""];
    if (forms.some((form) => !form)) {
      problems.push(`the app has no text for "${label.en}" (${label.field ? `native string ${label.field}` : `${label.msgctxt}: ${[label.msgid].flat()[0]}`})`);
    }
    return { ...label, forms };
  });
  return { labels: resolved, problems };
}

const escaped = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const pattern = (form, heading, whole) => {
  const body = form.split(/\{n?\}/).map(escaped).join(".+?");
  return new RegExp(whole ? `^${body}$` : `(?<![\\p{L}\\p{N}])${body}(?![\\p{L}\\p{N}])`, heading ? "iu" : "u");
};
const cites = (text, forms, heading, whole = false) => forms.some((form) => form && pattern(form, heading, whole).test(text));
const emphasis = (value) => [...value.matchAll(/<(em|strong)>(.*?)<\/\1>/g)].map((match) => match[2]);
const under = (path, prefixes) => prefixes.some((prefix) => path === prefix || path.startsWith(`${prefix}.`));

/** Every text of a language as path to string, e.g. "docs.sections.2.h". */
export const texts = ({ copy, docs, guides, contact }) => new Map([...leaves({ copy, docs, guides, contact })]
  .filter(([, value]) => typeof value === "string").map(([path, value]) => [path, value]));

function readChain(text, labels, separator, first) {
  const chain = [];
  let rest = text;
  let isFirst = first;
  do {
    const next = labels.filter((label) => (label.msgctxt === "SettingsTabBar") === isFirst
      && label.forms.some((form) => (label.heading ? rest.toLowerCase().startsWith(form.toLowerCase()) : rest.startsWith(form))))
      .sort((a, b) => b.forms[0].length - a.forms[0].length || (b.heading ?? 0) - (a.heading ?? 0))[0];
    if (!next) return null;
    chain.push(next);
    rest = rest.slice(next.forms[0].length);
    isFirst = false;
    if (!rest.startsWith(separator)) return chain;
    rest = rest.slice(separator.length);
  } while (rest);
  return chain;
}

function chains(text, labels) {
  const settings = labels.find(({ en }) => en === "Settings").forms[0];
  const found = text.split(`${settings} → `).slice(1).map((rest) => [rest, readChain(rest, labels, " → ", true)]);
  for (const [, tab] of text.matchAll(/<span class="docs-tab">(.*?)<\/span>/g)) found.push([tab, readChain(tab, labels, " › ", true)]);
  return found;
}

/**
 * Compares the texts of one language with the labels the app shows in it.
 * Returns the problems, and how often each English label is quoted.
 */
export function checkLabels({ code, english, localized, config = readLabels() }) {
  const app = appLabels(code, config);
  const problems = [...app.problems];
  const quoted = new Map(config.labels.map(({ en, msgctxt }) => [`${en} (${msgctxt ?? "native"})`, 0]));
  if (!app.labels.length) return { problems, quoted };
  const source = config.labels.map((label) => ({ ...label, forms: [label.en] }));
  const shown = (label) => app.labels[source.indexOf(label)];
  const same = (label, text) => cites(text, label.forms, label.heading, true);
  const waived = (path, text) => config.emphasis.some((entry) => entry.text === text && (!entry.paths || under(path, entry.paths)));

  for (const [path, text] of english) {
    const target = localized.get(path) ?? "";
    const expected = new Set(source.filter((label) => {
      if (label.paths?.includes(path)) {
        if (!cites(text, label.forms, label.heading)) problems.push(`app-labels.json: "${label.en}" is not in the English ${path}`);
        return true;
      }
      return !label.heading && /[^\p{L}…]/u.test(label.en) && cites(text, label.forms, false);
    }));
    const sourceMarks = emphasis(text);
    const marked = sourceMarks.filter((mark) => !mark.startsWith("Settings → "));
    if (path.startsWith("copy.mock.") && !under(path, config.demo) && !expected.size) marked.push(text);
    if (text.includes('class="docs-tab"') && !expected.size) marked.push(text.split("<br>")[0]);
    for (const mark of marked) {
      const found = source.filter((label) => same(label, mark));
      const known = found.filter((label) => expected.has(label));
      const names = new Set(found.map((label) => shown(label).forms[0].toLowerCase()));
      if (known.length) continue;
      if (names.size === 1) expected.add(found[0]);
      else if (names.size) problems.push(`app-labels.json: "${mark}" in ${path} matches several labels, give one of them this path`);
      else if (!waived(path, mark)) problems.push(`app-labels.json: "${mark}" in ${path} is neither a label nor waived`);
    }
    for (const entry of [...config.verbatim, ...config.emphasis.filter((waiver) => waiver.verbatim)]) {
      if ((!entry.paths || entry.paths.includes(path)) && text.includes(entry.text) && !target.includes(entry.text)) {
        problems.push(`${path}: "${entry.text}" stays as it is in every language. ${entry.reason}`);
      }
    }
    for (const label of expected) {
      quoted.set(`${label.en} (${label.msgctxt ?? "native"})`, quoted.get(`${label.en} (${label.msgctxt ?? "native"})`) + 1);
      const { forms, heading } = shown(label);
      const quotedExactly = sourceMarks.some((mark) => same(label, mark));
      const matches = quotedExactly
        ? emphasis(target).some((mark) => cites(mark, forms, heading, true))
        : cites(target, forms, heading, same(label, text));
      if (forms.every(Boolean) && !matches) {
        problems.push(`${path}: the app says "${forms.join('" or "')}" for "${label.en}", the site says "${target.length > 160 ? `${target.slice(0, 160)}…` : target}"`);
      }
    }

    const wanted = chains(text, source);
    const written = chains(target, app.labels);
    for (const [index, [rest, chain]] of wanted.entries()) {
      if (!chain) { problems.push(`app-labels.json: unknown setting in ${path}: "${rest.slice(0, 60)}"`); continue; }
      for (const label of chain) quoted.set(`${label.en} (${label.msgctxt ?? "native"})`, quoted.get(`${label.en} (${label.msgctxt ?? "native"})`) + 1);
      const names = (list) => list?.map((label) => label.forms[0].toLowerCase()).join(" → ");
      if (names(chain.map(shown)) !== names(written[index]?.[1])) {
        problems.push(`${path}: "${chain.map(({ en }) => en).join(" → ")}" must read "${chain.map((label) => shown(label).forms[0]).join(" → ")}"`);
      }
    }
  }
  return { problems, quoted };
}

/**
 * One-word labels that also are ordinary words: their capitalised uses in the
 * middle of an English sentence that no path covers.
 */
export function unlistedUses(english, config = readLabels()) {
  const uses = [];
  const phrases = config.labels.filter(({ en }) => /[^\p{L}…]/u.test(en)).map(({ en }) => pattern(en, true).source);
  for (const [path, raw] of english) {
    if (path.startsWith("copy.mock.")) continue;
    const text = raw.replace(/<(em|strong)>.*?<\/\1>|<span class="docs-tab">.*?<\/span>|<code>.*?<\/code>|Settings(?: → [^<.,;:)]*)+/g, "")
      .replace(new RegExp(phrases.join("|"), "giu"), "");
    for (const word of new Set(config.labels.filter(({ en }) => /^\p{L}+$/u.test(en)).map(({ en }) => en[0] + en.slice(1).toLowerCase()))) {
      if (!new RegExp(`[\\p{Ll},:;(] ?${word}(?!\\p{L})`, "u").test(text)) continue;
      if (config.labels.some(({ en, paths }) => en.toLowerCase() === word.toLowerCase() && paths?.includes(path))) continue;
      if (config.ignored.some((entry) => entry.text === word && under(path, entry.paths))) continue;
      uses.push(`${path}: "${word}"`);
    }
  }
  return uses;
}
