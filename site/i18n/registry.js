// SPDX-License-Identifier: GPL-3.0-or-later
// Every language the site can publish, in switcher order. A language goes live
// when `locales/<code>/` holds its files; this list never changes for that.
// `script` selects the web font: Archivo and JetBrains Mono only cover Western
// European Latin, so "extended" locales are set in Inter.
const languages = [
  { code: "en", label: "English", ogLocale: "en_US" },
  { code: "fr", label: "Français", ogLocale: "fr_CA" },
  { code: "de", label: "Deutsch", ogLocale: "de_DE" },
  { code: "es", label: "Español", ogLocale: "es_ES" },
  { code: "it", label: "Italiano", ogLocale: "it_IT" },
  { code: "pt-BR", label: "Português (Brasil)", ogLocale: "pt_BR" },
  { code: "nl", label: "Nederlands", ogLocale: "nl_NL" },
  { code: "pl", label: "Polski", ogLocale: "pl_PL", script: "extended" },
  { code: "uk", label: "Українська", ogLocale: "uk_UA", script: "extended" },
  { code: "ru", label: "Русский", ogLocale: "ru_RU", script: "extended" },
];

export const defaultCode = "en";

export default languages.map((language) => ({
  script: "latin",
  ...language,
  htmlLang: language.code,
  dir: language.code === defaultCode ? "" : `${language.code.toLowerCase()}/`,
}));
