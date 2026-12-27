# Usage guide

`turbotokens` defaults to a daily report across detected agents. Add an agent name to read only that source, such as `turbotokens claude daily` or `turbotokens codex session`.

Moving an existing app or script? See [migrating from ccusage](migrating-from-ccusage.md) for command mappings, JSON checks, and a subprocess example.

## Reports

| Command | Grouping or purpose |
| --- | --- |
| `daily` | Calendar day |
| [`models`](#find-a-model) | Local model ranking and per-agent usage (v1.4.1+) |
| `weekly` | Calendar week |
| `monthly` | Calendar month |
| `session` | Agent session |
| `blocks` | Claude usage in five-hour billing blocks |
| `limits` | Available Claude, Codex, Antigravity, and Gemini CLI subscription windows and reset times |
| `doctor` | Detected data, cache health, and pricing diagnostics |
| [`cloud`](#cloud-usage) | Read Claude Code cloud sessions and estimate ChatGPT usage by month or day and model |
| [`chat import`](#import-chat-exports) | Estimate tokens in a chat export by UTC day, app and model (v1.6.0+) |

```sh
turbotokens daily --since 20260901 --until 20260930
turbotokens daily --timezone America/Los_Angeles
turbotokens daily --json --by-agent
turbotokens claude daily --breakdown
turbotokens daily --sections daily,weekly,monthly --json
```

`--since` and `--until` include both dates. Unified reports also accept hyphenated dates. Flags vary by command and agent. Use the relevant `--help` to check availability.

`--last 7` on a daily report starts six calendar days before today in the selected time zone. Through v1.3.0, `--last` sets only the start date, so a machine with a fast clock can contribute future dates. To check an exact week on those versions, use both dates instead, for example `turbotokens daily --since 20261201 --until 20261207 --timezone UTC`.

The token total can include input, output, cache creation, and cache reads, depending on the source. Costs use recorded costs or model rates according to the adapter and calculation mode. Missing usage or unknown model pricing can make a report incomplete. Inspect `doctor` and the source agent's output when totals look unexpected.

### Checking estimates before publication

Starting in v1.4.0, daily, weekly, monthly and session reports warn on stderr when a reader flags a model with missing pricing. Those tokens still count. Only the usage with a known cost contributes to the estimate. Keep stderr separate from JSON.

For a script that publishes costs, set `TURBOTOKENS_REQUIRE_PRICING=1` and check the exit status before replacing the last good report.

```sh
TURBOTOKENS_REQUIRE_PRICING=1 turbotokens daily --json --offline
```

If the selected rows contain flagged usage, this setting makes `--json` and `--jq` exit unsuccessfully with empty stdout. Try a pricing refresh by omitting `--offline`, or supply the model's known rates in `defaults.pricingOverrides`. A recorded zero in Claude's auto mode and an explicit free rate are valid. Use `--no-cost` for a token-only report.

The pricing check covers missing rates flagged by readers, including Claude
usage marked `<synthetic>` that has no recorded price. This marker stays out
of the public model breakdown. An explicit unknown Antigravity ID stays
unpriced until it can be matched to a model. A checkpoint with no model
can inherit the preceding turn. The check cannot validate provider bills or
detect missing files.

For automated publication, keep the last accepted, unfiltered unified
`monthly --json --by-agent` report. Compare each new scan to that file using
the same timezone, sources, filters and pricing mode.

```sh
TURBOTOKENS_PREVIOUS_MONTHLY=accepted.json TURBOTOKENS_REQUIRE_PRICING=1 \
  turbotokens monthly --json --by-agent --offline --timezone UTC >candidate.json
```

Use a different file for the candidate. Shell redirection truncates its target
before the command runs. The comparison reads the previous file and never
updates it. Check the exit status before accepting the candidate. On a failed
check the command exits with empty stdout before applying any jq filter.

The comparison rejects missing months, agents or models and lower token
totals. It flags cost decreases of more than half a cent. When token
counts stay the same, it flags increases over half a cent too. Every
new month, agent and model must have a valid, nonnegative cost.

Through v1.4.0 the check combines each model's four token categories.
Version 1.4.1 checks input, output, cache creation and cache reads
separately for each agent and model within a month. For example, adding
2,000 input tokens cannot hide the loss of 900 cache reads. The check
also tracks usage without a model name and tokens included only in an
agent's total, such as Grok reasoning. The saved report's category counts
must agree across its monthly, agent and model breakdowns. Codex retains
the provider's reported total, which can differ from the category sum.

Saved JSON omits per-model reasoning counts. If only reasoning grows,
the check can confirm growth when a model's new reasoning count exceeds
the entire agent's previous count. Otherwise, a price increase above
the tolerance still requires review.

Review both reports before accepting a new baseline. A legitimate rename
or correction can trigger review. New usage in the same category, model,
agent and month can still mask a missing event. This option covers unified
monthly JSON commands only.

## Find a model

With [Turbo Tokens v1.4.1 or later](installation.md), search across agents for a model ID or part of its name.

```sh
turbotokens models --match astra --last 30 --timezone UTC --offline
```

Search ignores case and keeps each model’s **rank across the whole period**. If two matches rank 129 and 130, you’ll see both. The local report has no row limit.

**Comparing with Commits?** Older collectors truncate uploads to 128 model rows. Newer uploads depend on the row limits set by the collector and server, plus the maximum request size. Dates, filters and rankings can also differ.

| Question | Options |
| --- | --- |
| Which models handled the most tokens? | Omit `--match` for the full list, ordered by tokens |
| Which model generated the most output? | `--sort output` |
| Which had the highest known cost? | `--sort cost` |
| Where did this model run? | `--match NAME` shows dates and contributing agents |
| Which IDs did the reader find without showing costs? | `--no-cost` omits prices and fee-only rows |

**If a model is missing**, remove the date filter and try a shorter substring. The reader uses the reported model ID after configured aliases. For OpenRouter, search for the model that served the request. Check `turbotokens doctor` if the whole agent is missing.

### Read the JSON

```sh
turbotokens models --sort output --last 7 --offline --json
```

| Field | Meaning |
| --- | --- |
| `modelCount` and `totals` | Named models and all usage in the date range, before search |
| `matchedTotals` | Sum of the returned model rows |
| `unattributed` | Usage with no reliable model allocation. Already included in `totals` |
| `models[].agents` | Each agent’s contribution to this model. Already included in the model total |
| `firstSeen`, `lastSeen`, `activeDays` | First date, last date and distinct report days for a model, including days with only fees |
| `cacheReadShare` | Cache reads divided by input, cache writes and cache reads combined. Null when there was no input |
| `totalCost`, `costIsPartial` | Known charges and estimates in USD. True means at least one charge or rate is missing |
| `costPer1KOutput` | Known cost per 1,000 output tokens. Null for missing prices or no output |

Ranks start at 1. Ties use the model ID. Cost ranking compares known amounts to 12 decimal places. `--order asc` reverses the display and keeps ranks fixed. A partial cost can understate spend. [Require complete pricing](#checking-estimates-before-publication) to reject incomplete JSON before writing it.

Keep exports private. Model names and usage dates can identify local work, even with `--no-cost`.

## Cloud usage

Run `turbotokens cloud` to add usage that has no log on this computer. Only this command reads provider history. It uses the available sign-ins and never writes or refreshes them.

```sh
turbotokens cloud
turbotokens cloud --daily --json
turbotokens monthly --by-agent --json --offline
turbotokens monthly --no-cloud
turbotokens cloud --forget
```

- **Claude Code (cloud)** uses the same sign-in as `limits`. It checks `CLAUDE_CODE_OAUTH_TOKEN`, then `.credentials.json` in `CLAUDE_CONFIG_DIR` or the default `~/.config/claude` and `~/.claude` directories. It reads the profile, session list and events from `api.anthropic.com`. It skips local bridge sessions and ordinary Claude chats. A drop in any model counter starts a new process after combining models that differ only by the `[1m]` suffix. For each process, model and token category, Turbo Tokens takes the larger of the final cumulative result and the sum of unique assistant messages, including helpers. Result increases count on the result’s UTC day. Any excess from messages counts on the last message’s UTC day. New messages after the final result count separately.
- **ChatGPT ≈** uses the sign-in from `auth.json` in `CODEX_HOME` or `~/.codex` to read conversation lists and message trees from `chatgpt.com`. The first assistant piece after user or tool content reads the context on that branch. Further pieces of the same answer add output only, including thoughts and code. Hidden and system text contributes context without starting a call. Images count as 1,000 tokens each. It counts new context as input and reused context as cache reads. When context exceeds the window it starts again at a tenth of the window plus the overflow, repeating as needed. Windows are 54,000 tokens for Instant, 400,000 for Pro and 256,000 otherwise.

The table groups tokens by UTC month, source and model. Use `--daily` for UTC days. `--json` prints an array of rows with a `day` or `month`, `source`, `model`, `rule` (counting version), `estimated`, `inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheCreationTokens` and `totalTokens`. Progress goes to stderr. Press Ctrl-C to stop.

Run the command again to check the lists and continue from the last complete session. Changed sessions replace their previous counts. If Claude Code events lag behind the session list or a ChatGPT reply is unreadable, Turbo Tokens keeps the last complete counts and retries that session on the next run. If a sign-in expires, sign in again with the corresponding CLI.

Unified reports include saved counts and apply the usual model prices, even offline. Each call determines its own long-context tier. If a Claude Code result has no message breakdown, the estimate uses the increase since the previous result for that model. Since the file stores only UTC days, `--timezone` leaves those days unchanged. Use `--no-cloud` or set `TURBOTOKENS_NO_CLOUD=1` to exclude both sources. When adding reports from several computers, include shared account usage on only one computer.

The file is `$XDG_STATE_HOME/turbotokens/cloud.json` or `~/.local/state/turbotokens/cloud.json` (mode 0600 on Unix). It contains token counts by UTC day, source, model and pricing tier, the counting version, a random salt, and hashed session and change markers. Counts remain available across sign-in changes.

While a newer Claude Code history is pending, a private `cloud.pending` file beside the snapshot stores the salt, hashed session keys and the latest sequence numbers. This prevents a stale listing from replacing the saved count after an interruption. After an interrupted update, the last saved count stays in place until the events reach the pending sequence. If the retry contains tokens, at least one event reporting tokens must have a sequence number. A numbered system event alone cannot establish when those tokens were used. If a retry includes unnumbered tokens and repeats the last saved usage position, Turbo Tokens keeps the previous count until a later scan confirms the increase. This can delay reporting if the service never numbers the added usage. The file disappears when all pending histories catch up. No sign-ins, messages, titles, URLs or raw identifiers are saved. Run `turbotokens cloud --forget` to remove both files locally without contacting either provider.

## Import chat exports

In v1.6.0 and later, extract `conversations.json` from a ChatGPT, Claude or DeepSeek export, or `prod-grok-backend.json` from a Grok export. Pass the extracted file directly. This command reads one export and keeps its estimates separate from agent reports.

```sh
turbotokens chat import conversations.json
turbotokens chat import conversations.json --v2 --json
turbotokens chat import prod-grok-backend.json --v2 --json
```

The summary estimates usage for the entire export. Consecutive pieces of one answer share an input read. Each tool result can trigger another read. Edits use only the context on their own branch. The model's context window limits each read, and the summary separates new input from cached tokens. Images count as 1,000 tokens each. Counts can differ from a provider's records when the export omits context or groups several tool calls together.

Use `--v2 --json` to preview the same rows that `--push` sends. The upload window runs from 400 days before today through tomorrow, inclusive, in UTC. Each version 2 row includes `rule` and `cache_read`. Add `input`, `cache_read` and `output` to get the total tokens. Warnings about skipped or capped rows go to stderr.

Version 2 includes visible reply images and extracted attachment text in the assistant's output. Tool results contribute context for later calls.

For compatibility, bare `--json` still produces the original estimates and version 1 format with a 799-day lookback. With `--push --json`, stdout contains the version 2 payload after a successful upload.

**Upload a complete export.** Each row covers one UTC day, app and model. A newer counting rule replaces the entire matching row, even when the new estimate is lower. If you import just one of several conversations in that row, the others can disappear from the total. For a partial file, omit `--push` to keep the estimate local.

If a partial upload lowered a count, submitting a complete export with the current rule can restore missing usage for the same row. Retrying an older rule cannot restore it. If a conversation moves to another day or model, its old row can remain alongside the new one. The upload omits conversation IDs, so the server cannot tell whether the two rows describe the same conversation.

To upload, set `COMMITS_SH_DEVICE_TOKEN` in your environment and add `--push`. Turbo Tokens sends aggregates to commits.sh in batches of up to 2,000 rows, waiting 61 seconds between batches. The payload omits messages, titles and conversation IDs. Only use `--endpoint` with a service you trust to receive your device token.

If the server refuses any rows or returns an unreadable receipt, the command stops before the next batch and exits with an error. The server may already have accepted other rows. An unchanged upload can succeed with zero new rows stored.

## Offline dashboard

Open the [self-contained example](../examples/dashboard.html) in a browser and select **Import JSON**. The native v1.2.1 CLI can already export the required format. Use the same timezone and a unique filename on each device.

```sh
turbotokens daily --last 30 --offline --timezone UTC --by-agent --json > laptop.json
```

Turbo Tokens v1.3.0 and later can create the HTML directly.

```sh
turbotokens dashboard --last 30 --timezone UTC --out report.html
turbotokens dashboard --since 2026-12-01 --until 2026-12-07 --no-cost --out week.html
turbotokens dashboard --demo --out sample.html
```

The default output path is `turbotokens.html`. Existing files are protected. `--out -` writes to stdout. The command runs offline. `--demo` skips agent discovery. A personal HTML export can include device or model identifiers and usage dates. See the [data guide](../examples/README.md#interpret-the-numbers) for metric definitions and limitations.

### Read a cost subtotal

| Receipt | What the dashboard shows |
| --- | --- |
| Confirmed zero charge | $0 |
| A charge is missing | Known subtotal, with affected comparisons left blank |
| A paid request with zero tokens | The fee still contributes to the cost for that day |

Use v1.4.1 for the fee-only day fix. A mixed fleet can still understate costs when an older reader omits a charge. [Compare separate histories](../examples/README.md#bring-your-own-history) with the same date range and pricing settings.

## Choose a local source

Weekly reports for OpenRouter, Grok Bot, T3 Code and Hermes start on Monday, like the combined report. Muse and ZCode keep their Sunday start. In v1.4.0 and later, `--last 1` respects those boundaries. Use explicit dates when comparing reports with different weekly calendars.

Use [Turbo Tokens v1.4.0 or later](installation.md) or [build from source](../README.md#build-from-source). Type `turbotokens stream --help` to check the selected binary. The extra readers use the existing foreground command. Nothing needs to run after you quit it.

| Command | Where usage comes from | When the count moves |
| --- | --- | --- |
| `turbotokens openrouter daily --offline --json` | [Codie receipts](../rust/adapters/openrouter) in the local harness directory | When a request returns reconciled usage |
| `turbotokens t3code daily --offline --json` | [Strong T3 Code v2 links](../rust/adapters/t3code) to local Claude Code and Codex files | When those native files or links change |
| `turbotokens hermes daily --offline --json` | [Hermes](../rust/adapters/hermes) session and model counters in `state.db` | When the local transaction commits |
| `turbotokens muse daily --offline --json` | [Muse](../rust/adapters/muse) session and subagent logs | When a complete record arrives |
| `turbotokens grokbot daily --offline --json` | [Grok Bot](../rust/adapters/grokbot) slots in one file named by `GROK_BOT_USAGE_CSV` | When you refresh the export |

OpenRouter here is a route used by Codie. An account total could also include calls from Hermes or other agents already counted. Turbo Tokens reads the Codie receipts and leaves account-wide reconciliation to you. [Run the model comparison](../examples/README.md#compare-codie-models) with no account.

T3 is a view of native provider history. It may include earlier activity outside T3. Check `coverage` before relying on it. The combined report counts those native files once and never scans the T3 database.

For recorded charges in the OpenRouter and Grok Bot reports, check `billing.complete`. A partial total includes only known charges. The combined `daily --json` report sends pricing warnings to stderr. If your script reads only stdout, require complete pricing and check the exit status before saving the result.

```sh
TURBOTOKENS_REQUIRE_PRICING=1 turbotokens daily --json --offline --timezone UTC
```

Missing prices stop this command before it writes JSON. For token counts alone, add `--no-cost`.

## Live mode

Grok live mode and `stream` require **v1.1.3 or newer**. Antigravity (`antigravity` or `agy`) and Gemini CLI (`gemini`) live/stream support arrived in **v1.2.0** (with `gemini weekly`, `gemini limits`, `antigravity statusline`, and Antigravity capacity estimates in **v1.2.1**).

Watch today's tokens and estimated spend in the terminal:

```sh
turbotokens live
turbotokens live --agent codex
turbotokens live --agent grok
turbotokens live --agent antigravity
turbotokens live --agent gemini
turbotokens live --interval 250
```

In v1.3.0 live mode follows **Claude Code** (default), **Codex**, **Grok Build**, **Antigravity**, or **Gemini CLI**. [v1.4.0 and later](#choose-a-local-source) also accept `openrouter`, `t3code`, `muse`, `hermes` and `grokbot`. It polls every 100 ms by default. The time until an event appears also depends on when the agent writes its log. Grok live tails `~/.grok/logs/unified.jsonl` and uses per-session `events.jsonl` files for model names.

Press Ctrl-C to stop.

### Wake on writes on macOS

On macOS with Turbo Tokens 1.5.0 or later, try either command.

```sh
turbotokens stream --agent claude --on-write --totals --no-cost --offline
turbotokens live --agent codex --on-write --offline
```

While the command is running, writes to up to 16 recently active logs can wake the reader early. The usual scan handles new files, replacements and systems with too few available file descriptors. `--interval` still defaults to 100 ms. Stop with Control-C.

Heavy activity can use more CPU. The reader groups bursts according to how long the previous scan took. Agents can buffer a whole response before reporting usage. For a rate chart, timestamp each received update and plot the increase in `outputTokens`. Track each device, source and date separately.

**Codex forks.** To avoid counting a copied opening twice, the first usage in a fresh fork can wait for the next usage, a session boundary or the first scan after one second. This can affect the initial reading. At startup, a settled file with a single entry counts immediately.

If you restore part of the parent history after the reader has already classified the fork, the current stream can diverge from a fresh report. Finish restoring the files, restart the stream and use the new snapshot as your baseline. Check incomplete usage fields before relying on a total. For instance, a contradictory cumulative total can make a daily report disagree with the stream.

### Track current totals

For a counter or chart, use `--totals` with Turbo Tokens v1.3.0 or later.

```sh
turbotokens stream --agent codex --timezone UTC --totals --offline
turbotokens stream --agent claude --timezone UTC --totals --offline --no-cost
```

The first line covers today so far in the selected time zone. For a historical range, use `daily --json --since YYYYMMDD --until YYYYMMDD`. Replace the current total on receipt of the next line for that device, agent and date. The stream sends updates on changes, day boundaries and approximately every 15 seconds while idle. The configured check interval can delay a heartbeat. Treat a missing or stale collector separately from one reporting zero activity.

The rate covers new observed tokens over up to five minutes, with a minimum denominator of one minute. Startup history contributes to the daily total only.

#### Is a zero charge real?

| Optional field | What it counts |
| --- | --- |
| `zeroCostTokens` | Tokens on records with a zero estimate. This includes missing rates. |
| `zeroChargeTokens` | The portion of `zeroCostTokens` that [Codie receipts](../rust/adapters/openrouter/README.md) explicitly price at $0. |
| `unpricedRows` | OpenRouter receipts without a charge. A failed request can have zero tokens and still count here. |

Use `stream --agent openrouter --totals` or `--insights` in v1.4.0 or later. These fields appear only when positive. A raw stream event with `cost: 0` can mean either a free request or a missing charge. `--no-cost` omits all billing fields.

[Wire format](../examples/README.md#read-the-live-feed) · [Multi-device example](../examples/live.mjs)

### Measure recent activity

Available in v1.4.0 and later. Check for `--insights` in
`turbotokens stream --help` before using this with a packaged binary.

```sh
turbotokens stream --agent codex --insights --offline
turbotokens stream --agent claude --insights --offline --no-cost
turbotokens stream --agent antigravity --insights --offline
```

`--insights` implies `--totals` and adds an `insights` object. It includes
model names. Session IDs, project paths and messages stay out of the feed.
`--no-cost` hides costs and zero-price counters at every level.

| Question | Fields |
| --- | --- |
| Is the agent active? | Check the collector's `observedAt` first. Ignore a sample older than 90 seconds. `activeWithin90s` checks usage time at that observation. `lastActivityInWindowAt` is null after five idle minutes. |
| How fast is it consuming tokens? | `tokensPerSecond60s` divides all usage over the previous 60 seconds by 60. `outputTokensPerSecond60s` counts just generated output. Both include idle time. Neither measures model decoding speed. |
| Was this a burst? | `tokensByMinute` gives five trailing one-minute buckets, oldest first. Their sum matches `last300s.totalTokens`. The final bucket matches `last60s.totalTokens`. |
| How much of the prompt came from cache? | `cacheReadShareToday` divides cache reads by uncached input plus cache reads and writes. It is null when there are no input tokens. `last60s`, `last300s` and each row of `modelsToday` include the same ratio for that group. |
| Where did my budget go? | `modelsToday` lists today's usage by model, largest token count first. [Check price coverage](#is-a-zero-charge-real) before comparing costs. `unattributedModelTokensToday` counts tokens without a usable model label. |

Codex exec records and Antigravity turns dated only by file modification
time count toward their report day and stay out of the activity windows.
The windows use source timestamps, including recent history available at
startup. A reader restart can show 120 recent tokens and a top-level
`tokensPerMinute` of zero. This rate measures arrivals since startup.
Since v1.4.0 it excludes newly discovered events older than 90 seconds and events
with future timestamps. Both still count toward their dated totals.
The 60- and 300-second windows cross midnight, while today's
breakdown resets in the chosen time zone. Replace each snapshot in full.

The [v1.4.1 live viewer](../examples/README.md#compare-machines-and-models) updates the active count as soon as the last recorded activity falls outside the 90-second window. A heartbeat alone keeps the reader connected without extending its activity.

### Check when usage happened

```sh
turbotokens stream --agent openrouter --insights --offline
turbotokens stream --agent t3code --insights --offline
turbotokens stream --agent hermes --insights --offline
turbotokens stream --agent muse --insights --offline
GROK_BOT_USAGE_CSV="$HOME/Downloads/usage.csv" turbotokens stream --agent grokbot --insights --offline
```

A collector can have a fresh heartbeat while the agent is idle. In a raw feed check `timeSource` and `reportDate`. A `date` or `fileDay` event has `timestamp: null`. A Hermes `sessionStart` identifies the reporting day. Only newly observed counter growth with a usable `lastSeen` time enters the activity windows. A restart preserves daily totals and begins a fresh observation window for those cumulative counters.

A replacement export, a provider correction, a revised price or a link removal can change totals without producing a new usage event. Build counters from `--totals` or `--insights`. Raw streams are useful for inspecting arrivals and cannot express all corrections. When a selected input becomes unreadable, the reader stops sending totals and retries. Expire the last observation after 90 seconds.

### Stream token events

The `stream` command and the `agent` and `totalTokens` usage-event fields require **v1.1.3 or newer** (`v1.2.0+` for `--agent antigravity` and `--agent gemini`). See [installation](installation.md) for the currently published version.

For scripts, pipes, and other tools, read a newline-delimited JSON feed:

```sh
turbotokens stream
turbotokens stream --agent grok
turbotokens stream --agent antigravity
turbotokens stream --agent gemini
turbotokens live --json          # same feed
```

The feed starts with a `type: "snapshot"` object containing today's totals. It
then emits accepted usage records from existing history, followed by records
read as the files grow. Each `type: "usage"` line looks like:

```json
{
  "type": "usage",
  "timestamp": "2026-12-12T03:35:40.365Z",
  "agent": "claude",
  "project": "replay",
  "sessionId": "session",
  "model": "claude-opus-5-5",
  "inputTokens": 10,
  "outputTokens": 20,
  "cacheCreationTokens": 30,
  "cacheReadTokens": 40,
  "totalTokens": 100,
  "cost": 0.000598
}
```

In v1.3.0 `agent` is `claude`, `codex`, `grok`, `antigravity` or `gemini`. See [local sources](#choose-a-local-source) for the additional names supported in v1.4.0 and later. `totalTokens` is input + output + cache creation + cache read. `cost` is an estimate in USD. A broken pipe (`| head`) is a clean stop.

```sh
# Inspect usage records, excluding the startup snapshot
turbotokens stream | jq --unbuffered -c 'select(.type == "usage") | {time: .timestamp, model, tokens: .totalTokens, cost}'
```

Filter on `type` before consuming records. Adding the startup snapshot to the
usage records counts historical usage twice. The example above comes from the
[synthetic stream replay](../rust/bench/results/2026-12-12/source-live.json).

In v1.2.1 a Claude replacement can update a report silently. Starting in
v1.3.0, when the same response grows in place, the stream emits just the
increase across token categories. A repeated final block contributes zero.
Corrections that decrease counts or change attribution can still affect
totals without a corresponding event. Reconcile against [current totals](#track-current-totals),
a fresh JSON report or the [Prometheus gauges](#prometheus-metrics).
Events can include project and session identifiers. Review them before sharing.

On a TTY, `turbotokens live` is the dashboard. Piped or `--json` / `stream` is the machine feed.

### Budget alerts

```sh
turbotokens live --alert-cost 25 --webhook https://example.com/usage-alerts
turbotokens stream --alert-tokens 1000000 --webhook https://example.com/usage-alerts
```

The webhook receives a JSON body. Alerts also print on stderr when streaming so stdout stays a clean event feed:

```json
{
  "type": "alert",
  "metric": "cost",
  "threshold": 25,
  "value": 25.4,
  "date": "2026-09-07"
}
```

`metric` is `cost` or `tokens`. Services such as Slack or Discord need a small adapter. Alerts notify you; they do not stop the coding agent.

### Prometheus metrics

```sh
turbotokens live --serve 127.0.0.1:9090
turbotokens stream --serve 127.0.0.1:9090
curl -s http://127.0.0.1:9090/metrics
```

Gauges for today's usage:

| Metric | Meaning |
| --- | --- |
| `turbotokens_tokens_total{kind=...}` | Today's tokens by `input`, `output`, `cache_creation`, `cache_read` |
| `turbotokens_cost_usd_total` | Today's estimated cost in USD |
| `turbotokens_tokens_per_minute` | Burn rate over the trailing 5 minutes |
| `turbotokens_model_tokens_total{model=...}` | Today's tokens by model |
| `turbotokens_sessions_active` | Sessions with activity in the last 5 minutes |
| `turbotokens_files_watched` | JSONL log files currently tracked |

## Heatmap and yearly summary

```sh
turbotokens heatmap
turbotokens heatmap --cost --since 20260101 --until 20261231
turbotokens heatmap --svg heatmap.svg
turbotokens wrapped --year 2026
turbotokens wrapped --year 2026 --svg wrapped.svg
```

The heatmap defaults to the past year. Wrapped reports token totals, estimated cost, active days, the busiest day, longest streak, top model and project when available, and usage by agent. Both support `--json`.

SVG exports contain usage statistics. Review project names and other visible details before sharing them.

## Import an existing report

Render a ccusage daily, monthly, or session JSON export:

```sh
turbotokens import report.json
```

Import uses the exported report rather than reading the original agent logs.

## Repeated reports

Claude and Codex reports cache parsed records by file. A `models` run prepares both sources for `session`. Claude marks daily-only progress records so they stay out of session totals. Codex checks copies and fork parents against the current set of files on every run.

On macOS, an unchanged log with a reliable write generation needs only metadata checks. A writable mapping or unavailable generation can force a rescan. Other systems verify the contents before trusting an exact hit. When a log grows, the reader checks the old bytes before parsing from the last complete line. That catches an edit followed by an append.

The first scan after upgrading builds one new parse entry per log. Its size depends on the accounting records in that log. There is no fixed byte limit. Each full scan removes entries for paths that disappeared, including the former paths of archived Codex sessions. Switching source directories can therefore make the next scan cold. The separate Claude entries from 1.6.0 remain available for downgrades.

Claude also reuses cached days for eligible unfiltered offline weekly and monthly reports. To bypass the caches for diagnosis, run the same command with `TURBOTOKENS_CACHE=off`.

```sh
TURBOTOKENS_CACHE=off turbotokens claude daily --offline --json
```

Use `TURBOTOKENS_CACHE_DIR` to choose a separate cache directory. On Unix, a resident index daemon can serve compatible Claude daily reports from memory:

```sh
turbotokens daemon start
turbotokens daemon status
turbotokens daemon stop
```

See `turbotokens daemon --help` for its lifecycle commands.

The daemon uses a private `~/.turbotokens/daemon` directory on Unix. It serves a
report only when the log directories, cost mode, effective timezone, offline
setting, and pricing overrides match; other requests load directly. `daemon stop`
requires a responding daemon whose socket and PID record agree. Files left by
older versions in the temporary directory are ignored.

## Shell completion

```sh
turbotokens completions zsh
```

The command prints a completion script. Install it in the completion directory used by your shell.

## Subscription limits

Check remaining 5-hour and weekly quota pools across installed subscription tools:

```sh
turbotokens limits
turbotokens antigravity limits --json
turbotokens gemini limits --json
```

Active Antigravity windows include `estimatedRemainingTokens` and `estimatedRemainingCostUsd` capacity estimates alongside `utilizationPercent`, `remainingPercent`, and `resetsAt` (`v1.2.1+`).

## Claude Code and Antigravity status line

Merge this entry into Claude Code's `settings.json`, or set `"command": "turbotokens antigravity statusline"` (`v1.2.1+`) in `~/.gemini/antigravity-cli/settings.json`, preserving your other settings:

```json
{
  "statusLine": {
    "type": "command",
    "command": "turbotokens statusline"
  }
}
```

Both tools send JSON describing the active session on standard input. The output includes usage and cost information. Offline pricing is the default; `--visual-burn-rate text` adds a burn-rate indicator. Run `turbotokens statusline --help` for cost-source, context-threshold, and cache options.
