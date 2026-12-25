<p align="center">
  <picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 600px)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-mobile-still.svg">
    <source media="(prefers-reduced-motion: reduce)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-still.svg">
    <source media="(max-width: 600px)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-mobile.svg">
    <img src="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero.svg" alt="Turbo Tokens by commits.sh" width="100%">
  </picture>
</p>

# Turbo Tokens by [Commits](https://www.npmjs.com/org/commits-sh)

**Stream AI token usage as your agents work.** Watch the live terminal dashboard for Claude Code or replace `claude` with `codex`.

```sh
npx turbotokens live --agent claude --offline
```

No install scripts or setup flags are required. [Native downloads](https://github.com/commits-sh/turbotokens/releases/latest) are also available.

[Get Commits for Mac](https://commits.sh/download/mac) for automatic menu-bar tracking on Apple silicon and macOS 14+. The app bundles Turbo Tokens. [See what pairing sends](https://commits.sh/docs/mac-app).

## Stream to another app

After installation, run one persistent reader. The first line reports today's totals. Replace the previous total for that device, agent and date on every subsequent line. Repeated values can be idle heartbeats.

```sh
turbotokens stream --agent codex --totals --timezone UTC --offline --no-cost
```

On macOS, add [`--on-write`](https://github.com/commits-sh/turbotokens/blob/main/docs/usage.md#wake-on-writes-on-macos) to `stream` or `live` for faster Claude Code and Codex updates. A new Codex fork can hold its first reading briefly to check for copied history.

[JSON fields and examples](https://github.com/commits-sh/turbotokens/tree/main/examples#read-the-live-feed) · [Chart a signed Mac feed](https://github.com/commits-sh/turbotokens/tree/main/examples/signed-feed)

## Open an offline dashboard

```sh
npx turbotokens dashboard --last 30 --timezone UTC --out report.html
```

Open `report.html` locally. Compare two seven-day periods, group by agent or model and inspect cache use and estimated cost. Use `--demo` in place of `--last 30` to try synthetic data first. Keep personal reports private.

## Install the CLI

```sh
npm install -g turbotokens
turbotokens --version
turbotokens doctor
```

The first run downloads the matching GitHub release unless a platform package is installed. The launcher checks the archive before extraction and verifies the executable on every run. Set `TURBOTOKENS_NO_DOWNLOAD=1` to block downloads. Use `--offline` to skip price updates.

Upgrading from 1.6.0? Run `npm install -g turbotokens@latest` or update your project dependency. For a stale npx copy, see [cache recovery](https://github.com/commits-sh/turbotokens/blob/main/docs/installation.md#npm-and-npx).

## What did each agent use?

```sh
turbotokens claude daily --breakdown
turbotokens codex session
turbotokens daily --last 30 --offline --timezone UTC --by-agent --json > laptop.json
```

[Download the standalone dashboard](https://github.com/commits-sh/turbotokens/blob/main/examples/dashboard.html) with **Download raw file**. Open the HTML and select **Import JSON** to explore a daily export from v1.2.1 or later. To compare devices, select files from separate histories together. The chart runs offline.

For an existing ccusage integration, start with `turbotokens claude daily --offline --json`. Choose an explicit agent to avoid the different combined JSON format. This package exposes the native CLI. For JavaScript, see the [subprocess example](https://github.com/commits-sh/turbotokens/blob/main/docs/migrating-from-ccusage.md).

## Find a model across agents

```sh
npx turbotokens models --match astra --last 30 --offline
```

In v1.4.1 and later, [`models`](https://github.com/commits-sh/turbotokens/blob/main/docs/usage.md#find-a-model) shows each match’s rank across the full date range and which agents used it. Omit `--match astra` for the full local ranking.

## Watch a session

```sh
turbotokens live --agent codex
turbotokens live --agent claude
turbotokens stream --offline
turbotokens stream --agent codex --totals --offline
turbotokens stream --agent claude --insights --offline
```

<img src="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/live-demo.gif" alt="The terminal dashboard following synthetic Claude usage" width="100%">

For a live counter, use `--totals` and replace the prior reading per machine, agent and date. [Combine local and SSH readers](https://github.com/commits-sh/turbotokens/blob/main/examples/README.md#watch-more-than-one-machine).

The default event stream sends a snapshot and can replay history. Summing the snapshot and replay counts previous activity twice. [Live feed and budget alerts](https://github.com/commits-sh/turbotokens/blob/main/docs/usage.md#live-mode)

Use `--insights` for per-model costs, cache use and activity over the last minute and five minutes. [Try the two-device monitor](https://github.com/commits-sh/turbotokens/blob/main/examples/README.md#compare-machines-and-models) with sample data.

## Compare Codie models

```sh
turbotokens openrouter daily --offline --json
```

This reads [local Codie receipts](https://github.com/commits-sh/turbotokens/tree/main/rust/adapters/openrouter). Compare models by role, charge, first-token time and p95 latency. Check `billing.complete` before comparing costs. A missing charge leaves the total incomplete even when the request used zero tokens.

## Costs and privacy

Local reports need no account or API key. Reports can refresh model prices. `--offline` skips that refresh. Missing or outdated prices can make a total too low, even $0. Set `TURBOTOKENS_REQUIRE_PRICING=1` to stop a JSON export when prices are missing. Subscription limits and configured webhooks use their own network connections. Keep reports with project names, session IDs or private usage patterns out of public posts.

[Benchmarks and raw measurements](https://github.com/commits-sh/turbotokens/tree/main/rust/bench) · [Install guide](https://github.com/commits-sh/turbotokens/blob/main/docs/installation.md) · [Contribute](https://github.com/commits-sh/turbotokens/blob/main/CONTRIBUTING.md) · [GitHub](https://github.com/commits-sh/turbotokens) · [MIT license](https://github.com/commits-sh/turbotokens/blob/main/LICENSE)
