<p align="center">
  <picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 600px)" srcset="assets/hero-mobile-still.svg">
    <source media="(prefers-reduced-motion: reduce)" srcset="assets/hero-still.svg">
    <source media="(max-width: 600px)" srcset="assets/hero-mobile.svg">
    <img src="assets/hero.svg" alt="Turbo Tokens by commits.sh. A sample Claude Code and Codex report totals 1,508,190 tokens." width="100%">
  </picture>
</p>

<p align="center">
  <strong>Stream AI token usage as your agents work.</strong><br>
  Watch in your menu bar. Pipe live counts into your own app.
</p>

<p align="center">
  <a href="https://commits.sh/download/mac"><strong>Mac&nbsp;dashboard&nbsp;↗</strong></a> ·
  <a href="#install">CLI</a> ·
  <a href="https://commits.sh/docs/turbotokens">Docs</a> ·
  <a href="examples/README.md">Examples</a> ·
  <a href="#benchmarks">Benchmarks</a>
</p>

**[Download Commits for Mac ↗](https://commits.sh/download/mac)** for a live menu-bar counter. Pair your Macs to see daily totals together. The app bundles Turbo Tokens for reports and uses a native reader for live activity. Apple silicon · macOS 14+ · [How it works](https://commits.sh/docs/mac-app)

<a id="watch-your-agents-work"></a>

## Live dashboard

Run this alongside Claude Code. For Codex, replace `claude` with `codex`.

```sh
npx --allow-scripts=turbotokens turbotokens@latest live --agent claude --offline
```

With npm 11 or earlier, omit `--allow-scripts=turbotokens`. [Install without Node.js](#install) · [Supported sources](docs/usage.md#choose-a-local-source)

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="assets/live-dashboard.png">
  <img src="assets/live-demo.gif" alt="A terminal recording of the live Claude Code report as synthetic usage events arrive." width="100%">
</picture>

[Budget alerts](docs/usage.md#budget-alerts) · [Prometheus](docs/usage.md#prometheus-metrics) · [Status line](docs/usage.md#claude-code-and-antigravity-status-line) · [Recording source](demo/README.md)

## Stream to your app

Start one process and read one JSON object per line. The first line gives you today's totals. Each change replaces the previous reading. You also get a heartbeat after about 15 seconds of silence.

```sh
turbotokens stream --agent codex --totals --offline --timezone UTC --no-cost
```

**Count new output.** If the first three readings show 800, 825 and 825 output tokens, your agent added **25**. Keep a separate baseline per device, agent and date. [Read the schema](examples/README.md#read-the-live-feed) · [Compare machines](#across-devices) · [Chart a signed Mac stream](examples/signed-feed/README.md#chart-the-output-rate)

**Faster updates on macOS** · Add [`--on-write`](docs/usage.md#wake-on-writes-on-macos) for Claude Code or Codex. Active log writes wake the reader between scans. Agents can buffer a whole response before writing it.

```sh
turbotokens stream --agent codex --on-write --totals --offline --no-cost
```

A new Codex fork can hold its first reading for about a second while the reader checks for copied history. [Compare latency on your Mac](rust/bench/live-replay.md).

### See each burst of output

Run this from a checkout with Node.js 22+. Open the local URL and point at a candle to see the range in tokens per second. The volume below counts each new token once.

```sh
node examples/signed-feed/chart.mjs --demo
```

<a href="examples/signed-feed/README.md#chart-the-output-rate">
  <picture>
    <source media="(max-width: 600px)" srcset="assets/output-candles-mobile.png">
    <img src="assets/output-candles.png" width="100%" alt="One synthetic hour with 133,475 output tokens. Output rate candles appear above the matching token volumes.">
  </picture>
</a>

[Follow a signed Claude Code and Codex recording](examples/signed-feed/README.md#follow-your-mac) · [Read the candle fields](examples/signed-feed/README.md#use-the-data-in-your-app) · [Measure local latency](examples/signed-feed/README.md#measure-local-latency)

## Explore your usage

In this sample from two synthetic machines, **Codex used 40.9% of the tokens and accounted for 65.8% of estimated cost**. To try the offline report, choose **Download raw file** on [dashboard.html](examples/dashboard.html) and open it locally. Switch to **Est. cost**, pick a day and group by **Model** to see why.

<a href="examples/README.md#trace-a-change-in-spending">
  <picture>
    <source media="(max-width: 600px)" srcset="assets/dashboard-mobile.png">
    <img src="assets/dashboard.png" width="100%" alt="Sample dashboard. Daily usage for Claude Code, Codex and Gemini CLI totals 63,044,942 tokens and an estimated $119.16. Cache reads account for 81.3% of input.">
  </picture>
</a>

**What changed last week?** Choose **7D → What changed? → Model**. In the sample, usage rose by **844,674 tokens** while estimated cost fell by **$3.74**. [Follow the change across models and devices](examples/README.md#trace-a-change-in-spending).

**Open your own report.** Run this with npm 12, then open `report.html` locally. With npm 11 or earlier, omit `--allow-scripts=turbotokens`. The file contains dates, usage and model names. Keep it private.

```sh
npx --allow-scripts=turbotokens turbotokens@latest dashboard --last 30 --timezone UTC --out report.html
```

Already [installed](#install)? Run `turbotokens dashboard --last 30 --timezone UTC --out report.html`.

**Compare machines.** From this checkout, combine this computer and a second machine in one 30-day report. Use Node.js 22+ here and Turbo Tokens on both machines. Replace `buildbox` with an existing SSH alias.

```sh
node examples/devices.mjs local buildbox
```

Open `turbotokens.html` and group by **Device**. [How it works](examples/README.md#one-report-for-several-machines) · [Import files without SSH](examples/README.md#bring-your-own-history). Only combine separate histories. Synced copies can count twice.

Switch the table to **Efficiency** for cost per 1,000 output tokens, or export filtered rows as CSV. **Save card** creates an SVG without model and device names. [How the numbers work](examples/README.md#interpret-the-numbers)

<a id="get-started"></a>

## Install

| Platform | Native CLI |
| --- | --- |
| macOS | [Apple silicon](https://github.com/commits-sh/turbotokens/releases/latest/download/turbotokens-macos-arm64.tar.gz) · [Intel](https://github.com/commits-sh/turbotokens/releases/latest/download/turbotokens-macos-x64.tar.gz) · [Homebrew](docs/installation.md#homebrew) |
| Linux | [x64](https://github.com/commits-sh/turbotokens/releases/latest/download/turbotokens-linux-x64.tar.gz) · [ARM64](https://github.com/commits-sh/turbotokens/releases/latest/download/turbotokens-linux-arm64.tar.gz) · [Install script](docs/installation.md#linux) |
| Windows | [x64](https://github.com/commits-sh/turbotokens/releases/latest/download/turbotokens-windows-x64.zip) · [ARM64](https://github.com/commits-sh/turbotokens/releases/latest/download/turbotokens-windows-arm64.zip) · [PowerShell and WSL](docs/installation.md#windows) |

**Homebrew on macOS or Linux** uses the [formula in this repository](Formula/turbotokens.rb).

```sh
brew tap commits-sh/tap https://github.com/commits-sh/turbotokens.git
brew install commits-sh/tap/turbotokens
```

[npm](https://www.npmjs.com/package/turbotokens) and Homebrew install the same [native binaries](https://github.com/commits-sh/turbotokens/releases/latest). Run `turbotokens --version` to check yours. [v1.5.0](CHANGELOG.md) counts matching Codex usage records separately when the sessions have distinct IDs and start times. Use [`models`](docs/usage.md#find-a-model) to rank models across agents.

<a id="eighteen-agents-one-daily-report"></a>

## Reports

| Question | Command |
| --- | --- |
| What did all my agents use in the last seven days? | `turbotokens daily --last 7 --offline` |
| Where does a model rank across agents? | `turbotokens models --match astra --last 30 --offline` |
| Which Claude model or project drove the cost? | `turbotokens claude daily --breakdown` or `--instances` |
| Which Codex session used the most? | `turbotokens codex session` |
| How did usage change by month? | `turbotokens monthly` |
| How much of my subscription quota is left? | `turbotokens limits` |
| Why is a report empty? | `turbotokens doctor` |

<details>
<summary><strong>See a terminal report</strong></summary>

<img src="assets/daily-report.png" alt="Sample terminal report with separate input, output, cache write, cache read, total token and cost columns for Claude Code and Codex." width="100%">

[Sample JSON](demo/fixtures/daily.json) · [Reproduce the capture](demo/README.md)

</details>

<details>
<summary><strong>Supported agents, exports and session views</strong></summary>

| | | |
| :--- | :--- | :--- |
| [Claude Code](rust/adapters/claude) · `claude` | [Codex](rust/adapters/codex) · `codex` | [OpenCode](rust/adapters/opencode) · `opencode` |
| [Amp](rust/adapters/amp) · `amp` | [Gemini CLI](rust/adapters/gemini) · `gemini` | [GitHub Copilot](rust/adapters/copilot) · `copilot` |
| [Kimi](rust/adapters/kimi) · `kimi` | [Grok Build](rust/adapters/grok) · `grok` | [Qwen](rust/adapters/qwen) · `qwen` |
| [Droid](rust/adapters/droid) · `droid` | [Codebuff](rust/adapters/codebuff) · `codebuff` | [Hermes](rust/adapters/hermes) · `hermes` |
| [Goose](rust/adapters/goose) · `goose` | [Kilo](rust/adapters/kilo) · `kilo` | [OpenClaw](rust/adapters/openclaw) · `openclaw` |
| [pi-agent](rust/adapters/pi) · `pi` | [Antigravity](rust/adapters/antigravity) · `antigravity` | [ZCode](rust/adapters/zcode) · `zcode` |
| [Muse](rust/adapters/muse) · `muse` | [Codie via OpenRouter](rust/adapters/openrouter) · `openrouter` | [Grok Bot](rust/adapters/grokbot) · `grokbot` |

[T3 Code](rust/adapters/t3code) (`t3code`) filters Claude Code and Codex sessions. Combined reports count the original records once. Model, project, cache and session details depend on what each agent records. [Adapter notes →](rust/adapters/README.md)

</details>

### Compare models on the same work

**Requires v1.4.0 or later.** In [six sample Codie requests](examples/README.md#compare-codie-models), two reviewer models averaged **$0.003** and **$0.007** per request. The cheaper one hit its output limit once. Compare the charge, wait time and finish reason together.

```sh
OPENROUTER_USAGE_DIR="$PWD/examples/fixtures/openrouter" \
  turbotokens openrouter daily --offline --timezone UTC --json
```

Run this from the repository root with `turbotokens` on your PATH. No account is required. The data is synthetic. One builder request has an unknown charge so you can see how a partial bill looks.

| Source | What you can measure |
| --- | --- |
| [Codie via OpenRouter](rust/adapters/openrouter) | Served model, role, recorded charge, first-token time, p50 and p95 latency |
| [T3 Code](rust/adapters/t3code) | Linked Claude Code and Codex sessions, with coverage and a provider split |
| [Hermes](rust/adapters/hermes) · [Muse](rust/adapters/muse) | Model switches, cache usage and recent activity when the source records a time |
| [Grok Bot](rust/adapters/grokbot) | Tokens and recorded cost from one Cursor usage export |

[Live commands and limits for each source →](docs/usage.md#choose-a-local-source)

## Chat exports

Unzip your export and pass `conversations.json` for ChatGPT, Claude or DeepSeek, or `prod-grok-backend.json` for Grok. Turbo Tokens detects the format and estimates tokens for each assistant reply and the context that led to it.

```sh
turbotokens chat import conversations.json
turbotokens chat import prod-grok-backend.json --json
```

The summary covers the whole export. `--json` previews the upload payload, grouped by UTC day, app and model. It applies the upload limits and date window (the last 800 days including today, plus tomorrow).

Only `--push` sends the aggregates to commits.sh. Set `COMMITS_SH_DEVICE_TOKEN` in your environment first. The payload excludes message text, chat titles and conversation IDs.

## Across devices

**With Commits**, pair [the Mac app](https://commits.sh/docs/mac-app) or [a terminal collector](https://commits.sh/docs/agents) on each supported machine. Run one collector per machine.

**Which machine costs more?** In this sample, the laptop used twice as many tokens as the workstation. The workstation cost nearly three times as much. Choose **Download raw file** on [monitor.html](examples/monitor.html), open it locally and switch **Tokens → Cost** to find the model behind the difference. The sample runs offline in a browser.

<a href="examples/README.md#compare-machines-and-models">
  <picture>
    <source media="(max-width: 600px)" srcset="assets/monitor-insights-mobile.png">
    <img src="assets/monitor-insights.png" width="100%" alt="Two synthetic devices. The laptop used 3,024,902 tokens for an estimated $2.32. The workstation used 1,470,802 for $6.46. One model accounts for 67.6% of the cost.">
  </picture>
</a>

**Watch your own agents.** From a checkout, use Node.js 22+ and Turbo Tokens v1.3.0+ on `PATH`. Open the private local URL printed by this command.

```sh
node examples/live.mjs --web claude codex
```

Add `buildbox:codex` for a trusted SSH host with a separate history. Use **Retry** if it drops offline. You can also [compare saved daily reports](#explore-your-usage).

For model costs and recent activity, [add `--insights` with v1.4.0 or later on each host](examples/README.md#compare-machines-and-models). The v1.4.1 live viewer stops counting a reader as active after 90 seconds without recorded usage, even between heartbeats.

## Build with Turbo Tokens

Get a daily report as JSON, follow individual events, or read a fresh total each time it changes.

[Developer guide](https://commits.sh/docs/turbotokens) · [Markdown for agents](https://commits.sh/docs/turbotokens.md) · [Runnable examples](examples/README.md)

```sh
turbotokens daily --by-agent --json --offline
turbotokens stream --agent claude --offline
turbotokens stream --agent claude --totals --offline  # v1.3.0+
```

**New in v1.4.0.** [Live insights](docs/usage.md#measure-recent-activity) show how much input came from cache, which models account for today's spend and how many tokens arrived in each of the last five minutes. Model names appear only when you opt in to the detailed totals feed.

**Use replacement totals for counters.** The default stream sends a snapshot and replays usage records from startup. Adding both counts history twice. The new `--totals` feed skips replay and leaves out session IDs, paths and model names. Replace the previous value for that device, agent and date. [Schema, example consumers and tests →](examples/README.md)

### Build from source

From the repository root, build the native CLI with [Rust](https://rustup.rs/).

```sh
cd rust
cargo build --locked --release --bin turbotokens --features fetch-litellm-pricing
./target/release/turbotokens dashboard --last 30 --out report.html
```

Open `report.html` locally. Use `--demo` instead of `--last 30` to try synthetic data. [Build, test or add an adapter](CONTRIBUTING.md)

## Coming from ccusage?

Keep your [ccusage status line](https://ccusage.com/guide/statusline) if you like it. For a dashboard, budget alert or data pipeline, [read a continuous stream](#stream-to-your-app) without launching a new report on every refresh.

Compare daily reports over the same agent and dates before switching.

```sh
turbotokens claude daily --last 7 --offline --json
turbotokens codex daily --last 7 --offline --json
```

Use an explicit agent for a single-source integration. The combined report has a different JSON shape. The npm package exposes an executable. [Migration guide](docs/migrating-from-ccusage.md) · [17 compatibility checks](rust/bench/results/2026-12-12/source-compat.json)

<a id="see-the-speed"></a>

## Benchmarks

**How quickly does a running stream respond?** On macOS, v1.4.1 emitted all 50 synthetic Claude Code updates with a **56.7 ms p50** and **96.4 ms p95**. This measures the start of a log write to the matching CLI usage event with a 100 ms file check interval. It excludes provider buffering, app refresh and network delivery. All 174 replay checks passed, including Codex rotation and duplicate events. [Raw measurements](rust/bench/results/2026-12-15/stream-1.4.1.json) · [Run the replay](rust/bench/live-replay.md)

**How long until the first live number?** We compared [the build behind v1.3.0](https://github.com/commits-sh/turbotokens/commit/e3ec84351cfcb12fc6633b5f3a1ce387d34b04f9) with v1.2.1. On 317,010 synthetic Claude records, `stream --totals` returned the first number in **309 ms**, down from **752 ms** for the v1.2.1 stream. On one large Codex session with 100,000 turns, the first number arrived in **216 ms**, down from **390 ms**. Median peak memory for that Codex run fell from **541 MiB to 81 MiB**.

**How fast is a repeat report?** These are median end-to-end times for native JSON commands on 725 MB of synthetic Claude logs.

| Report | Turbo Tokens v1.2.1 | Source e3ec843 | ccusage 20.1.3 | Tokscale 4.25.0 |
| --- | ---: | ---: | ---: | ---: |
| Daily | 16.5 ms | 13.2 ms | 245.3 ms | — |
| Monthly | 310.2 ms | 9.6 ms | 261.4 ms | 867.3 ms |

Twelve runs per command, warm caches, rotating order, Apple M1 Max, December 12, 2026 UTC. All four token categories matched the original records in every run. The v1.2.1 monthly command was slower than ccusage here. The newer build reuses cached Claude days. First scans, other agents and different file layouts can behave differently.

[Raw timings, binary hashes, cache-disabled runs and reproduction steps →](rust/bench/README.md)

<a id="your-usage-worth-sharing"></a>

## Your year in AI coding

<details>
<summary><strong>Export a yearly card or a contribution heatmap</strong></summary>

```sh
turbotokens wrapped --year 2026 --svg wrapped.svg
turbotokens heatmap --svg heatmap.svg
```

<img src="assets/wrapped.svg" alt="Synthetic yearly summary with usage totals, active days, streaks and agent shares." width="100%">

[See a heatmap](assets/heatmap.svg) · [Share a card](https://github.com/commits-sh/turbotokens/discussions/6). Check for project names and other sensitive details before publishing.

</details>

## How tokens are counted

The [daily sample](demo/fixtures/daily.json) shows the math for December 12. Claude Code recorded **1,292,658** tokens. Codex recorded **215,532**, including 40,000 cache reads. Together they account for the **1,508,190** tokens in the banner.

| Agent | Uncached input | Cache write | Cache read | Output | Estimated USD |
| --- | ---: | ---: | ---: | ---: | ---: |
| Claude Code | 29,539 | 67,443 | 1,176,418 | 19,258 | $1.08 |
| Codex | 141,379 | 0 | 40,000 | 34,153 | $2.51 |

Count each token once. When an agent includes cache hits in input, subtract them before adding cache reads. [Claude Code](rust/adapters/claude) can update a response as it grows. [Codex](rust/adapters/codex) can repeat the same usage in a fork. The readers reconcile those records before adding them to the total. [Check the exact rates and rounding](demo/README.md#verify-the-numbers).

**Comparing with Commits?** Match the UTC dates, account roots and machines. A single local report can differ from a profile that includes another collector or connected services such as Cursor. [How the Mac app counts usage](https://commits.sh/docs/mac-app)

## Data, costs, and privacy

- **Local reports** read usage counters already on disk. Missing logs leave gaps. No prompts or code need to be uploaded. Installation, pricing refreshes, subscription limits, optional webhooks and paired Commits features can contact external services.
- **Costs** use recorded spend or model prices. Offline prices depend on the build. A missing rate can make an estimate too low, even $0. If Codex omits a model, check `isFallback` in `turbotokens codex daily --json` for inferred prices. Compare estimates with your provider's bill. A subscription allowance and an API cost estimate measure different things.
- **Efficiency** ratios help compare similar tasks. Token counts alone say nothing about the quality of the work or a developer's productivity.
- **All images use synthetic data.** The banner adds the two agents in [one captured day](demo/fixtures/daily.json). Its timing is illustrative. [How to reproduce the examples and check model prices](demo/README.md)

## Go further

[Usage guide](docs/usage.md) · [Install and upgrade](docs/installation.md) · [Adapter formats](rust/adapters/README.md) · [Developer examples](examples/README.md) · [Contribute](CONTRIBUTING.md)

If Turbo Tokens helped you spot an expensive session, **star the repo** or [show what you built](https://github.com/commits-sh/turbotokens/discussions/6). Found a bad count? [Send a tiny synthetic example](https://github.com/commits-sh/turbotokens/issues/new?template=bug_report.yml). Keep real transcripts private.

## License and credits

[MIT](LICENSE). Turbo Tokens began as a fork of [ccusage](https://github.com/ccusage/ccusage) by [@ryoppippi](https://github.com/ryoppippi). The original copyright is preserved alongside the rewrite's attribution. Thanks to the ccusage contributors and the projects whose local usage formats make these reports possible.
