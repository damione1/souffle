/** The shared guide catalogue, with each language's texts keyed by its code. */
import { loadLocales, readCatalogue } from "../../i18n/load.js";

export default () => {
  const locales = loadLocales();
  return readCatalogue().map((guide) => ({
    ...guide,
    ...Object.fromEntries(locales.map(({ code, guides }) => [code, guides[guide.slug]])),
  }));
};
