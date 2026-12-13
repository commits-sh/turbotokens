# Grok Bot exports

Use one Cursor usage CSV that contains Grok Bot model slots. For the Grok Build CLI, use the separate [Grok reader](../grok).

```sh
export GROK_BOT_USAGE_CSV="$HOME/Downloads/usage.csv"
turbotokens grokbot daily --offline
turbotokens grokbot weekly --json --offline
turbotokens grokbot monthly --json --offline
turbotokens stream --agent grokbot --insights --offline
```

An explicit file also contributes to combined reports. Unset `GROK_BOT_USAGE_CSV` to exclude it. The reader never searches Downloads or signs in. Replace the file with a refreshed export for the time range you need. The live view updates when that file changes. A snapshot can lose old rows when the export range moves.

## What counts

The expected columns are `Date`, `Model`, `Input (w/ Cache Write)`, `Input (w/o Cache Write)`, `Cache Read`, `Output Tokens`, `Total Tokens` and `Cost`. Order can vary. Other columns are ignored. Only recognized Grok Bot and `bot.` or `bot-` slots count. Operations slots and other Cursor models are excluded.

| Example field | Tokens |
| --- | ---: |
| Input including writes | 150 |
| Uncached input | 100 |
| Cache writes by subtraction | 50 |
| Cache reads | 200 |
| Output | 20 |
| Total | 370 |

A row whose total does not reconcile fails the report. A nonnumeric charge such as `Included` stays unknown. Numeric zero stays zero. See `billing.complete` in JSON. Dates without a time retain the named day in every time zone. They count toward daily usage and never drive the recent rate. `export.dayOnlyRecords` shows how many such rows are in the filtered report.

There is no per-request or session identifier in this format. Identical rows in one file can be different turns. Turbo Tokens preserves their multiplicity. Use [replacement totals](../../../docs/usage.md#track-current-totals) when a revised export corrects earlier rows.
