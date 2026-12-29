# Studies

One directory per study. Its name is its address, `/research/<name>/`: choose it
well, it must not change once online. The site finds the directory by itself. It
builds the page in each language, the card on `/research/`, the sitemap entry and
the structured data. No template to edit.

## Files

| File | Content |
| --- | --- |
| `publication.json` | `status`, `versions` (number and date, oldest first), `links` (data, code, preprint, DOI), `references`, and `data` when the data are public |
| `results.json` | The numbers. Leave it out when the study has none |
| `en.json`, `fr.json` | The texts. Same keys in both, and the build checks it |

Copy the files of `synthetic-speech-benchmark/` and replace the content.

## Publish a study

1. Create the directory with `"status": "draft"`. A draft is in no page, no menu
   and no sitemap. Preview it with `SITE_DRAFTS=1 npm run dev`.
2. Write the texts. These sections are required, with these `id`:
   `abstract`, `method`, `results`, `limits`, `reproduce`, `interest`. Add others
   as needed. `notice` says who made the study, what AI tools did, what a person
   checked, and that nobody outside reviewed it, if that is the case.
3. In a sentence, write `{name}` for a number of `facts` in `results.json`. A
   block `{ "figure": "accuracy:fr" }` draws a chart or a table: the list is in
   `lib/benchmark.js`. `figure`, at the top of the file, is the chart of the card.
4. Set `status` to `published` and the date of version 1.0, then:

   ```sh
   npm run build && node scripts/freeze-study.mjs <name>
   npm test
   ```

   The record in `tests/published/` keeps the fingerprint of the numbers and every
   visible line. Commit it.
5. Update the sentence about work in progress (`ongoing` in
   `i18n/locales/<code>/research.json`), or remove it in each language when
   nothing is in progress.

## Correct a published study

Any change to its numbers or words makes the tests fail. Add an entry at the end of
`versions`, write its note under `versions` in each language, and run the two
commands of step 4 again. The first date and the older records stay. Never edit a
record by hand.

A chart or a label shared by several studies can also change their pages. If only
the presentation changes, undo it or give each study a new version that says so.

## Put a dataset on the Benchmark

Add a `benchmark` block to the texts. The results get their own page,
`/benchmark/<name>/`, and a choice of dataset appears on each Benchmark page. Two
datasets never share a chart.

`results.json` then needs:

- `models`: `key` and `name`. A key names the same model in every study.
- `languages`: `code`, `start` (the suggested model) and `rows`, with `key`,
  `rate`, `low`, `high`, `errors`, `words` and `versusStart` (`gap`, `low`,
  `high`, `p`, or `null` for the suggested model). `reviewed` is optional.
- `facts.outputsClean`: how many transcriptions count in the main result.

State the reading of each gap in `versusStart.verdict`: `notSeparated`,
`borderline`, `more` or `fewer`. Without it, the page applies the rule of the
synthetic speech study, which may not be yours.

Leave out what was not measured. The page then says "Not measured in this
dataset" for `wait` and `memory`. Never write a zero for it.

The home page, the comparison pages and `/benchmark/` show the study named by
`mainStudy` in `src/_data/site.json`. Changing it is a product decision: their
sentences were written for that study.
