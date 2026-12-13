# Hermes Agent

Read local Hermes session balances, including sessions that switched models. Set `HERMES_HOME` to a Hermes home directory or a comma-separated list. The default file is `~/.hermes/state.db`.

```sh
turbotokens hermes daily --offline --json
turbotokens hermes monthly --offline
turbotokens hermes session --offline
```

Session reports include the local session ID. Use a daily or monthly report to share totals without those IDs.

The [source build](../../../README.md#build-from-source) also supports weekly reports, current counters and recent activity.

```sh
turbotokens hermes weekly --offline
turbotokens stream --agent hermes --insights --offline
```

## Count one session once

The adapter opens SQLite read-only and reads the accounting columns in one transaction. It groups `session_model_usage` by session, model and provider when the table is available. Current Hermes balances include reasoning in output. The adapter keeps the previous calculation for older session-only databases. See the [Hermes model breakdown](https://github.com/NousResearch/hermes-agent/blob/main/agent/insights.py) and [SQLite schema](https://github.com/NousResearch/hermes-agent/blob/main/persistence/sqlite/_schema_ddl.py).

| If the session reports | And its model records explain | Count |
| --- | --- | --- |
| 100 input, 30 output | 60 input, 20 output | The model records plus 40 input and 10 output on the session model |
| 100 input, 30 output | 100 input, 30 output | Only the model records |
| 100 input, 30 output | 110 input, 35 output | All 110 input and 35 output, including work outside the primary loop |

The same subtraction applies independently to cache reads and writes. Message counts belong to the session. A positive actual charge takes precedence over an estimate in the current ledger. A recorded balance covers the part already explained by model costs. Any remaining charge without tokens appears under `unattributed`. Repeated session IDs across homes count once.

## Read the clock

The reporting date comes from the session start. A session that continues past midnight can produce recent activity while its balance belongs to yesterday. An opening balance has no per-turn times. While the reader is attached, a positive counter change with a valid `last_seen` can enter the recent window. Cache reclassifications and downward corrections revise the observed growth. A restart begins with no observed growth.

Use [replacement snapshots](../../../docs/usage.md#track-current-totals) for counters. A Hermes session routed through OpenRouter stays in Hermes. The separate [Codie reader](../openrouter) sees only the receipts Codie writes.
