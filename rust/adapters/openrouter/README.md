# Codie via OpenRouter

See the model that answered, what OpenRouter charged and how long the answer took. This reader runs locally and needs no API key. It counts **Codie receipts only**. A Hermes run that used OpenRouter belongs to Hermes.

## Try six sample requests

With [Turbo Tokens v1.4.0 or later](../../../docs/installation.md) on your PATH, run this from the repository root.

```sh
OPENROUTER_USAGE_DIR="$PWD/examples/fixtures/openrouter" \
  turbotokens openrouter daily --offline --timezone UTC --json
```

[Compare the two reviewer models](../../../examples/README.md#compare-codie-models). To use your own receipts, leave out the directory override. Only builds of Codie that write `commits.openrouter.v1` receipts can supply this data.

```sh
turbotokens openrouter daily --last 7 --offline
turbotokens openrouter weekly --json --offline
turbotokens openrouter monthly --json --offline
turbotokens openrouter session --json --offline
turbotokens stream --agent openrouter --insights --offline
```

## Storage and identity

The reader selects the first configured location in this order.

1. `OPENROUTER_USAGE_DIR`, an explicit receipt directory.
2. `$COMMITS_HARNESS_DIR/usage/openrouter`.
3. `$XDG_STATE_HOME/commits.sh/harness/usage/openrouter`, falling back to `~/.local/state/commits.sh/harness/usage/openrouter`.

Each `YYYY-MM-DD.jsonl` file holds one JSON object per line. Use the UTC completion date for the filename. Reports group by the receipt timestamp in your chosen time zone. Here a session means a single generation. A copied receipt counts once. Two different records for the same generation stop the report. A truncated final line waits for the next write.

Starting in v1.4.1, `stream --agent openrouter` and `live --json --agent openrouter` apply `--since` and `--until` to both existing receipts and later imports. Both dates are inclusive in the chosen time zone. The opening snapshot covers only today's receipts in that range. For current totals, omit the date filters and use `--totals` or `--insights`.

## Write compatible receipts

Use the [example file](../../../examples/fixtures/openrouter/2026-12-12.jsonl) as a test vector. Keep prompts, replies, headers, keys, paths and account identifiers out of receipts. The generation hash is a stable identifier. Treat raw receipts and session reports as private.

| Field | Meaning |
| --- | --- |
| `schema`, `source`, `role` | `commits.openrouter.v1`, `codie` and an optional `lead`, `builder` or `reviewer`. Omit the role for an unassigned question. |
| `timestamp`, `generation` | Completion time with UTC offset and the lowercase SHA-256 hex digest of the provider generation ID. |
| `requestedModel`, `model` | Requested and returned catalog IDs. Both are retained when they differ. |
| `inputTokens` | Uncached prompt tokens. Subtract cache reads and writes from the inclusive prompt count. |
| `cacheReadTokens`, `cacheCreationTokens`, `outputTokens` | The other three disjoint buckets. All four must add up to `totalTokens`. |
| `reasoningTokens` | A subset of output. Never add it to the total. |
| `costUsd`, `byok` | [OpenRouter usage cost](https://openrouter.ai/docs/cookbook/administration/usage-accounting) and whether the request used a separate provider key. Use null for an unknown value. |
| `firstTokenMs`, `latencyMs` | Time to first visible text, or null, and elapsed request time. |
| `finish` | `stop`, `length`, `error`, `content_filter` or `unknown`. Include a failed request if the service returned valid usage. |

## Read the result

`billing.recordedCostUsd` adds up the known charges. A known zero contributes to `zeroChargeRows`. A missing charge increments `unpricedRows` and makes `complete` false. A separate upstream bill for a provider key can exist. Turbo Tokens never adds an upstream estimate on top. A connection failure before the provider reports usage can leave no receipt at all. Completeness describes the local records in the selected period.

`generations.byRoleAndModel` groups by role and served model for the entire filtered interval. A role of null identifies unassigned questions. Each group includes the request count, token split, finish counts, requested models and time distributions. The mean charge is null if any charge in the group is unknown. `--no-cost` removes billing details. Set `TURBOTOKENS_REQUIRE_PRICING=1` to fail a JSON export on unpriced records.

The receipt appears when the request settles. Live readings can lag streamed text. A privacy-preserving feed uses [replacement totals](../../../docs/usage.md#track-current-totals). Never add the same receipt directory from two synchronized devices.

### Check a live charge

| Receipt | Live totals and model breakdown |
| --- | --- |
| `costUsd: 0` with 130 tokens | Both `zeroCostTokens` and `zeroChargeTokens` increase by 130. |
| `costUsd: null` with 130 tokens | `zeroCostTokens` increases by 130. `unpricedRows` increases by one. |
| `costUsd: null` with zero tokens | Only `unpricedRows` increases. |

These counts also cover the last minute and five minutes in `--insights`. If the source corrects a missing charge to zero, the stream updates price coverage without counting another generation. Older readers cannot flag a missing charge on a zero-token request.

Conflicting receipts prevent startup. If a conflict appears during a stream, the reader pauses updates and retries until the conflict clears.
