# Site languages

`registry.js` lists every language the site can have. A language goes live when
its directory exists in `locales/`, named with its exact code (`de`, `pt-BR`).
Adding one touches nothing outside that directory. Its pages are published
under the lower-case code (`/pt-br/`), with the English slugs.

## Files

`locales/<code>/` holds:

| File | Content |
| --- | --- |
| `copy.json` | Homepage, navigation, footer, 404 page and the app mocks |
| `docs.json` | Documentation |
| `guides.json` | Guides, keyed by slug |
| `contact.json` | Contact page and form messages |
| `pages.json` | Dictation and meetings pages, `/dictation/` and `/meetings/` |
| `benchmark.json` | Optional results and comparisons, `/benchmark/` and every page under it, and the labels of the charts |
| `research.json` | Optional `/research/` page and the labels of the study pages. It goes with `benchmark.json`: without both, the language has none of these pages and links to the English ones. With both, each study in `research/` needs its text in that language too |
| `og.png` | Optional social image, 1200 x 630. English is used without it |

The first five JSON files are required. Copy them from `locales/en/` and translate the
values. The build stops, and names each path, when a file differs from English in
anything but its text.

## Rules

- Keep every key, list length, number and boolean. The values of `id`, `icon`,
  `mock`, `kind`, `who`, `colour` and `presence` are not text: leave them.
- Keep the HTML tags of a string, and what is inside `<code>`. A tag may move
  within the sentence. `<kbd>` holds a key: `Esc` takes its usual name in the
  language, but `⌘ ⇧ Space` stays, because the app shows it that way.
- Links stay the same, except that internal ones take the language directory:
  `href="/docs/"` becomes `href="/de/docs/"`, or `href="/pt-br/docs/"`.
- In `code` values, only lines starting with `#` may be translated.
- There are no plural forms: write the sentence for the number it contains.
- In `benchmark.json`, keep every `{name}`: the number comes from
  `research/synthetic-speech-benchmark/results.json`. So do `#` and `@` in the labels and units.
- No em-dashes.
- `hero.titleLines` is two short lines that the page fits to its width: the
  longer line sets the size, so keep them short and close in length. Keep
  `nav.*` labels short.
- `meta.title` and the page descriptions appear in search results: aim for 60 and
  160 characters.

## Names from the app

Anything the site quotes from the app must read exactly as in the app, in that
language. In `app-labels.json`, reference the stable Slint `msgid` (e.g.
`settings.interface.language`) or the native string field. `npm test` compares
the quoted text with
`app/souffle-slint/lang/<code>/LC_MESSAGES/souffle-slint.po` and
`app/src/i18n/<code>.rs`. The language must therefore be translated in the app
first. This prints what the app calls each name, then checks the copy:

```sh
node scripts/app-labels.mjs de
```

- Do not inflect a name. Build the sentence around it, for example by naming the
  "option" or the "button" first.
- Capitals are free only for names marked "any case", which the app shows in
  capitals.
- When the test and the app disagree, change the site, not the test.

A new quote of the app in the English copy has to be listed in
`app-labels.json`, or waived there with a reason.

## Checks

```sh
npm ci
node scripts/app-labels.mjs de   # names from the app
node scripts/og-images.mjs de    # draws locales/de/og.png, needs Chrome
npm test                         # build and every check
npm run dev                      # local preview
```

Polish, Ukrainian and Russian pages are set in Inter, the other languages in
Archivo. A test fails if a text uses a letter that Inter subset lacks.
