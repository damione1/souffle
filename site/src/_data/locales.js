/** The languages being published. See i18n/README.md to add one. */
import { describe, loadLocales } from "../../i18n/load.js";

export default () => loadLocales().map(describe);
