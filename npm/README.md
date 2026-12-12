<p align="center">
  <picture>
    <source media="(prefers-reduced-motion: reduce) and (max-width: 600px)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-mobile-still.svg">
    <source media="(prefers-reduced-motion: reduce)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-still.svg">
    <source media="(max-width: 600px)" srcset="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero-mobile.svg">
    <img src="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/hero.svg" alt="Turbo Tokens by commits.sh" width="100%">
  </picture>
</p>

# Turbo Tokens by [Commits](https://www.npmjs.com/org/commits-sh)

See how many tokens Claude Code, Codex, Gemini CLI and 16 other coding agents used this week. Turbo Tokens reads local logs, breaks down estimated cost and shows where usage changed.

```sh
npx --allow-scripts=turbotokens turbotokens@latest --last 7
```

With npm 11 or earlier, use `npx turbotokens@latest --last 7`. The npm 12 option above lets only Turbo Tokens run its installer. It downloads and checks the native binary. If you prefer to skip install scripts, use the [native downloads](https://github.com/commits-sh/turbotokens/releases/latest).

[Get Commits for Mac](https://commits.sh/download/mac) for automatic menu-bar tracking on Apple silicon, macOS 14+. The app bundles Turbo Tokens. [See what pairing sends](https://commits.sh/docs/mac-app).

## Open an offline dashboard

```sh
npx --allow-scripts=turbotokens turbotokens@latest dashboard --last 30 --timezone UTC --out report.html
```

Open `report.html` locally. Compare two seven-day periods, group by agent or model and inspect cache use and estimated cost. Use `--demo` in place of `--last 30` to try synthetic data first. Keep personal reports private.

## Install the CLI

```sh
npm install -g --allow-scripts=turbotokens turbotokens
turbotokens --version
turbotokens doctor
```

Run `npm -v` to check your version. On npm 11 and earlier, omit `--allow-scripts=turbotokens` from all commands. The installer checks the SHA-256 of the download before extraction.

## What did each agent use?

```sh
turbotokens claude daily --breakdown
turbotokens codex session
turbotokens daily --last 30 --offline --timezone UTC --by-agent --json > laptop.json
```

[Download the standalone dashboard](https://github.com/commits-sh/turbotokens/blob/main/examples/dashboard.html) with **Download raw file**. Open the HTML and select **Import JSON** to explore a daily export from v1.2.1 or later. To compare devices, select files from separate histories together. The chart runs offline.

For an existing ccusage integration, start with `turbotokens claude daily --offline --json`. Choose an explicit agent to avoid the different combined JSON format. This package exposes the native CLI. For JavaScript, see the [subprocess example](https://github.com/commits-sh/turbotokens/blob/main/docs/migrating-from-ccusage.md).

## Watch a session

```sh
turbotokens live --agent codex
turbotokens live --agent claude
turbotokens stream --offline
turbotokens stream --agent codex --totals --offline
```

<img src="https://raw.githubusercontent.com/commits-sh/turbotokens/main/assets/live-demo.gif" alt="The terminal dashboard following synthetic Claude usage" width="100%">

For a live counter, use `--totals` and replace the prior reading per machine, agent and date. [Combine local and SSH readers](https://github.com/commits-sh/turbotokens/blob/main/examples/README.md#watch-more-than-one-machine).

The default event stream sends a snapshot and can replay history. Summing the snapshot and replay counts previous activity twice. [Live feed and budget alerts](https://github.com/commits-sh/turbotokens/blob/main/docs/usage.md#live-mode)

Grok streaming needs v1.1.3+. Antigravity and Gemini CLI live support need v1.2.0+, and `gemini weekly`, `gemini limits` and `antigravity statusline` need v1.2.1+. Check `turbotokens --version` for your installed build.

## Costs and privacy

Local reports need no account or API key. Reports can refresh model prices. `--offline` skips that refresh. Missing or outdated prices can make a total too low, even $0. Subscription limits and configured webhooks use their own network connections. Keep reports with project names, session IDs or private usage patterns out of public posts.

[Benchmarks and raw measurements](https://github.com/commits-sh/turbotokens/tree/main/rust/bench) · [Install guide](https://github.com/commits-sh/turbotokens/blob/main/docs/installation.md) · [Contribute](https://github.com/commits-sh/turbotokens/blob/main/CONTRIBUTING.md) · [GitHub](https://github.com/commits-sh/turbotokens) · [MIT license](https://github.com/commits-sh/turbotokens/blob/main/LICENSE)
