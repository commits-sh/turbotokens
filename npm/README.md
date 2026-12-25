<p align="center">
  <picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 600px)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-mobile-still.svg">
    <source media="(prefers-reduced-motion: reduce)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-still.svg">
    <source media="(max-width: 600px)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-mobile.svg">
    <img src="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero.svg" alt="Turbo Tokens by commits.sh" width="100%">
  </picture>
</p>

# Turbo Tokens

Turbo Tokens is a command-line tool that shows daily token usage and estimated costs for Claude Code, Codex and other coding agents.

<p align="center">
  <a href="https://commits.sh/download/mac"><strong>Download for Mac</strong></a> ·
  <a href="#install">Install the CLI</a> ·
  <a href="https://commits.sh/docs/turbotokens">Docs</a> ·
  <a href="https://github.com/commits-sh/turbotokens/tree/main/examples">Examples</a> ·
  <a href="https://github.com/commits-sh/turbotokens#benchmarks">Benchmarks</a>
</p>

The free [Commits app for Mac](https://commits.sh/docs/mac-app) shows usage and plan limits in your menu bar.

```sh
npx turbotokens
```

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/live-dashboard.png">
  <img src="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/live-demo.gif" alt="A terminal recording of the live Claude Code report as synthetic usage events arrive." width="100%">
</picture>

## Stream to another app

The daily report reads logs on this machine. [Watch a session](#watch-a-session) for the live view above.

[Install the CLI](#install), then read one JSON object per line. Each reading replaces the previous total for that machine, agent and date. An unchanged value can be a heartbeat.

```sh
turbotokens stream --agent codex --totals --timezone UTC --offline --no-cost
```

On macOS, add [`--on-write`](https://github.com/commits-sh/turbotokens/blob/main/docs/usage.md#wake-on-writes-on-macos) for faster Claude Code and Codex updates.

[JSON fields and examples](https://github.com/commits-sh/turbotokens/tree/main/examples#read-the-live-feed) · [Chart a signed Mac feed](https://github.com/commits-sh/turbotokens/tree/main/examples/signed-feed)

## Open an offline dashboard

```sh
turbotokens dashboard --last 30 --timezone UTC --out report.html
```

Open `report.html` locally. Group usage by agent or model and compare estimated costs. Use `--demo` in place of `--last 30` to try synthetic data. Keep personal reports private.

## Install

```sh
npm install -g turbotokens
turbotokens --version
turbotokens doctor
```

The first run downloads the matching GitHub release unless a platform package is installed. The launcher checks the archive before extraction and verifies the executable on every run. Set `TURBOTOKENS_NO_DOWNLOAD=1` to block downloads.

Upgrading from 1.6.0? Run `npm install -g turbotokens@latest` or update your project dependency. [Fix a stale npx cache](https://github.com/commits-sh/turbotokens/blob/main/docs/installation.md#npm-and-npx) · [Native downloads](https://github.com/commits-sh/turbotokens/releases/latest)

## What did each agent use?

```sh
turbotokens claude daily --breakdown
turbotokens codex session
turbotokens daily --last 30 --offline --timezone UTC --by-agent --json > laptop.json
```

Download the [standalone dashboard](https://github.com/commits-sh/turbotokens/blob/main/examples/dashboard.html) with **Download raw file**. Open it locally, choose **Import JSON** and select `laptop.json`. Only combine files from separate histories.

For ccusage integrations, specify an agent. The combined report has a different JSON format. [JavaScript example](https://github.com/commits-sh/turbotokens/blob/main/docs/migrating-from-ccusage.md)

## Find a model across agents

```sh
turbotokens models --match astra --last 30 --offline
```

Omit `--match astra` to rank all local models.

## Watch a session

```sh
turbotokens live --agent claude --offline
turbotokens live --agent codex
turbotokens stream --agent claude --insights --offline
```

The default stream can replay records already counted in its snapshot. Use `--totals` for a counter or `--insights` for recent usage, model costs and cache reuse. [Compare machines](https://github.com/commits-sh/turbotokens/tree/main/examples/README.md#compare-machines-and-models)

## Compare Codie models

```sh
turbotokens openrouter daily --offline --json
```

Compare roles, charges and latency in [local Codie receipts](https://github.com/commits-sh/turbotokens/tree/main/rust/adapters/openrouter). Check `billing.complete` for missing charges.

## Costs and privacy

Local reports need no account or API key. Use `--offline` to skip price updates. Missing prices can make estimates too low. Set `TURBOTOKENS_REQUIRE_PRICING=1` to stop a JSON export when prices are missing. Plan limits and configured webhooks use separate network connections.

[Benchmarks and raw measurements](https://github.com/commits-sh/turbotokens/tree/main/rust/bench) · [Install guide](https://github.com/commits-sh/turbotokens/blob/main/docs/installation.md) · [Contribute](https://github.com/commits-sh/turbotokens/blob/main/CONTRIBUTING.md) · [GitHub](https://github.com/commits-sh/turbotokens) · [MIT license](https://github.com/commits-sh/turbotokens/blob/main/LICENSE)
