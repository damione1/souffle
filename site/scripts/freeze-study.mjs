// SPDX-License-Identifier: GPL-3.0-or-later
// Records the version of a study that is about to be published, from _site:
//   npm run build && node scripts/freeze-study.mjs <study>
// The record is never replaced: a later change needs a new version.
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { snapshot } from "../lib/published.js";
import { loadStudies } from "../lib/research.js";
import { loadLocales } from "../i18n/load.js";

const site = fileURLToPath(new URL("..", import.meta.url));
const study = loadStudies().find(({ slug }) => slug === process.argv[2]);
if (!study) throw new Error("usage: freeze-study.mjs <study>, for a study that is not a draft");
const file = `${site}tests/published/${study.slug}/${study.current.version}.json`;
if (existsSync(file)) throw new Error(`Version ${study.current.version} is already recorded. Add a new version to publication.json.`);
const languages = Object.fromEntries(loadLocales().filter(({ code }) => study.texts[code]).map(({ code, dir }) => [code, dir]));
mkdirSync(`${site}tests/published/${study.slug}`, { recursive: true });
writeFileSync(file, `${JSON.stringify(snapshot({ output: `${site}_site`, path: study.path, results: study.results && `${site}research/${study.slug}/results.json`, languages }), null, 1)}\n`);
console.log(file);
