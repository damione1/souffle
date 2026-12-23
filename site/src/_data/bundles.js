import { loadLocales } from "../../i18n/load.js";

export default () => Object.fromEntries(loadLocales().map(({ code, copy, docs, pages }) => [code, { ...copy, docs, pages }]));
