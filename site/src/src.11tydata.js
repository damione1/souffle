/**
 * Per-page computed data for everything under src/.
 *
 * `t` is the locale bundle the templates read (`t.hero.title`, `t.mock.…`).
 * It has to be computed in JS rather than in front matter: a front-matter
 * `{{ ... }}` would hand the template a stringified object, not the object.
 */
const localeFor = (data) => data.docPage?.loc ?? data.resultPage?.loc ?? data.loc ?? data.locales?.[0];
const bundleFor = (data) => data.bundles?.[localeFor(data)?.code];
// A study has its own title, and another one for its results on the Benchmark.
const resultText = ({ benchmarkPage, resultPage: { study, loc } }) => benchmarkPage ? study.texts[loc.code].benchmark : study.texts[loc.code];

export default {
  eleventyComputed: {
    locale: localeFor,
    t: bundleFor,
    guide: (data) => data.docPage?.guide,
    study: (data) => data.resultPage?.study,
    // Languages this page exists in.
    pageLocales: (data) => data.benchmarkPage || data.researchPage ? data.benchmarkLocales : data.locales,
    translationPath: (data) => data.researchPage ? data.resultPage?.study.path ?? "research/" : data.benchmarkPage === "ranking" ? data.resultPage.study.benchmarkPath : data.benchmarkPage ? data.benchmarkPaths[data.benchmarkPage] : data.isContact ? "contact/" : data.docPage ? `docs/${data.docPage.guide.slug}/` : data.isDocs ? "docs/" : data.landing ? `${data.landing}/` : "",
    pageTitle: (data) => {
      const t = bundleFor(data);
      if (!t) return "";
      if (data.isContact) return data.contact[data.loc.code].title;
      if (data.isNotFound) return `${t.notFound.title} | ${data.site.name}`;
      if (data.docPage) {
        const title = data.docPage.guide[localeFor(data).code].title;
        return title.includes(data.site.name) ? title : `${title} | ${data.site.name}`;
      }
      if (data.landing) return t.pages[data.landing].title;
      if (data.resultPage) return resultText(data).title;
      if (data.researchPage) return t.research.title;
      if (data.benchmarkPage) return t.benchmark[data.benchmarkPage].title;
      return data.isDocs ? t.meta.docsTitle : t.meta.title;
    },
    pageDescription: (data) => {
      const t = bundleFor(data);
      if (!t) return "";
      if (data.isContact) return data.contact[data.loc.code].intro;
      if (data.isNotFound) return t.notFound.description;
      if (data.docPage) return data.docPage.guide[localeFor(data).code].description;
      if (data.landing) return t.pages[data.landing].description;
      if (data.resultPage) return resultText(data).description;
      if (data.researchPage) return t.research.description;
      if (data.benchmarkPage) return t.benchmark[data.benchmarkPage].description;
      return data.isDocs ? t.meta.docsDescription : t.meta.description;
    },
  },
};
