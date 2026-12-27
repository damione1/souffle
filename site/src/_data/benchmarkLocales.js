import { describe, loadLocales } from "../../i18n/load.js";

export default () => loadLocales().filter(({ hasBenchmark }) => hasBenchmark).map(describe);
