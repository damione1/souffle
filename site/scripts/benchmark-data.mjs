// SPDX-License-Identifier: GPL-3.0-or-later
// Writes results.json of the synthetic speech study from its result files. Every
// result shown on the pages of this study comes from that one file. The study is
// published: a different output needs a new version, see research/README.md.
//   node scripts/benchmark-data.mjs <study 2 results> <study 1 resume.json>
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";

const [dir, firstStudy] = process.argv.slice(2);
if (!dir || !firstStudy) throw new Error("usage: benchmark-data.mjs <study 2 results directory> <study 1 resume.json>");

const sources = {};
const read = (path) => {
  const text = readFileSync(path);
  sources[basename(path)] = createHash("sha256").update(text).digest("hex");
  return JSON.parse(text);
};
const [precision, secondary, described, errors, live, rewriting] =
  ["precision", "secondaires", "precision-descriptions", "precision-erreurs", "dictee", "reecriture"]
    .map((name) => read(join(dir, `resultats-${name}.json`)));
const latency = read(firstStudy).modeles;

// Fixed display order. Names and download sizes as in the app catalogue.
const models = [
  { key: "nano", name: "Cohere Transcribe 2.0 Nano", megabytes: 519 },
  { key: "parakeet-ultra", name: "Parakeet Ultra", megabytes: 632 },
  { key: "parakeet-v3-nouveau", name: "Parakeet TDT 0.6B v3", megabytes: 672, deprecated: true },
  { key: "gigaam", name: "GigaAM v4", megabytes: 278, live: true },
  { key: "whisper-turbo", name: "Whisper Large V3 Turbo", megabytes: 1620 },
  { key: "whisper-q5", name: "Whisper Large V3 Turbo Q5", megabytes: 574 },
  { key: "kyutai-1b", name: "Kyutai STT 1B FR/EN", megabytes: 2400, live: true },
  { key: "kyutai-2.6b-en", name: "Kyutai STT 2.6B EN", megabytes: 5620, live: true },
];
const order = ["en", "fr", "de", "es", "it", "pt-BR", "nl", "pl", "uk", "ru"];
// A person who speaks the language read the sentences and heard the clips.
const reviewed = new Set(["en", "fr"]);
const references = ["whisper-turbo", "parakeet-ultra"];
// The frozen script writes the short word "à égalité" for "not worse by 2 points or more".
const verdicts = { "à égalité": "within-margin" };

const gap = (value) => value && { gap: value.ecart, low: value.bas, high: value.haut };
const range = (value) => value && { min: value.min, max: value.max, runs: value.n };
const pick = (object, map) => Object.fromEntries(references.filter((key) => object?.[key]).map((key) => [key, map(object[key])]));

const languages = order.map((code) => {
  const { taux, decision, textes_longs_erreurs_et_mots: long } = precision.langues[code];
  const extra = secondary.langues[code];
  const spelled = errors.apres_relecture[code].sures.taux;
  if (!verdicts[decision.conclusion]) throw new Error(`${code}: unexpected conclusion ${decision.conclusion}`);
  if (decision.choix !== decision.depart || decision.fragile || decision.veto.length) throw new Error(`${code}: the pages assume that the starting model stays`);
  const rows = models.filter(({ key }) => taux.principale[key]).map(({ key }) => {
    const main = taux.principale[key];
    const versus = decision.ecarts_rivaux_moins_depart[key];
    const variant = described.variantes[code][key];
    return {
      key, rate: main.taux, low: main.bas, high: main.haut, errors: main.erreurs, words: main.mots,
      strict: taux.stricte[key].taux, noNumbers: taux["sans nombres"][key].taux,
      noFlagged: taux["sans sons signalés"][key].taux, spelled: spelled[key],
      versusStart: versus ? { ...gap(versus), p: versus.p_corrigee, more: versus.p_corrigee < 0.05 && versus.ecart > 0 } : null,
      quiet: gap(variant.bas.moins_propre), noise: gap(variant.bruit.moins_propre),
      long: Object.values(long[key]),
    };
  });
  return {
    code, start: decision.depart, verdict: verdicts[decision.conclusion], reviewed: reviewed.has(code), rows,
    versus: pick(decision.ecarts_depart_moins_reperes, gap),
    secondary: {
      onePoint: extra.B1.tient_a_1_point,
      ratio: pick(extra.B2, (value) => ({ ratio: value.rapport, low: value.bas, high: value.haut })),
      corrected: Object.values(extra.B3).every((value) => value.passe),
      oneByOne: extra.B5.pareil, unflagged: extra.B6.pareil,
      signs: pick(extra.B7, (value) => ({ more: value.n1_depart_plus_de_fautes, fewer: value.n2_repere_plus_de_fautes, p: value.p })),
      noNames: pick(extra.B8.ecarts, gap),
      voices: Object.entries(extra.B4).map(([voice, value]) => ({ voice, words: value.mots, errors: value.fautes })),
    },
  };
});

const wait = models.map(({ key }) => {
  const { mediane, p95, mesures } = latency[key].attente_apres_la_parole_ms;
  return { key, median: mediane, p95, count: mesures };
});
// Ranges only: the memory of one model depends on the launch, so a middle value would mislead.
const memory = models.map(({ key }) => ({
  key, short: range(live.conditions["35s"].modeles[key].pic), long: range(live.conditions["609s"].modeles[key].pic),
}));
const found = errors.exploratoire;
const endWords = models.map(({ key }) => ({
  key, sentences: found.par_modele[key].phrases, errors: found.par_modele[key].erreurs,
  added: found.phrases_avec_mots_ajoutes_a_la_fin[key]?.propre ?? 0,
  addedErrors: found.par_modele[key]["erreurs de ces mots ajoutés"] ?? 0,
}));
const autoLanguage = Object.entries(described.langue).map(([key, byCode]) => ({
  key, languages: Object.fromEntries(order.filter((code) => byCode[code]).map((code) => {
    const { auto, imposee, auto_moins_imposee: change } = byCode[code].toutes;
    return [code, { auto: auto.taux, set: imposee.taux, ...gap(change) }];
  })),
}));
const app = (label) => range(rewriting.app[label]["app pic avec réécriture"]);
const states = Object.entries(rewriting.etats);
const count = (duration, state) => {
  const runs = states.filter(([label]) => label.startsWith(duration) && label.endsWith("allumée")).flatMap(([, list]) => list);
  return { done: runs.filter(([value]) => value === state).length, runs: runs.length };
};
const rewrite = {
  app: ["whisper-turbo", "nano"].map((key) => ({ key, off: app(`35s ${key} éteinte`), on: app(`35s ${key} allumée`) })),
  ollama: { footprint: range(rewriting.ollama["allumée"]["pic, empreinte"]), rss: range(rewriting.ollama["allumée"]["pic, RSS"]) },
  released: { footprint: range(rewriting.ollama_libere.empreinte), rss: range(rewriting.ollama_libere.rss) },
  short: count("35s", "changed"), long: count("609s", "changed"),
};

const empty = (prefix, key) => Object.values(described.vides).reduce((sum, value) =>
  sum + Object.entries(value).filter(([name]) => name.startsWith(prefix)).reduce((total, [, byModel]) =>
    total + (key ? byModel[key] ?? 0 : Object.values(byModel).reduce((a, b) => a + b, 0)), 0), 0);
const outputs = (prefix) => Object.values(described.vides).reduce((sum, value) =>
  sum + Object.entries(value).filter(([name]) => name.startsWith(prefix)).reduce((total, [name, byModel]) =>
    total + Object.keys(byModel).length * Number(name.split("_")[1]), 0), 0);
const quiet = languages.flatMap(({ rows }) => rows.filter(({ key }) => key.startsWith("whisper")).map((row) => row.quiet.gap));
const quietOthers = languages.flatMap(({ rows }) => rows.filter(({ key }) => !key.startsWith("whisper")).map((row) => row.quiet.gap));
const byLanguage = Object.fromEntries(languages.map((language) => [language.code, language]));
const of = (list, key) => list.find((entry) => entry.key === key);
const whole = (value) => ({ value, digits: 0 });
const seconds = (key, digits) => ({ value: of(wait, key).median / 1000, digits });
const points = (value, digits = 2) => ({ value, digits });

// Numbers quoted inside sentences, as {name}.
const facts = {
  languages: whole(languages.length),
  sentences: whole(precision.langues.en.taux.principale["whisper-turbo"].phrases),
  clips: whole(languages.length * Number(Object.keys(described.vides.en).find((name) => name.startsWith("propre")).split("_")[1])),
  outputsClean: whole(outputs("propre")), emptyClean: whole(empty("propre")),
  outputsVariants: whole(outputs("bas") + outputs("bruit")), emptyVariants: whole(empty("bas") + empty("bruit")),
  emptyTurbo: whole(empty("bas", "whisper-turbo") + empty("bruit", "whisper-turbo")),
  emptyQ5: whole(empty("bas", "whisper-q5") + empty("bruit", "whisper-q5")),
  waitFast: seconds("nano", 1), waitNano: seconds("nano", 2), waitUltra: seconds("parakeet-ultra", 2),
  waitKyutai: seconds("kyutai-1b", 1), waitTurbo: seconds("whisper-turbo", 1), waitQ5: seconds("whisper-q5", 1), waitKyutaiLarge: seconds("kyutai-2.6b-en", 1),
  waitCount: whole(of(wait, "nano").count), waitCountSmall: whole(of(wait, "gigaam").count),
  highestBound: points(Math.max(...languages.flatMap(({ versus }) => Object.values(versus).map(({ high }) => high)))),
  ukrainianGap: points(-byLanguage.uk.versus["whisper-turbo"].gap, 1),
  quietMin: points(Math.min(...quiet), 1), quietMax: points(Math.max(...quiet), 1), quietOthersMax: points(Math.max(...quietOthers)),
  memoryNanoMin: whole(of(memory, "nano").long.min), memoryNanoMax: whole(of(memory, "nano").long.max),
  memoryQ5Min: whole(of(memory, "whisper-q5").long.min), memoryQ5Max: whole(of(memory, "whisper-q5").long.max),
  memoryTurboMin: whole(of(memory, "whisper-turbo").long.min), memoryTurboMax: whole(of(memory, "whisper-turbo").long.max),
  endNano: whole(of(endWords, "nano").added), endNanoOf: whole(of(endWords, "nano").sentences),
  autoNanoMax: points(Math.max(...Object.values(of(autoLanguage, "nano").languages).map(({ gap: value }) => value))),
  strictGigaam: points(of(byLanguage.ru.rows, "gigaam").strict, 1), strictParakeet: points(of(byLanguage.ru.rows, "parakeet-v3-nouveau").strict),
  rewriteShortDone: whole(rewrite.short.done), rewriteShortRuns: whole(rewrite.short.runs),
  rewriteLongDone: whole(rewrite.long.done), rewriteLongRuns: whole(rewrite.long.runs),
  ollamaMin: whole(rewrite.ollama.footprint.min), ollamaMax: whole(rewrite.ollama.footprint.max),
  ollamaRssMin: whole(rewrite.ollama.rss.min), ollamaRssMax: whole(rewrite.ollama.rss.max),
};

const file = new URL("../research/synthetic-speech-benchmark/results.json", import.meta.url);
writeFileSync(file, `${JSON.stringify({ sources, models, facts, languages, wait, memory, endWords, autoLanguage, rewrite }, null, 1)}\n`);
