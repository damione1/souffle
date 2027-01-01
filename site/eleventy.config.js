/**
 * One set of templates, rendered once per active language. Texts live in
 * `i18n/locales/<code>/`; see i18n/README.md.
 * Output is plain static files: no server, nothing to configure on
 * Cloudflare Pages beyond "run npm run build, publish _site".
 */
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, loadLocales, readCatalogue } from "./i18n/load.js";
import { byline, counts, dictationChoice, dictationModels, figure, fill, longDate } from "./lib/benchmark.js";
import { benchmarkPages, studyPages } from "./lib/research.js";

const srcDir = join(dirname(fileURLToPath(import.meta.url)), "src");
const iconNames = new Set([...readFileSync(join(srcDir, "_includes/icons.njk"), "utf8").matchAll(/name == "([^"]+)"/g)].map((match) => match[1]));

const guidePages = () => {
  // One guide catalogue owns routes and section membership in every language.
  // Invalid references must fail the build, rather than publish an empty guide.
  const guides = readCatalogue();
  const locales = loadLocales();
  const slugs = new Set();
  const assigned = guides.flatMap((guide) => guide.sections);
  for (const guide of guides) {
    if (!/^[a-z]+(?:-[a-z]+)*$/.test(guide.slug) || slugs.has(guide.slug)) {
      throw new Error(`Invalid or duplicate guide slug: ${guide.slug}`);
    }
    slugs.add(guide.slug);
    if (!iconNames.has(guide.icon)) throw new Error(`Unknown guide icon: ${guide.icon}`);
    if (guide.experimental !== undefined && typeof guide.experimental !== "boolean") throw new Error(`Invalid guide experimental flag: ${guide.slug}`);
  }
  for (const locale of locales) {
    const sectionIds = locale.docs.sections.map((section) => section.id);
    for (const section of locale.docs.sections) {
      if (section.icon && !iconNames.has(section.icon)) throw new Error(`Unknown section icon: ${section.icon}`);
    }
    if (assigned.length !== new Set(assigned).size ||
        sectionIds.length !== new Set(sectionIds).size ||
        assigned.length !== sectionIds.length ||
        assigned.some((id) => !sectionIds.includes(id))) {
      throw new Error(`Every ${locale.code} documentation section must belong to exactly one guide`);
    }
    for (const guide of guides) {
      const text = locale.guides[guide.slug];
      if (!guide.sections.length || !text?.title || !text.description || !text.intro || !text.steps?.length) {
        throw new Error(`Incomplete ${locale.code} guide: ${guide.slug}`);
      }
    }
  }
  return guides.flatMap((guide) => {
    const translated = { ...guide, ...Object.fromEntries(locales.map((locale) => [locale.code, locale.guides[guide.slug]])) };
    return locales.map((locale) => ({ guide: translated, loc: describe(locale) }));
  });
};

export default function (eleventyConfig) {
  const webVitals = readFileSync(join(srcDir, '..', 'node_modules/web-vitals/dist/web-vitals.js'));
  const webVitalsHash = createHash('sha256').update(webVitals).digest('hex').slice(0, 16);
  const webVitalsUrl = `/js/vendor/web-vitals.${webVitalsHash}.js`;
  eleventyConfig.addGlobalData('webVitalsUrl', webVitalsUrl);
  eleventyConfig.addPassthroughCopy({'node_modules/web-vitals/dist/web-vitals.js':webVitalsUrl.slice(1)});
  eleventyConfig.addPassthroughCopy({'node_modules/web-vitals/LICENSE':'js/vendor/web-vitals-LICENSE.txt'});
  eleventyConfig.addGlobalData("guidePages", guidePages);
  eleventyConfig.addGlobalData("studyPages", studyPages);
  eleventyConfig.addGlobalData("benchmarkPages", benchmarkPages);
  eleventyConfig.addPassthroughCopy({ "src/css": "css" });
  eleventyConfig.addPassthroughCopy({ "src/js": "js" });
  eleventyConfig.addPassthroughCopy({ "src/fonts": "fonts" });
  eleventyConfig.addPassthroughCopy({ "src/images": "images" });
  eleventyConfig.addPassthroughCopy({ "src/souffle-logo.svg": "souffle-logo.svg" });
  eleventyConfig.addPassthroughCopy({ "src/favicon.ico": "favicon.ico" });
  eleventyConfig.addPassthroughCopy({ "src/apple-touch-icon.png": "apple-touch-icon.png" });
  eleventyConfig.addPassthroughCopy({ "src/icon-192.png": "icon-192.png" });
  eleventyConfig.addPassthroughCopy({ "src/icon-512.png": "icon-512.png" });
  for (const { ogFile, ogImage } of loadLocales()) {
    if (ogFile) eleventyConfig.addPassthroughCopy({ [relative(".", ogFile)]: ogImage.slice(1) });
  }
  eleventyConfig.addWatchTarget("./i18n/");
  eleventyConfig.addWatchTarget("./research/");
  // Drawn into images by scripts/og-images.mjs, never published.
  if (process.env.SITE_OG) eleventyConfig.addTemplate("og.njk", readFileSync("./i18n/og.njk", "utf8"));
  eleventyConfig.addPassthroughCopy({ "src/_headers": "_headers" });
  eleventyConfig.addPassthroughCopy({ "src/_redirects": "_redirects" });
  eleventyConfig.addPassthroughCopy({ "src/robots.txt": "robots.txt" });

  eleventyConfig.addFilter("guideSections", (sections, ids) =>
    ids.map((id) => sections.find((section) => section.id === id)),
  );
  eleventyConfig.addFilter("guideForSection", (catalogue, id) => {
    const guide = catalogue.find((entry) => entry.sections.includes(id));
    if (!guide) throw new Error(`Unknown documentation section: ${id}`);
    return guide;
  });

  // CSS and JS keep stable filenames, so a deploy would otherwise serve fresh
  // HTML against whatever stylesheet the visitor still had cached. Stamping a
  // content hash onto the URL makes each build a distinct cache entry.
  eleventyConfig.addFilter("bust", (url) => {
    const digest = createHash("sha256").update(readFileSync(join(srcDir, url))).digest("hex");
    return `${url}?v=${digest.slice(0, 8)}`;
  });

  // `t.some.key` inside a template, resolved against the page's locale bundle.
  eleventyConfig.addFilter("get", (obj, path) =>
    String(path).split(".").reduce((acc, k) => (acc == null ? acc : acc[k]), obj),
  );

  eleventyConfig.addFilter("dictationModels", dictationModels);

  eleventyConfig.addFilter("dictationChoice", dictationChoice);
  eleventyConfig.addFilter("benchmarkCounts", counts);
  eleventyConfig.addFilter("longDate", longDate);
  eleventyConfig.addFilter("versioned", (article, { current, links }) => {
    const doi = links.map(({ url }) => url).filter((url) => url.startsWith("https://doi.org/"));
    return { ...article, version: current.version, dateModified: current.date, ...(doi.length ? { sameAs: doi } : {}) };
  });
  eleventyConfig.addFilter("mainStudy", (studies) => studies.find(({ main }) => main));
  eleventyConfig.addFilter("benchmarkFigure", figure);
  eleventyConfig.addFilter("benchmarkText", fill);
  eleventyConfig.addFilter("benchmarkByline", byline);

  // Serializes a plain object to a JSON-LD-safe string (escapes "<" so a
  // stray "</script>" inside copy can't break out of the script tag).
  eleventyConfig.addFilter("jsonld", (obj) =>
    JSON.stringify(obj).replace(/</g, "\\u003c"),
  );

  return {
    dir: { input: "src", output: "_site", includes: "_includes", data: "_data" },
    markdownTemplateEngine: "njk",
    htmlTemplateEngine: "njk",
  };
}
