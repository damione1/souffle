// SPDX-License-Identifier: GPL-3.0-or-later
// Writes results.json of the FLEURS study from its result files and raw texts.
//   python3 -B scripts/fleurs-exploratory.py <FLEURS results directory> <single piece results directory> > exploratory.json
//   node scripts/fleurs-data.mjs <FLEURS results directory> <single piece results directory> exploratory.json
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";

const [dir, singleDir, exploratoryFile] = process.argv.slice(2);
if (!exploratoryFile) throw new Error("usage: fleurs-data.mjs <FLEURS results directory> <single piece results directory> <exploratory.json>");

const sources = {};
const read = (path) => {
  const text = readFileSync(join(dir, path));
  sources[basename(path)] = createHash("sha256").update(text).digest("hex");
  return text.toString("utf8");
};
const main = JSON.parse(read("resultats.json"));
const original = JSON.parse(read("resultats-niveau-brut.json"));
const described = JSON.parse(read("description-jeu.json"));
const prepared = JSON.parse(read("sons-prepares.json"));
const lines = (path) => read(path).trim().split("\n").map((line) => JSON.parse(line));
const { main: exploratory, singlePiece: counted, rules: rescored, parentheses } = JSON.parse(readFileSync(exploratoryFile, "utf8"));
const singleText = readFileSync(join(singleDir, "resultats.json"));
sources["single-piece/resultats.json"] = createHash("sha256").update(singleText).digest("hex");
sources["single-piece/brut/principal.jsonl"] = createHash("sha256").update(readFileSync(join(singleDir, "brut/principal.jsonl"))).digest("hex");
const single = JSON.parse(singleText);
const first = JSON.parse(readFileSync(new URL("../research/synthetic-speech-benchmark/results.json", import.meta.url), "utf8"));
const raw = lines("brut/principal.jsonl");
const rawOriginal = lines("brut/niveau-brut.jsonl");

const models = [
  { key: "nano", name: "Cohere Transcribe 2.0 Nano" },
  { key: "parakeet-ultra", name: "Parakeet Ultra" },
  { key: "parakeet-v3-nouveau", name: "Parakeet TDT 0.6B v3", deprecated: true },
  { key: "gigaam", name: "GigaAM v4" },
  { key: "whisper-turbo", name: "Whisper Large V3 Turbo" },
  { key: "whisper-q5", name: "Whisper Large V3 Turbo Q5" },
  { key: "kyutai-1b", name: "Kyutai STT 1B FR/EN" },
  { key: "kyutai-2.6b-en", name: "Kyutai STT 2.6B EN" },
];
const order = ["en", "fr", "de", "es", "it", "pt-BR", "nl", "pl", "uk", "ru"];
const references = ["whisper-turbo", "parakeet-ultra"];
const gap = (value) => ({ gap: value.ecart, low: value.bas, high: value.haut });

// Describes the interval. The rule set in advance is the "accord" checked below.
const verdict = ({ ecart, bas, haut, p_corrigee: p }) => bas <= 0 && haut >= 0 || p >= 0.05 ? "notSeparated" : ecart < 0 ? "fewer" : ecart < 1 ? "slightlyMore" : "more";

const languages = order.map((code) => {
  const { taux, lecture, mots_en_trop_a_la_fin_pct: end, phrases_a_nombres: withNumbers } = main.langues[code];
  if (lecture.cas !== "accord" || lecture.ouvre_une_revision || lecture.nettement_meilleurs.length || lecture.fragiles.length) throw new Error(`${code}: the page assumes that the suggested model stays`);
  const start = lecture.modele_conseille;
  const rows = models.filter(({ key }) => taux.principale[key]).map(({ key }) => {
    const { taux: rate, bas: low, haut: high, erreurs: errors, mots: words } = taux.principale[key];
    const versus = lecture.rivaux_moins_conseille[key];
    return {
      key, rate, low, high, errors, words, strict: taux.stricte[key].taux, noNumbers: taux["sans nombres"][key].taux,
      noDoubtful: taux["sans références douteuses"][key].taux, end: end[key],
      versusStart: versus ? { ...gap(versus), p: versus.p_corrigee, verdict: verdict(versus) } : null,
    };
  });
  const { sons: clips, phrases: sentences, duree } = described[code];
  const flagged = main.langues[code].references_douteuses.length;
  return {
    code, start, rows, clips, sentences, hours: duree.total_h, withNumbers, flagged,
    closest: rows.filter(({ key }) => key !== start).reduce((best, row) => row.rate < best.rate ? row : best).key,
    versus: Object.fromEntries(references.filter((key) => lecture.conseille_moins_reperes[key]).map((key) => [key, gap(lecture.conseille_moins_reperes[key])])),
  };
});

const sets = { all: "tous", quiet: "sous -45 dB", louder: "-45 dB et plus" };
const level = ["en", "fr"].map((code) => ({
  code, sets: Object.entries(sets).map(([set, name]) => ({
    set, clips: original[code].nano[name].origine.sons,
    rows: ["nano", "parakeet-ultra", "whisper-turbo"].map((key) => {
      const { origine, remonte, origine_moins_remonte: change, vides_origine_pct: empty } = original[code][key][name];
      return { key, raised: remonte.taux, original: origine.taux, empty, ...gap(change) };
    }),
  })),
}));

for (const { code, rows } of languages) {
  for (const { key, errors, words } of rows) {
    const found = exploratory[code][key];
    if (found.errors !== errors || found.words !== words) throw new Error(`${code} ${key}: the exploratory counts do not match the main result`);
  }
}
const withoutEnd = (code, key) => {
  const { errors, words, endWords } = exploratory[code][key];
  return 100 * (errors - endWords) / words;
};
// Exploratory: Whisper Large V3 Turbo minus the suggested model, with and without the words added at the end.
const end = languages.map(({ code, start, rows }) => ({
  code, start, turbo: rows.find(({ key }) => key === "whisper-turbo").end, suggested: rows.find(({ key }) => key === start).end,
  gap: rows.find(({ key }) => key === "whisper-turbo").versusStart.gap, gapWithoutEnd: withoutEnd(code, "whisper-turbo") - withoutEnd(code, start),
}));
// The first study, copied as published, for the table that sets both side by side.
const sideBySide = languages.map(({ code, start, rows, versus }) => {
  const before = first.languages.find((language) => language.code === code);
  if (before.start !== start) throw new Error(`${code}: the two studies start from different models`);
  const rate = (list) => list.find(({ key }) => key === start).rate;
  return { code, start, synthetic: { rate: rate(before.rows), versus: before.versus["whisper-turbo"] }, real: { rate: rate(rows), versus: versus["whisper-turbo"] } };
});

// Planned secondary analyses. A pair is stored in one direction only.
const pair = (code, one, other, rule) => {
  const pairs = main.langues[code].toutes_les_paires_secondaire;
  const direct = pairs[`${one} moins ${other}`], reverse = pairs[`${other} moins ${one}`];
  if (direct) return gap(direct[rule]);
  const { ecart, bas, haut } = reverse[rule];
  return { gap: -ecart, low: -haut, high: -bas };
};
const strictGaps = languages.map(({ code, start }) => ({
  code, start, versus: Object.fromEntries(references.filter((key) => key !== start).map((key) => [key, pair(code, key, start, "stricte")])),
  turboUltra: pair(code, "whisper-turbo", "parakeet-ultra", "principale"),
}));
// FLEURS has enough recordings of both men and women in these languages only.
const gender = ["en", "fr", "es", "pl", "ru"].map((code) => ({
  code, rows: languages.find((language) => language.code === code).rows.map(({ key }) => ({
    key, men: main.langues[code].par_genre.MALE[key].taux, women: main.langues[code].par_genre.FEMALE[key].taux,
  })),
}));

// French only, exploratory: the same recordings decoded piece by piece, then in a single piece.
// The adapted rule was added after the results. The common rule is computed again next to it, as a check.
const scorings = { main: single.regles.fleurs.principal, common: single.regles.courante.principal, adapted: { ...rescored.adapted, entre_modeles: rescored.adapted.pairs } };
const rules = Object.keys(scorings);
const compared = Object.keys(counted);
const singlePiece = {
  models: rules.flatMap((rule) => compared.map((key) => {
    const { avec, sans, sans_moins_avec: change, ameliores: better, degrades: worse } = scorings[rule][key];
    if (rule === "main" && (avec.erreurs !== counted[key].pieces || sans.erreurs !== counted[key].single || sans.mots !== counted[key].words)) throw new Error(`${key}: the single piece counts do not match`);
    if (rule === "common" && (avec.erreurs !== rescored.common[key].avec.erreurs || sans.erreurs !== rescored.common[key].sans.erreurs || change.bas !== rescored.common[key].sans_moins_avec.bas)) throw new Error(`${key}: the common rule is not reproduced`);
    if (change.haut >= -1 || change.p_corrigee >= 0.05) throw new Error(`${key}: the page says that the whole interval passes 1 point`);
    return { rule, key, pieces: avec.taux, single: sans.taux, ...gap(change), better, worse };
  })),
  pairs: [["nano", "parakeet-ultra"], ["nano", "whisper-turbo"], ["parakeet-ultra", "whisper-turbo"]].flatMap(([one, other]) => rules.map((rule) => {
    const { avec, sans } = scorings[rule].entre_modeles[`${one} moins ${other}`];
    return { rule, one, other, pieces: gap(avec), single: gap(sans) };
  })),
};

// Error rates that the labs publish on FLEURS, copied by hand from their model cards. Each lab counts in its own way.
const { rates: labs } = JSON.parse(readFileSync(new URL("fleurs-published.json", import.meta.url), "utf8"));
const published = languages.flatMap(({ code, rows }) => Object.keys(labs).filter((key) => labs[key][code]).map((key) => ({ code, key, here: rows.find((row) => row.key === key).rate, ...labs[key][code] })));
const labGaps = published.flatMap(({ code, key, here, ...others }) => Object.values(others).map((rate) => here - rate));
if (Math.min(...labGaps) <= 0) throw new Error("the page says that every rate is higher here than in the model cards");
for (const { code, here, cohere } of published.filter(({ key }) => key === "nano")) {
  const ultra = published.find((row) => row.code === code && row.key === "parakeet-ultra");
  if (here >= ultra.here || cohere >= ultra.cohere) throw new Error(`${code}: the page says that Nano has the lower rate in both`);
}

const byLanguage = Object.fromEntries(languages.map((language) => [language.code, language]));
const whole = (value) => ({ value, digits: 0 });
const points = (value, digits = 2) => ({ value, digits });
const strictFrench = strictGaps.find(({ code }) => code === "fr").versus["parakeet-ultra"];
if (strictFrench.low <= 0) throw new Error("the page says that the strict rule separates these two models in French");
const holm = (name) => {
  const values = [...new Set(Object.values(main.hypotheses[name]).map(({ p_corrigee: p }) => p))];
  if (values.length !== 1) throw new Error(`${name}: the page gives one corrected p value`);
  return points(values[0], 4);
};
const nanoTurbo = (side) => points(-single.regles.fleurs.principal.entre_modeles["nano moins whisper-turbo"][side].ecart);
const total = (key) => languages.reduce((sum, language) => sum + language[key], 0);
const expected = languages.reduce((sum, { clips, rows }) => sum + clips * rows.length, 0);
if (raw.length !== expected) throw new Error(`${raw.length} transcriptions instead of ${expected}`);
const unknown = (code) => whole(exploratory[code]["parakeet-ultra"].unknown);
const turboEnd = languages.map(({ rows }) => rows.find(({ key }) => key === "whisper-turbo").end).filter((value) => value > 20);
const levelOf = (code, set) => level.find((entry) => entry.code === code).sets.find((entry) => entry.set === set);
const withoutMark = (code) => points(100 * exploratory[code]["parakeet-ultra"].errorsWithoutMark / exploratory[code]["parakeet-ultra"].words);
const rateOf = (code, key) => points(byLanguage[code].rows.find((row) => row.key === key).rate);
const flaggedShare = languages.map(({ flagged, clips }) => 100 * flagged / clips);
const empty = (code) => whole(raw.filter(({ langue, modele, texte }) => langue === code && modele === "kyutai-1b" && !texte?.trim()).length);
if (raw.some(({ modele, texte }) => modele !== "kyutai-1b" && !texte?.trim())) throw new Error("the page says that only one model returned empty texts");

// Numbers quoted inside sentences, as {name}.
const facts = {
  models: whole(models.length), languages: whole(languages.length), clips: whole(total("clips")), hours: points(total("hours"), 1),
  outputsClean: whole(raw.length), outputsOriginal: whole(rawOriginal.length),
  longClips: whole(raw.filter(({ modele, audio_s }) => modele === "whisper-turbo" && audio_s > 7).length),
  highestBound: points(Math.max(...languages.flatMap(({ versus }) => Object.values(versus).map(({ high }) => high)))),
  flaggedMin: whole(Math.min(...flaggedShare)), flaggedMax: whole(Math.max(...flaggedShare)),
  singleClips: whole(single.regles.fleurs.principal.nano.sans.sons),
  unknownPieces: whole(counted["parakeet-ultra"].unknownPieces), unknownSingle: whole(counted["parakeet-ultra"].unknownSingle),
  ultraSingle: points(single.regles.fleurs.principal["parakeet-ultra"].sans.taux), ultraSingleClean: points(100 * counted["parakeet-ultra"].singleWithoutMark / counted["parakeet-ultra"].words),
  nanoSingle: points(single.regles.fleurs.principal.nano.sans.taux),
  labGapMin: points(Math.min(...labGaps)), labGapMax: points(Math.max(...labGaps)),
  nanoFrenchCohere: points(labs.nano.fr.cohere), ultraFrenchCohere: points(labs["parakeet-ultra"].fr.cohere), ultraFrenchMoondream: points(labs["parakeet-ultra"].fr.moondream),
  ultraDutchCohere: points(labs["parakeet-ultra"].nl.cohere), ultraDutchMoondream: points(labs["parakeet-ultra"].nl.moondream),
  parenthesesPieces: whole(parentheses.pieces), parenthesesSingle: whole(parentheses.single),
  turboBehindPieces: nanoTurbo("avec"), turboBehindSingle: nanoTurbo("sans"),
  levelUp: whole(prepared.filter((clip) => clip.gain_db > 0).length), levelDown: whole(prepared.filter((clip) => clip.gain_db < 0).length),
  firstP: holm("H1"), secondP: points(main.hypotheses.H2.p_max, 4), thirdP: holm("H3"),
  turboEndEnglish: whole(byLanguage.en.rows.find(({ key }) => key === "whisper-turbo").end),
  peakLimited: whole(prepared.filter((clip) => clip.limite_par_la_crete).length),
  emptyEnglish: empty("en"), emptyFrench: empty("fr"),
  ultraUkrainian: rateOf("uk", "parakeet-ultra"), ultraUkrainianClean: withoutMark("uk"),
  quietEnglish: whole(levelOf("en", "quiet").clips), clipsEnglish: whole(byLanguage.en.clips),
  quietFrench: whole(levelOf("fr", "quiet").clips), clipsFrench: whole(byLanguage.fr.clips),
  endLanguages: whole(turboEnd.length), endMin: whole(Math.min(...turboEnd)), endMax: whole(Math.max(...turboEnd)),
  unknownRussian: unknown("ru"), clipsRussian: whole(byLanguage.ru.clips), unknownUkrainian: unknown("uk"), clipsUkrainian: whole(byLanguage.uk.clips),
};

const file = new URL("../research/fleurs-read-speech-benchmark/results.json", import.meta.url);
writeFileSync(file, `${JSON.stringify({ sources, models, facts, languages, level, end, sideBySide, strictGaps, gender, singlePiece, published }, null, 1)}\n`);
