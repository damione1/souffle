// SPDX-License-Identifier: GPL-3.0-or-later
/**
 * Charts, tables and numbers drawn from the results of one study. Without a
 * study, they come from the main one: a page never mixes two of them.
 */
import { mainSlug, readResults } from "./research.js";

const isMain = (study) => !study || study.slug === mainSlug;
const load = (study) => study?.results ?? readResults(mainSlug);
const turbo = "whisper-turbo";
const ultra = "parakeet-ultra";
// The response times cover French and English, except for these models.
const waitedInEnglish = ["gigaam", "kyutai-2.6b-en"];

const numberIn = (locale) => (value, digits = 0) => new Intl.NumberFormat(locale.ogLocale.replace("_", "-"), {
  minimumFractionDigits: digits, maximumFractionDigits: digits, signDisplay: "negative",
}).format(value).replace("-", "\u{2212}");

/**
 * Languages of a study, for the picker: the one shown first, two shortcuts and
 * all of them. The page's own language comes first when the study covers it.
 */
export function dictationChoice({ code }, study) {
  const codes = load(study).languages.map((language) => language.code);
  const current = codes.includes(code) ? code : codes[0];
  return { codes, current, shortcuts: [...new Set([current, "en", "fr"])].filter((other) => codes.includes(other)).slice(0, 2) };
}

/** What was tested, in three numbers. */
export function counts(locale, study) {
  const { models, languages, facts } = load(study);
  const number = numberIn(locale);
  return { models: number(models.length), languages: number(languages.length), outputs: number(facts.outputsClean.value) };
}

/** What the models section shows for each dictation language, the page's own first. */
export function dictationModels(t, locale) {
  const data = load();
  const number = numberIn(locale);
  const { units, languages, why } = t.models;
  const unit = (kind, value, digits) => units[kind].replace("#", number(value, digits));
  return data.languages.map(({ code, start, reviewed, rows }) => {
    const shown = rows.map(({ key, rate }) => {
      const { name, megabytes, live, deprecated = false } = data.models.find((model) => model.key === key);
      const time = data.wait.find((entry) => entry.key === key).median;
      return {
        key, name, live, deprecated, why: why[key],
        size: megabytes < 1000 ? unit("mb", megabytes) : unit("gb", megabytes / 1000, 1),
        wait: unit("s", time / 1000, 1), wrong: number(rate, 1),
      };
    }).sort((a, b) => a.deprecated - b.deprecated);
    return { code, name: languages[code], reviewed, current: code === locale.code,
      waitEnglish: rows.filter(({ key }) => waitedInEnglish.includes(key)).map(({ key }) => data.models.find((model) => model.key === key).name).join(", "),
      best: shown.find(({ key }) => key === start), others: shown.filter(({ key }) => key !== start) };
  }).sort((a, b) => b.current - a.current);
}

function tools(t, locale, study) {
  const data = load(study);
  const words = { ...t.benchmark.labels, languages: t.models.languages };
  const number = numberIn(locale);
  const signed = (value, digits = 2) => (Number(value.toFixed(digits)) > 0 ? "+" : "") + number(value, digits);
  const model = (key) => data.models.find((entry) => entry.key === key);
  const tag = (text) => ` <span class="bm-tag">${text}</span>`;
  const title = (caption, code) => words.captionOf.replace("#", caption).replace("@", words.languages[code]);
  // A p value is never zero.
  const chance = (value) => value < 0.001 ? `&lt; ${number(0.001, 3)}` : number(value, 3);
  return { prefix: isMain(study) ? "" : `${study.slug}-`, data, words, number, signed, chance, model, title,
    between: (low, high, show) => `${show(low)} ${words.to} ${show(high)}`,
    language: (code) => data.languages.find((entry) => entry.code === code),
    name: (key, start) => `<span class="bm-name">${model(key).name}</span>${key === start ? tag(words.start) : ""}${model(key).deprecated ? tag(words.deprecated) : ""}`,
    percent: (value, digits = 2) => words.percent.replace("#", number(value, digits)) };
}

/** Keeps the entries of a comma-separated list of model keys, or all of them. */
const some = (list, only) => only ? only.split(",").map((key) => list.find((entry) => entry.key === key)) : list;

const nowrap = (text) => `<span class="bm-n">${text}</span>`;

/** A plain table that scrolls sideways when the screen is too narrow. */
function table({ caption, head, rows, id }) {
  return `<div class="bm-scroll" role="region" aria-labelledby="${id}" tabindex="0"><table class="bm-table">
<caption id="${id}">${caption}</caption>
<thead><tr>${head.map((cell) => `<th scope="col">${cell}</th>`).join("")}</tr></thead>
<tbody>${rows.map(([first, ...cells]) => `<tr><th scope="row">${first}</th>${cells.map((cell) => `<td>${cell}</td>`).join("")}</tr>`).join("\n")}</tbody>
</table></div>`;
}

/**
 * A chart that is also its own table: each row prints its values beside the
 * mark. Explicit roles keep the table semantics when phones restack the rows.
 */
function chart({ id, caption, first, plotted, head, rows, min = 0, max, ticks, lines = [], show, kind }) {
  const at = (value) => `${(100 * (value - min) / (max - min)).toFixed(2)}%`;
  const rules = [...new Set([...ticks, ...lines])].map((value) => `<i class="bm-rule${lines.includes(value) ? " is-key" : ""}" style="left:${at(value)}"></i>`).join("");
  const axis = ticks.map((value) => `<span style="left:${at(value)}">${show(value)}</span>`).join("");
  const mark = ({ low, high, point }) => kind === "bar"
    ? `<i class="bm-bar" style="width:${at(high)}"></i>`
    : `<i class="${kind === "range" ? "bm-range" : "bm-interval"}" style="left:${at(low)};right:calc(100% - ${at(high)})"></i>${point === undefined ? "" : `<i class="bm-dot" style="left:${at(point)}"></i>`}`;
  const header = (cell) => `<th role="columnheader" scope="col">${cell}</th>`;
  return `<table class="bm-chart" role="table">
<caption id="${id}">${caption}</caption>
<thead role="rowgroup"><tr role="row">${header(first)}<th role="columnheader" scope="col" class="bm-axis-cell"><span class="unseen">${plotted}</span><span class="bm-axis" aria-hidden="true">${axis}</span></th>${head.map(header).join("")}</tr></thead>
<tbody role="rowgroup">${rows.map((row) => `<tr role="row"${row.strong ? ' class="is-start"' : ""}><th role="rowheader" scope="row">${row.label}</th><td role="cell" class="bm-plot-cell"><span class="bm-plot" aria-hidden="true">${rules}${mark(row)}</span></td>${row.cells.map((cell, index) => `<td role="cell"><span class="bm-key" aria-hidden="true">${head[index]}</span> ${cell}</td>`).join("")}</tr>`).join("\n")}</tbody>
</table>`;
}

const steps = (max, step) => Array.from({ length: Math.floor(max / step) + 1 }, (_, index) => index * step);

// A study can state its own reading, by the name of its label. The rule below is
// the one of the main study. Another random draw can move a value this close to
// 0.05 to the other side: the second program of the study saw it happen in German.
function verdict({ gap, p, verdict: stated }, words) {
  if (stated) return { more: `<strong>${words.more}</strong>`, fewer: `<strong>${words.fewer}</strong>` }[stated] ?? words[stated];
  if (gap < 0 && p < 0.05) throw new Error("A model that makes fewer errors than the suggested one needs a stated verdict");
  if (gap <= 0 || p >= 0.06) return words.notSeparated;
  return p > 0.04 ? words.borderline : `<strong>${words.more}</strong>`;
}

const reversed = ({ gap, low, high }) => ({ gap: -gap, low: -high, high: -low });

const figures = {
  accuracy({ words, percent, between, name, language, title }, code) {
    const { rows, start } = language(code);
    const max = Math.ceil(Math.max(...rows.map(({ high }) => high)));
    return chart({
      id: `accuracy-${code}`, caption: title(words.accuracyCaption, code), first: words.model, plotted: words.chart,
      head: [words.rate, words.interval, words.versusStart], max, ticks: steps(max, max > 4 ? 2 : 1),
      show: (value) => percent(value, 0), kind: "interval",
      rows: rows.map((row) => ({
        label: name(row.key, start), strong: row.key === start, low: row.low, high: row.high, point: row.rate,
        cells: [nowrap(percent(row.rate)), nowrap(between(row.low, row.high, percent)),
          row.versusStart ? verdict(row.versusStart, words) : words.isStart],
      })),
    });
  },
  against({ data, words, signed, between, language, model }, key) {
    const other = model(key).name;
    return chart({
      id: `against-${key}`, caption: words.perModelCaption.replaceAll("@", other), first: words.language, plotted: words.chart,
      head: [words.gapPoints, words.interval, words.reading], min: -1, max: 3, ticks: [-1, 0, 1, 2, 3], lines: [0], show: (value) => signed(value, 0), kind: "interval",
      rows: data.languages.filter(({ start }) => start === "nano").map(({ code }) => {
        const { versusStart: value } = language(code).rows.find((row) => row.key === key);
        return { label: `<span class="bm-name">${words.languages[code]}</span>`, low: value.low, high: value.high, point: value.gap,
          cells: [nowrap(signed(value.gap)), nowrap(between(value.low, value.high, signed)), verdict(value, words)] };
      }),
    });
  },
  rates({ data, words, percent, between, model }, only) {
    const keys = only.split(",");
    return table({
      id: "rates-table", caption: words.ratesCaption, head: [words.language, ...keys.map((key) => model(key).name)],
      rows: data.languages.filter(({ start }) => !keys.includes(start)).map(({ code, rows }) => [words.languages[code], ...keys.map((key) => {
        const { rate, low, high } = rows.find((row) => row.key === key);
        return `${percent(rate)}<br><span class="bm-sub">${between(low, high, percent)}</span>`;
      })]),
    });
  },
  wait({ data, words, number, name }, only) {
    const list = some(data.wait, only);
    const max = Math.ceil(Math.max(...list.map(({ median }) => median)) / 1000) * 1000;
    const time = (value) => words.seconds.replace("#", number(value / 1000, 2));
    return chart({
      id: "wait-table", caption: words.waitCaption, first: words.model, plotted: words.chart, head: [words.median, words.p95, words.measures],
      max, ticks: steps(max, 1000), show: (value) => words.seconds.replace("#", number(value / 1000)), kind: "bar",
      rows: list.map((row) => ({ label: name(row.key), high: row.median, cells: [nowrap(time(row.median)), nowrap(time(row.p95)), number(row.count)] })),
    });
  },
  memory({ data, words, number, between, name, model }, only) {
    const list = some(data.memory, only);
    const max = Math.ceil(Math.max(...list.map(({ long }) => long.max)) / 1000) * 1000;
    const mega = (text) => nowrap(words.megabytes.replace("#", text));
    return chart({
      id: "memory-table", caption: words.memoryCaption, first: words.model, plotted: words.chart, head: [words.memoryLong, words.memoryShort, words.download],
      max, ticks: steps(max - 1, max > 3000 ? 2000 : 1000), show: (value) => words.megabytes.replace("#", number(value)), kind: "range",
      rows: list.map((row) => ({ label: name(row.key), low: row.long.min, high: row.long.max,
        cells: [mega(between(row.long.min, row.long.max, number)), mega(between(row.short.min, row.short.max, number)), mega(number(model(row.key).megabytes))] })),
    });
  },
  forest({ data, words, signed, between, name }, reference) {
    return chart({
      id: `gap-${reference}`, caption: words[reference === turbo ? "gapTurboCaption" : "gapUltraCaption"], first: words.language, plotted: words.chart,
      head: [words.gapPoints, words.interval, words.review], min: -5, max: 3, ticks: [-4, -2, 0, 2], lines: [0, 2], show: (value) => signed(value, 0), kind: "interval",
      rows: data.languages.filter(({ versus }) => versus[reference]).map(({ code, start, versus: { [reference]: value }, reviewed }) => ({
        label: `<span class="bm-name">${words.languages[code]}</span> <span class="bm-sub">${name(start)}</span>`,
        low: value.low, high: value.high, point: value.gap,
        cells: [nowrap(signed(value.gap)), nowrap(between(value.low, value.high, signed)), reviewed ? words.reviewed : words.notReviewed],
      })),
    });
  },
  /** A reference minus the suggested model, against the 2-point margin. */
  margin({ data, words, signed, between, name, model }, reference) {
    const list = data.languages.filter(({ versus }) => versus[reference]).map((language) => ({ ...language, value: reversed(language.versus[reference]) }));
    const max = Math.ceil(Math.max(...list.map(({ value }) => value.high)));
    return chart({
      id: `margin-${reference}`, caption: words.marginCaption.replaceAll("@", model(reference).name), first: words.language, plotted: words.chart,
      head: [words.gapPoints, words.interval], min: -3, max, ticks: steps(max + 2, 2).map((value) => value - 2), lines: [-2, 0], show: (value) => signed(value, 0), kind: "interval",
      rows: list.map(({ code, start, value }) => ({
        label: `<span class="bm-name">${words.languages[code]}</span> <span class="bm-sub">${name(start)}</span>`,
        low: value.low, high: value.high, point: value.gap, cells: [nowrap(signed(value.gap)), nowrap(between(value.low, value.high, signed))],
      })),
    });
  },
  /** In each language, the other model with the fewest errors against the suggested one. */
  closest({ data, words, signed, percent, between, model }) {
    return chart({
      id: "closest", caption: words.closestCaption, first: words.language, plotted: words.chart,
      head: [words.start, words.closestOther, words.gapPoints, words.interval], min: -2, max: 4, ticks: [-2, 0, 2, 4], lines: [0], show: (value) => signed(value, 0), kind: "interval",
      rows: data.languages.map(({ code, start, closest, rows }) => {
        const of = (key) => rows.find((row) => row.key === key);
        const value = of(closest).versusStart;
        const shown = (key) => `${model(key).name}<br>${nowrap(percent(of(key).rate))}`;
        return { label: `<span class="bm-name">${words.languages[code]}</span>`, low: value.low, high: value.high, point: value.gap,
          cells: [shown(start), shown(closest), nowrap(signed(value.gap)), nowrap(between(value.low, value.high, signed))] };
      }),
    });
  },
  clips({ data, words, number, percent }) {
    return table({
      id: "clips-table", caption: words.clipsCaption, head: [words.language, words.clips, words.sentences, words.hours, words.withNumbers, words.flagged],
      rows: data.languages.map(({ code, clips, sentences, hours, withNumbers, flagged }) => [words.languages[code], number(clips), number(sentences), number(hours, 2), number(withNumbers), `${number(flagged)} (${percent(100 * flagged / clips, 0)})`]),
    });
  },
  everyLanguage: (tool) => tool.data.languages.map(({ code }) => `<details class="bm-details"${["en", "fr"].includes(code) ? " open" : ""}>
<summary><h3 class="t-s">${tool.words.languages[code]}</h3></summary>
${figures.accuracy(tool, code)}
${figures.detail(tool, code)}
</details>`).join("\n"),
  level({ data, words, number, percent, signed, between, model }) {
    return table({
      id: "level-table", caption: words.levelCaption, head: [words.language, words.clips, words.model, words.raised, words.original, words.changePoints, words.interval, words.emptyTexts],
      rows: data.level.flatMap(({ code, sets }) => sets.flatMap(({ set, clips, rows }) => rows.map((row) => [words.languages[code], `${words.levelSets[set]} (${number(clips)})`,
        model(row.key).name, percent(row.raised), percent(row.original), signed(row.gap), between(row.low, row.high, signed), percent(row.empty, 1)]))),
    });
  },
  endShare({ data, words, percent, signed, model }) {
    return table({
      id: "end-share", caption: words.endShareCaption.replaceAll("@", model(turbo).name), head: [words.language, model(turbo).name, words.start, words.gapPoints, words.gapWithoutEnd],
      rows: data.end.map((row) => [words.languages[row.code], percent(row.turbo, 1), `${model(row.start).name}<br>${percent(row.suggested, 1)}`, signed(row.gap), signed(row.gapWithoutEnd)]),
    });
  },
  strictGaps({ data, words, signed, between, model }) {
    const shown = (value) => value ? `${signed(value.gap)}<br>${nowrap(between(value.low, value.high, signed))}` : words.isStart;
    return table({
      id: "strict-gaps", caption: words.strictGapsCaption, head: [words.language, words.start, `${model(turbo).name}, ${words.strictLower}`, `${model(ultra).name}, ${words.strictLower}`, words.turboUltra.replace("@", model(turbo).name).replace("#", model(ultra).name)],
      rows: data.strictGaps.map(({ code, start, versus, turboUltra }) => [words.languages[code], model(start).name, shown(versus[turbo]), shown(versus[ultra]), shown(turboUltra)]),
    });
  },
  singlePiece({ data, words, number, percent, signed, between, model }) {
    return table({
      id: "single-piece", caption: words.singlePieceCaption, head: [words.model, words.scoring, words.byPieces, words.inOnePiece, words.changePoints, words.interval, words.betterWorse],
      rows: data.singlePiece.models.map(({ rule, key, pieces, single, gap, low, high, better, worse }) => [model(key).name, words.scoringRules[rule], percent(pieces), percent(single), signed(gap), nowrap(between(low, high, signed)), `${number(better)} / ${number(worse)}`]),
    });
  },
  singlePiecePairs({ data, words, signed, between, model }) {
    const shown = ({ gap, low, high }) => `${signed(gap)}<br>${nowrap(between(low, high, signed))}`;
    return table({
      id: "single-piece-pairs", caption: words.singlePiecePairsCaption, head: [words.models, words.scoring, words.byPieces, words.inOnePiece],
      rows: data.singlePiece.pairs.map(({ rule, one, other, pieces, single }) => [words.minus.replace("@", model(one).name).replace("#", model(other).name), words.scoringRules[rule], shown(pieces), shown(single)]),
    });
  },
  published({ data, words, percent, model }) {
    const labs = ["cohere", "moondream", "nvidia"];
    return table({
      id: "published-rates", caption: words.publishedCaption, head: [words.language, words.model, words.inSouffle, ...labs.map((lab) => words.publishedBy[lab])],
      rows: data.published.map((row) => [words.languages[row.code], model(row.key).name, percent(row.here), ...labs.map((lab) => row[lab] === undefined ? words.none : percent(row[lab]))]),
    });
  },
  gender({ data, words, percent, model }) {
    return table({
      id: "gender-table", caption: words.genderCaption, head: [words.language, words.model, words.men, words.women],
      rows: data.gender.flatMap(({ code, rows }) => rows.map(({ key, men, women }) => [words.languages[code], model(key).name, percent(men), percent(women)])),
    });
  },
  /** Two studies in one table, never averaged. */
  sideBySide({ data, words, percent, signed, between, model }) {
    const shown = ({ gap, low, high }) => `${signed(gap)}<br>${nowrap(between(low, high, signed))}`;
    return table({
      id: "side-by-side", caption: words.sideBySideCaption.replaceAll("@", model(turbo).name), head: [words.language, words.start, words.rateSynthetic, words.rateReal, words.gapSynthetic, words.gapReal],
      rows: data.sideBySide.map(({ code, start, synthetic, real }) => [words.languages[code], model(start).name, percent(synthetic.rate), percent(real.rate), shown(reversed(synthetic.versus)), shown(reversed(real.versus))]),
    });
  },
  marginTurbo: (tool) => figures.margin(tool, turbo),
  marginUltra: (tool) => figures.margin(tool, ultra),
  gapTurbo: (tool) => figures.forest(tool, turbo),
  gapUltra: (tool) => figures.forest(tool, ultra),
  languages: (tool) => tool.data.languages.map(({ code, reviewed }) => `<details class="bm-details"${reviewed ? " open" : ""}>
<summary><h3 class="t-s">${tool.words.languages[code]}</h3><span class="t-2xs dim">${reviewed ? tool.words.reviewed : tool.words.notReviewed}</span></summary>
${figures.detail(tool, code)}
</details>`).join("\n"),
  detail({ words, percent, signed, chance, between, name, number, title, language }, code) {
    const { rows, start } = language(code);
    const extra = ["strict", "noNumbers", "noFlagged", "noDoubtful", "spelled"].filter((key) => rows.some((row) => row[key] !== undefined));
    return table({ id: `detail-${code}`, caption: title(words.detailCaption, code),
      head: [words.model, words.errorsWords, words.rate, words.interval, words.versusStartPoints, words.corrected, ...extra.map((key) => words[key])],
      rows: rows.map((row) => [name(row.key, start), `${number(row.errors)} / ${number(row.words)}`, percent(row.rate), between(row.low, row.high, percent),
        row.versusStart ? `${signed(row.versusStart.gap)} (${between(row.versusStart.low, row.versusStart.high, signed)})` : words.isStart,
        row.versusStart ? chance(row.versusStart.p) : words.none,
        ...extra.map((key) => row[key] === undefined ? words.none : percent(row[key]))]) });
  },
  soundIn({ words, signed, between, name, language }, code) {
    const change = (value) => `${signed(value.gap)}<br><span class="bm-sub">${between(value.low, value.high, signed)}</span>`;
    const { rows, start } = language(code);
    return table({
      id: `sound-${code}`, caption: words.soundInCaption, head: [words.model, words.quietHead, words.noiseHead],
      rows: rows.map((row) => [name(row.key, start), change(row.quiet), change(row.noise)]),
    });
  },
  autoIn({ data, words, percent, signed, between, name }, code) {
    return table({
      id: `auto-${code}`, caption: words.autoInCaption, head: [words.model, words.automatic, words.set, words.changePoints, words.interval],
      rows: data.autoLanguage.map(({ key, languages: { [code]: value } }) => [name(key), percent(value.auto), percent(value.set), signed(value.gap), between(value.low, value.high, signed)]),
    });
  },
  variant({ data, words, signed, between }, kind, only) {
    const models = some(data.models, only);
    return table({
      id: `variant-${kind}`, caption: words[`${kind}Caption`], head: [words.language, ...models.map(({ name }) => name)],
      rows: data.languages.map(({ code, rows }) => [words.languages[code], ...models.map(({ key }) => {
        const value = rows.find((row) => row.key === key)?.[kind];
        return value ? `${signed(value.gap)}<br><span class="bm-sub">${between(value.low, value.high, signed)}</span>` : words.none;
      })]),
    });
  },
  quiet: (tool, only) => figures.variant(tool, "quiet", only),
  noise: (tool) => figures.variant(tool, "noise"),
  endWords({ data, words, number, name }, only) {
    return table({
      id: "end-words", caption: words.endCaption, head: [words.model, words.endSentences, words.sentences, words.endErrors, words.allErrors],
      rows: some(data.endWords, only).map((row) => [name(row.key), number(row.added), number(row.sentences), number(row.addedErrors), number(row.errors)]),
    });
  },
  autoLanguage({ data, words, percent, signed, between, model }) {
    return table({
      id: "auto-language", caption: words.autoCaption, head: [words.language, ...data.autoLanguage.map(({ key }) => model(key).name)],
      rows: data.languages.map(({ code }) => [words.languages[code], ...data.autoLanguage.map(({ languages: { [code]: value } }) =>
        value ? `${percent(value.auto)} / ${percent(value.set)}<br><span class="bm-sub">${signed(value.gap)} (${between(value.low, value.high, signed)})</span>` : words.none)]),
    });
  },
  rewriting({ data: { rewrite }, words, number, between, name }) {
    const range = ({ min, max }) => words.megabytes.replace("#", between(min, max, number));
    return table({
      id: "rewriting-table", caption: words.rewriteCaption, head: [words.process, words.rewriteOff, words.rewriteOn],
      rows: [...rewrite.app.map((row) => [`${words.app}, ${name(row.key)}`, range(row.off), range(row.on)]),
        [words.ollamaFootprint, words.none, range(rewrite.ollama.footprint)], [words.ollamaRss, words.none, range(rewrite.ollama.rss)]],
    });
  },
  secondary({ data, words, number, signed, chance, between }) {
    const yes = (value) => value ? words.yes : words.no;
    const ratio = (value) => value ? `${number(value.ratio, 2)} (${between(value.low, value.high, (item) => number(item, 2))})` : words.none;
    const signs = (value) => value ? `${value.more} / ${value.fewer} (p ${value.p < 0.001 ? "" : "= "}${chance(value.p)})` : words.none;
    const gap = (value) => value ? `${signed(value.gap)} (${between(value.low, value.high, signed)})` : words.none;
    return table({
      id: "secondary-table", caption: words.secondaryCaption, head: [words.language, ...words.secondaryHead],
      rows: data.languages.map(({ code, secondary: value }) => [words.languages[code], yes(value.onePoint), ratio(value.ratio[turbo]), ratio(value.ratio[ultra]),
        yes(value.corrected), yes(value.oneByOne), yes(value.unflagged), signs(value.signs[turbo]), signs(value.signs[ultra]), gap(value.noNames[turbo]), gap(value.noNames[ultra])]),
    });
  },
  voices({ data, words, number }) {
    const voice = (id) => `${id[0] === "F" ? words.female : words.male} ${id[1]}`;
    return table({
      id: "voices-table", caption: words.voicesCaption, head: [words.language, words.voice, words.words, ...data.models.map(({ name }) => name)],
      rows: data.languages.flatMap(({ code, secondary: { voices } }) => voices.map((row) => [words.languages[code], voice(row.voice), number(row.words),
        ...data.models.map(({ key }) => row.errors[key] === undefined ? words.none : number(row.errors[key]))])),
    });
  },
  longTexts({ data, words }) {
    return table({
      id: "long-table", caption: words.longCaption, head: [words.language, ...data.models.map(({ name }) => name)],
      rows: data.languages.map(({ code, rows }) => [words.languages[code], ...data.models.map(({ key }) =>
        rows.find((row) => row.key === key)?.long.map(([errors, total]) => `${errors}/${total}`).join(", ") ?? words.none)]),
    });
  },
  models({ data, words, name }) {
    return table({
      id: "models-table", caption: words.modelsCaption, head: [words.model, words.form, words.tested],
      rows: data.models.map(({ key }) => [name(key), words.forms[key], data.languages.filter(({ rows }) => rows.some((row) => row.key === key)).map(({ code }) => words.languages[code]).join(", ")]),
    });
  },
};

/** A text file names a figure as "id" or "id:argument". */
export function figure(reference, t, locale, study, given) {
  const [id, argument = given] = reference.split(":");
  if (!Object.hasOwn(figures, id)) throw new Error(`Unknown benchmark figure: ${id}`);
  const tool = tools(t, locale, study);
  const html = figures[id](tool, argument);
  // The research page can show the same figure for two studies.
  return tool.prefix ? html.replace(/ (id|aria-labelledby)="/g, `$&${tool.prefix}`) : html;
}

export const longDate = (day, locale) => new Intl.DateTimeFormat(locale.ogLocale.replace("_", "-"), { dateStyle: "long", timeZone: "UTC" }).format(new Date(day));

/** The author, linked, and the publication date in the language of the page. */
export function byline(text, locale, { author, authorUrl }, published) {
  return text.replace("@", () => `<a href="${authorUrl}">${author}</a>`).replace("#", () => `<time datetime="${published}">${longDate(published, locale)}</time>`);
}

/** Numbers read from one row of the data, for the sentences of a single page. */
function rowFacts({ languages, memory }) {
  const row = (code, key) => languages.find((entry) => entry.code === code).rows.find((entry) => entry.key === key);
  const { long } = memory.find(({ key }) => key === ultra);
  const { low, high } = row("uk", turbo).versusStart;
  const quiet = languages.map(({ code }) => row(code, ultra).quiet.gap);
  const whole = (value) => ({ value, digits: 0 });
  const tenth = (value) => ({ value, digits: 1 });
  return {
    memoryUltraMin: whole(long.min), memoryUltraMax: whole(long.max),
    ukrainianGapLow: tenth(low), ukrainianGapHigh: tenth(high),
    quietUltraMin: tenth(Math.min(...quiet)), quietUltraMax: tenth(Math.max(...quiet)),
    frenchWords: whole(row("fr", "nano").words), frenchErrors: whole(row("fr", "nano").errors),
    frenchErrorsQ5: whole(row("fr", "whisper-q5").errors), frenchErrorsKyutai: whole(row("fr", "kyutai-1b").errors),
    frenchErrorsV3: whole(row("fr", "parakeet-v3-nouveau").errors), frenchQuietWhisper: tenth(row("fr", turbo).quiet.gap),
  };
}

/** Fills each {name} with the number of that name and links each [n] to its reference. */
export function fill(text, locale, study) {
  const data = load(study);
  const facts = { ...data.facts, ...(isMain(study) ? rowFacts(data) : {}) };
  const number = numberIn(locale);
  return text.replace(/\{(\w+)\}/g, (_, name) => {
    if (!facts[name]) throw new Error(`Unknown benchmark number: ${name}`);
    return number(facts[name].value, facts[name].digits);
  }).replace(/\[(\d+)\]/g, (mark, index) => `<a href="#ref-${index}">${mark}</a>`);
}
