# Build with Turbo Tokens

| Start with | You'll get | Requires |
| --- | --- | --- |
| [dashboard.html](dashboard.html) | A report you can open offline and fill with your own data | Browser, plus v1.2.1 or newer for personal exports |
| [Daily JSON](../demo/fixtures/daily.json) | Three synthetic days for a chart or pipeline | JSON reader |
| [devices.mjs](devices.mjs) | One private HTML report across machines | Node.js 22+, local or trusted SSH readers |
| [monitor.html](monitor.html) | A two-device sample with model costs and five minutes of activity | Browser only |
| [live.mjs](live.mjs) | UTC totals and recent usage rates in a terminal, browser or JSON feed | Node.js 22+, [v1.3.0 or later](../README.md#install) on each machine |
| [Candle chart](signed-feed/README.md#chart-the-output-rate) | Explore a local output stream and export 15-second, 1-minute or 5-minute bars | Node.js 22+ |
| [Signed feed](signed-feed/README.md) | Verify a Mac stream, build 15-second rate candles and test a Solana signature locally | Node.js 22+ |
| [Example tests](live.test.mjs) | Isolated histories, stream assertions and a simulated SSH host | Node.js 22+ and Turbo Tokens v1.3.0 or later |

## Open the chart

For everyday tracking, [Commits for Mac](https://commits.sh/download/mac) includes Turbo Tokens. Choose **More → Open usage report** for your last 30 UTC days on this Mac.

To try the report with synthetic data, choose **Download raw file** on [dashboard.html](dashboard.html) and open it locally. You can also run `turbotokens dashboard --demo --out sample.html`. The [sample generator](../demo/dashboard.py) uses two machines with separate histories. The report loads no remote scripts, fonts or analytics.

1. Choose **Est. cost** to compare spending with token volume.
2. Choose **7D** to compare with the previous seven calendar days. Select a bar to inspect that period. On the keyboard, use the arrow keys, Enter and Escape.
3. Group by **Model** or **Device**. Use the filters to compare a single agent on both machines. On a phone, expand a table row to see additional columns.
4. Choose **Efficiency** from the table heading. **CSV** exports the filtered daily rows, or both sets of values when comparing periods. **Save card** creates a separate summary SVG without agent, device, model, session or project names.

### Trace a change in spending

Open [the sample report](dashboard.html). The week of December 5–11 used **844,674 more tokens** than November 28–December 4, but its estimated cost fell by **$3.74**. Find out where the difference came from.

1. Select **7D**, then **What changed?** under the summary. You can also select **Period changes** in the table heading. The comparison uses the immediately preceding window with the same number of calendar days.
2. Choose **Est. cost** and group by **Model**. The largest decrease is `gpt-6.3-astra`, down **$5.83**. Higher spend on four other models offsets part of that decrease.
3. Switch to **Device**. The workstation estimate fell **$5.58** and the laptop estimate rose **$1.84**. This is another way to group the same change. Adding the two views would count the difference twice.
4. Filter by an agent, model or device to apply the same selection to both periods. Select a bar to narrow the comparison. Export **CSV** for the two windows, values and signed changes. The export includes the chosen group labels.

Change is current minus earlier, calculated before rounding. A missing group inside the covered dates contributes zero for that period. Gaps in log collection can look like a decrease. A dash in a cost column means pricing is missing or incomplete. Bars point left for decreases and right for increases, scaled independently within each column.

### One report for several machines

Compare a laptop with a remote build machine without copying session files. From the repository root, replace `buildbox` with a trusted SSH alias. Each machine needs `turbotokens` v1.3.0 or newer on its command path. Only the machine running this example needs Node.js 22+.

```sh
node examples/devices.mjs local buildbox
```

Open `turbotokens.html` locally. Choose **Device** to compare machines. Filter by one machine, then switch to **Model** to see which model drove its cost. Choose **7D → What changed?** to compare this week with the previous one.

- `local` reads this machine. Each other name is an SSH alias with a known host key and noninteractive authentication. The script runs the same offline daily report across the last 30 UTC dates, including today. It collects up to four machines at a time.
- Only daily aggregates travel over SSH. The HTML includes device aliases, dates, agents, models, token counts and estimated costs. Use `--last 14 --no-cost --out counts.html` to omit costs and change the window and filename. New files are owner-only on Unix. Keep them private.
- **Known cost** is a subtotal. A missing receipt flags that agent across the device’s selected dates. A missing rate without an agent name flags the whole device. The report drops the warning text and leaves affected comparisons blank. Older readers can miss these warnings.
- An unreachable reader, empty history, inconsistent total or response outside the requested dates stops the export. No existing file is overwritten. Each reader has a 60-second timeout. The combined JSON limit is 32 MiB.
- Count each history once. Partial overlap from synced logs can still inflate totals. Use the same pricing configuration across machines. [Watch the live chart](#open-the-live-chart) for current rates.

**Why did two devices match?** The script and the offline dashboard share these checks.

| Reports contain | What triggers a duplicate warning |
| --- | --- |
| Tokens | Same daily counts by agent and token category, even if prices, model details or fee-only days differ |
| Only fees | Same dates, agents and charges, even if model names differ |

A reader upgrade can reveal a fee that another reader missed. Keep the more complete copy. If two separate machines happen to match on every field above, inspect their reports separately. The daily totals alone cannot prove where a session came from.

### Bring your own history

Run the following with the [native release](https://github.com/commits-sh/turbotokens/releases/latest). Use a new filename for every machine.

```sh
turbotokens daily --last 30 --timezone UTC --offline --by-agent --json > laptop.json
```

Transfer these JSON files the same way you would transfer other private reports. Drop them together into the page or select **Import JSON**. A successful import replaces the previous view. The filename supplies the device label. Choose a neutral filename if you plan to share the CSV.

Use the same dates, timezone and pricing settings on each machine. Export one copy of each history. The page rejects duplicate labels and identical usage, but cannot infer whether two different exports share a subset of sessions. Daily JSON usually omits the timezone. The chart cannot convert a local day to UTC after aggregation.

With v1.3.0 or later you can generate a self-contained report in one step.

```sh
turbotokens dashboard --last 30 --timezone UTC --out report.html
turbotokens dashboard --last 7 --no-cost --out counts.html
turbotokens dashboard --demo --out sample.html
```

The command uses offline prices and creates a new file with owner-only permissions on Unix. Use `--out -` for standard output. The HTML with your data contains usage patterns, model names and dates. Keep it private. A card still discloses aggregate usage and dates.

### Interpret the numbers

| Measure | Calculation | How to use it |
| --- | --- | --- |
| Total tokens | Uncached input + cache writes + cache reads + output + reported extras | Reconcile the full count before comparing models. `Unattributed` retains amounts without a reliable model breakdown. |
| Cache read share | Cache reads / (input + cache writes + cache reads) | See how much of the input came from cache. The dollar discount depends on the model. |
| Input per output | (Input + cache writes + cache reads) / output | Compare context load on similar tasks. Long sessions often reuse earlier context. |
| Cost per 1K output | Total estimated USD × 1,000 / output | Includes the price of input. Missing prices or zero output prevent a useful comparison. |
| Average per day | Selected total / calendar days | Days without recorded usage inside the window count as zero. Logs may have gaps. |

Ranges end at the last reported day. All ratios use sums over the selection. The dashboard withholds cost comparisons when charges are missing. A recorded $0 counts as free when the source confirms it. Imported daily JSON may lack that detail, so an unexplained zero stays unpriced. A price refresh, time zone change or missing day can shift a trend even when work is unchanged.

## Compare Codie models

Put [Turbo Tokens v1.4.0 or later](../docs/installation.md) on your PATH. These six [synthetic OpenRouter receipts](fixtures/openrouter/2026-12-12.jsonl) compare the same role across two model IDs. Run this from the repository root. No provider account, pricing download or key is needed.

```sh
OPENROUTER_USAGE_DIR="$PWD/examples/fixtures/openrouter" \
  turbotokens openrouter daily --offline --timezone UTC --json
```

The report has **12,000 tokens** and **$0.020 of known charges**. The warning about one missing charge is expected. Look at `generations.byRoleAndModel`. With [jq](https://jqlang.org/) installed, replace `--json` with `--jq '.generations.byRoleAndModel[] | [.role, .model, .billing.meanCostUsd, .latencyMs.p95]'`.

| Role | Sample model | Calls | Mean charge | Median first text | p95 elapsed | Finish |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| Reviewer | `sample/quick` | 2 | $0.003 | 200 ms | 1,400 ms | 1 hit its output limit |
| Reviewer | `sample/long` | 2 | $0.007 | 400 ms | 2,200 ms | 2 completed |
| Builder | `sample/quick` | 2 | Unknown | 250 ms | 1,250 ms | 1 returned an error |

Compare the reviewer rows. The lower-cost model returned text sooner and cut one answer short. Read the answers before deciding which model worked better. Two calls illustrate the calculation. They are too few for a performance claim.

- Each request has 1,000 uncached input tokens, 600 cache reads, 200 writes and 200 output tokens. The 60 reasoning tokens are already part of output.
- `firstTokenMs` measures time to first visible text. An error before text contributes no sample there. `latencyMs` covers the whole request. Percentiles use nearest rank, so p95 of two samples selects the longer time.
- `outputTokensPerRequestSecond` divides total output by summed request durations in seconds. It includes first-token delay and reasoning. Two overlapping requests contribute both durations.
- The builder has a known zero and an unknown charge. Its `billing.meanCostUsd` is null. Check the count of unpriced calls before comparing averages.
- A generation ID digest deduplicates repeated receipts. To add another writer, follow the [receipt contract](../rust/adapters/openrouter). Keep a single copy of each history in cross-device reports.

## Read the live feed

```sh
turbotokens stream --totals --agent codex --offline --timezone UTC
```

Each line is a complete snapshot. This example uses the Codex subtotal from the [December 12 fixture](../demo/fixtures/daily.json).

```json
{
  "type": "totals",
  "agent": "codex",
  "date": "2026-12-12",
  "observedAt": "2026-12-12T03:17:31.697Z",
  "inputTokens": 141379,
  "outputTokens": 34153,
  "cacheCreationTokens": 0,
  "cacheReadTokens": 40000,
  "totalTokens": 215532,
  "cost": 2.513152,
  "tokensPerMinute": 0
}
```

- Store the latest row per **device, agent and date**. Supply the device identifier at the reader. Upsert on receipt, including after a restart. A correction may reduce a daily value. Keep past dates separate.
- The first row includes today's history. A row follows a change, date rollover or 15 seconds of silence, subject to the file check interval. `observedAt` is the collector's UTC observation time. An idle heartbeat says the reader is running. It says nothing about when the agent last wrote a record.
- `tokensPerMinute` tracks new observed tokens in a trailing five-minute window. It divides by elapsed minutes since the oldest remaining observation with a one-minute minimum. A fresh process starts at zero. This is usage throughput, which can include cached input and batched writes.
- `cost` is estimated USD. `zeroCostTokens` includes missing prices. OpenRouter receipts can confirm part of that count with `zeroChargeTokens`. A positive `unpricedRows` means some receipts have no charge information. `--no-cost` omits all billing fields. [Price coverage](../docs/usage.md#is-a-zero-charge-real)
- The totals feed excludes prompts, session identifiers, file paths, projects and model names. Diagnostic output goes to stderr. Review it separately before sharing.
- The original [event feed](../docs/usage.md#stream-token-events) starts with a snapshot and can replay history. Use it for per-event details. Avoid summing that snapshot and the replay.

## Compare machines and models

Choose **Download raw file** on [monitor.html](monitor.html) and open the file locally. It contains a fixed sample from four synthetic Claude Code and Codex readers. It never connects to your agents.

| Try this | What to look for |
| --- | --- |
| **Sources → Devices** | The laptop used 3.02M tokens for an estimated $2.32. The workstation used 1.47M for $6.46. |
| **Daily model mix → Cost** | `gpt-6.3-astra` moves from 21.1% of tokens to 67.6% of estimated spend. |
| Select **workstation**, then **60 sec** | 259,121 tokens and an estimated $1.14 in the last minute. The model ranking stays on the UTC day. |
| Select a bar or use the arrow keys | Inspect an exact minute. Press Escape to return to the five-minute total. |

From a checkout with Node.js 22+, try the [same sample](fixtures/live-insights.json) through the monitor or read its JSON. Neither command launches Turbo Tokens or SSH.

```sh
node examples/live.mjs --demo
node examples/live.mjs --demo --json
```

### Use your own data

Each machine needs v1.4.0 or later for [`turbotokens stream --insights`](../docs/usage.md#measure-recent-activity). With v1.3.0, use the [totals monitor](#watch-more-than-one-machine) below. The example runs in the foreground and stops with Ctrl-C.

```sh
node examples/live.mjs --web --insights claude codex
node examples/live.mjs --once --json --insights claude codex
```

Append `buildbox:codex` to include an existing SSH host. The detailed feed includes model names. Add `--no-cost` to omit prices throughout the report.

| Display | Meaning |
| --- | --- |
| **$0.00** | A confirmed zero charge or no usage. |
| **—** | No amount is available for the selection. |
| **$2.96\*** | The recorded subtotal may be low. Check the warning and the affected model. |

The model **Cost** switch appears when the daily charges can be compared. A confirmed zero keeps it available alongside paid models. A missing charge hides it until the reader receives a correction.

| JSON field | Meaning |
| --- | --- |
| `devices[]`, `sources[]` | One row per host and per host/agent pair. Select the whole report or one level for a total. Adding levels counts the same usage twice. |
| `insights.modelsToday` | Model totals for the UTC day. `unattributedModelTokensToday` and, when present, `unattributedModelCostToday` show usage and estimated USD outside the named rows. |
| `insights.cacheReadShareToday` | Cache reads divided by all input, including writes and reads. Empty input gives `null`. |
| `insights.last60s`, `insights.last300s` | Usage by event time at each reporting reader. These trailing windows can cross midnight. |
| `insights.tokensByMinute` | Five one-minute counts, oldest first. The final count equals `last60s.totalTokens`. |
| `insights.tokensPerSecond60s`, `insights.outputTokensPerSecond60s` | All tokens or output tokens in the last minute divided by 60. These averages include idle time. |
| `insights.reportingSources`, `insights.activeSources` | Fresh readers and those with timestamped activity in the past 90 seconds. A heartbeat alone counts only as reporting. |
| `insights.oldestObservation`, `insights.newestObservation` | Earliest and latest endpoints of the combined windows. Readers can report at slightly different times. |

Daily totals keep the last same-day reading from a missing host. Recent windows use only fresh readers and disappear when none remain. **Arrival rate** tracks updates since you started the monitor. It starts at zero even when the recent windows already contain activity.

## Watch more than one machine

Run from the repository root with [Turbo Tokens v1.3.0 or later](../docs/installation.md) on `PATH`. For a local source build, you can point `TURBOTOKENS_BIN` at the executable instead.

```sh
node examples/live.mjs --once --json claude codex
node examples/live.mjs --web claude codex
node examples/live.mjs claude codex gemini
node examples/live.mjs --no-cost claude buildbox:codex
```

With [v1.4.0 or later](../docs/usage.md#choose-a-local-source) on each host, you can also use `openrouter`, `hermes`, `muse`, `grokbot` or `t3code`. The example rejects a T3 view alongside `claude` or `codex` on the same host. Both would include the linked native sessions.

The first command prints one JSON object. The other examples watch until Ctrl-C. Substitute your trusted SSH config alias for `buildbox`. The remote machine must have `turbotokens` on its noninteractive `PATH` and support `stream --totals`. Use synchronized clocks, independent histories and a single alias per machine. The example uses strict host-key checking and batch authentication. It never enrolls devices, requests passwords or copies logs.

Each source can be `waiting`, `live`, `stale` or `offline`. A live source supplied a current UTC-day observation less than 90 seconds from the local clock. The combined `complete` flag requires all sources to be live. The aggregate retains today's last known counts from a disconnected source and excludes its rate. It excludes previous dates at midnight. Treat any incomplete aggregate as partial. In a terminal or JSON stream, relaunch to restore a disconnected host. In the browser, use **Retry**.

With `--once`, an incomplete report exits with status 1, including when startup takes over 30 seconds. With `--json`, each update is one object. A pipe also selects JSON automatically. The output includes the host aliases you provided.

### Open the live chart

```sh
node examples/live.mjs --web claude codex buildbox:codex
```

Open the URL printed in the terminal on the computer running Node. The [viewer](monitor.mjs) listens only on `127.0.0.1`, on a random port, with a random path. Keep the URL private. Anyone who can access that local URL can see the usage and device labels until you stop the process. Ctrl-C stops the server and the readers.

The [page](monitor.html) receives server-sent events. It displays today's counters immediately and keeps up to five minutes of arrival rates in the tab. Hover or use the arrow keys to inspect a reading. Choose **Devices** or **Agents** to group the table. Select a row to isolate its charts. Gaps mark incomplete combined readings. Refreshing clears the chart history. No usage database is needed.

**If a machine goes offline**, restore its connection and choose **Retry**. The chart stays open even if every reader stops. A retry restarts only offline or stale readers and those still waiting for a first reading after 30 seconds. The next snapshot replaces the previous count. Activity recorded during the outage is included in the total. A restarted reader measures its rate from zero.

Anyone with the private link on this computer can also request a retry for the original sources. The page cannot supply a host or command. If the browser loses its own connection to Node, choose **Reconnect to monitor**. If you stopped Node, run the command again and use the new link.

<picture>
  <source media="(max-width: 600px)" srcset="../assets/monitor-mobile.png">
  <img src="../assets/monitor.png" width="100%" alt="A synthetic live run across five readers. Combined tokens, input, output, cache use and estimated cost appear above a rate history and a table of sources.">
</picture>

The screenshot uses synthetic histories for two machines and a local SSH stand-in. The rate is observed log activity, including cache reads and bursts of buffered records.

## Test your integration

```sh
TURBOTOKENS_BIN="$(command -v turbotokens)" node --test examples/*.test.mjs
python3 rust/bench/live-replay.py --turbotokens "$(command -v turbotokens)" \
  --samples 20 --output replay.json
```

These tests use generated data and temporary homes. The SSH test uses a local stand-in with its own home. The [accounting replay](../rust/bench/live-replay.md) checks the event stream against independently specified counts. For new log formats, start with the [adapter guide](../rust/adapters/README.md).
