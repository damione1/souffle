import { loadLocales } from "../../i18n/load.js";

export default () => Object.fromEntries(loadLocales().map(({ code, contact }) => [code, contact]));
