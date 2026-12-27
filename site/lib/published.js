// SPDX-License-Identifier: GPL-3.0-or-later
/** What a published version of a study says: its results file and every visible line. */
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const entities = { amp: "&", lt: "<", gt: ">", quot: '"', "#39": "'", nbsp: " " };

/** The text a reader sees, one line for each block. */
export const visibleLines = (html) => html
  .replace(/<!--record-->.*?<!--\/record-->/gs, "")
  .replace(/<\/?(?:p|h\d|li|ul|ol|div|tr|th|td|table|caption|section|header|nav|summary|details|article|dt|dd)\b[^>]*>|<br>/g, "\n")
  .replace(/<[^>]*>/g, "")
  .replace(/&(amp|lt|gt|quot|#39|nbsp);/g, (_, name) => entities[name])
  .split("\n").map((line) => line.replace(/\s+/g, " ").trim()).filter(Boolean);

/** The study itself: neither the breadcrumb nor what the site adds between record marks. */
export const studyLines = (html) => visibleLines(html.match(/<article class="docs-body">(.*)<\/article>/s)[1].replace(/<nav [^>]*bm-crumbs.*?<\/nav>/s, ""));

export const digest = (file) => createHash("sha256").update(readFileSync(file)).digest("hex");

/** Reads the built pages of a study. `languages` maps a code to its directory. */
export const snapshot = ({ output, path, results, languages }) => ({
  results: results && digest(results),
  text: Object.fromEntries(Object.entries(languages).map(([code, dir]) => [code, studyLines(readFileSync(join(output, dir, path, "index.html"), "utf8"))])),
});
