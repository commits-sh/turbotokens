# Changelog

## Unreleased

- Estimate exported chats by branch and context window, separating cached input in summaries and uploads. Preview the upload with `chat import --v2 --json`. Bare `--json` keeps its original format and estimates.
- Report partial refusals and invalid upload receipts from `chat import --push` before sending another batch.

- Add `turbotokens cloud` to count Claude Code cloud sessions and estimate ChatGPT chats by month or day. Scans resume after interruption. Combined reports include saved usage unless you pass `--no-cloud` or set `TURBOTOKENS_NO_CLOUD=1`. Remove the local counts with `turbotokens cloud --forget`.

## 1.6.2 · 2026-12-25

- Read less from disk on repeat reports. `models` and `session` can reuse the same scan of Claude Code and Codex logs.
- Count only the Claude Code turns inside the selected dates, including the whole last day in your time zone. This also works with `session --id`.
- Include the full Pi total in unified tables even when a reply has no model name.
- Include Grok's separately reported reasoning tokens in totals and model breakdowns in unified tables.
- Warn when a Claude Code message has neither a model name nor a recorded charge. With `TURBOTOKENS_REQUIRE_PRICING=1`, stop before writing incomplete JSON.
- Show complete dates in narrow terminals. Skip the loading spinner on dumb terminals and respect `NO_COLOR` while loading.
- Find Pi sessions with `doctor`. Clarify that `session --id` looks up Claude Code sessions.
- Suggest a daily report when `live` or `stream` cannot use a date filter. Suggest `--since` when `--last` asks for more history than the calendar supports.

## 1.6.1 · 2026-12-25

- Run `npx turbotokens` without an install script. npm 12 blocks those by default, which ended in a missing-binary message. The first run downloads this version for your computer from the GitHub release, checks it against checksums shipped in the package and keeps it for later runs. Set `TURBOTOKENS_NO_DOWNLOAD=1` to turn the download off.
- Exit with 141 instead of 0 when the npm launcher's reader closes the pipe early, as in `npx turbotokens | head`.
- Never replace a published release file. A rerun of the release job stops if the release exists.

## 1.6.0 · 2026-12-23

- [Estimate chat usage](README.md#chat-exports) from ChatGPT, Claude, DeepSeek and Grok exports with `turbotokens chat import`. Review daily totals by app and model with `--json`. Upload aggregates to commits.sh only with `--push`.
- Count matching Codex counters once when a partial copy appears before the full session log in a report or live stream.
- Price untagged Codex turns using the top-level service tier of the home that recorded them. Recorded tiers take precedence across copies.
- Read a consistent Antigravity snapshot during concurrent saves. Full reports wait up to 500 ms for a busy database.
- Include [offline rates](packaging/README.md#pricing-checked-for-160) for `claude-opus-5-6` and `claude-sonnet-5-6`.

## 1.5.0 · 2026-12-18

- On macOS, add `--on-write` to `stream` or `live` to wake the reader when Claude Code or Codex writes to an active log. The normal interval still covers discovery and missed notifications.
- Count concurrent Codex sessions separately when their token counts and timestamps match. Reports and streams recognize copied sessions and shared history in forks.
- [Chart a signed Mac recording](examples/signed-feed/README.md#chart-the-output-rate) with 15-second, one-minute or five-minute candles. Export the bars as CSV or stream them as JSON. The chart measures observed output tokens per second.

## 1.4.2 · 2026-12-15

- Count separate Codex updates even when their timestamps and token increases match. Turbo Tokens checks how far the session counter advanced and still skips repeated snapshots and matching copies. The live stream and reports use the same rule.

## 1.4.1 · 2026-12-15

- Find a model across agents with [`turbotokens models`](docs/usage.md#find-a-model). Search by name without losing its overall rank, or sort the full list by tokens, output or known cost.
- Update the [live viewer](examples/README.md#compare-machines-and-models) when activity leaves the 90-second window, even between heartbeats. Reject inconsistent zero-cost token counts.
- Keep OpenRouter fees on days with zero tokens. A recorded $0, a missing charge and a paid request stay distinct in offline reports.
- Reject duplicate device histories even when only one reader includes a fee-only day. Keep the fees in the subtotal when the histories are different.
- Apply the selected dates and time zone to OpenRouter live streams, including late receipts. Reject inconsistent zero-charge counts.
- Check monthly input, output, cache writes and cache reads separately. More new tokens can no longer hide a drop in a different category.

## 1.4.0 · 2026-12-14

- Warn when usage has no known price. Set `TURBOTOKENS_REQUIRE_PRICING=1` to stop JSON exports with missing rates. Keep known cache prices when a pricing update omits them.
- Check a unified monthly report against the last accepted report with `TURBOTOKENS_PREVIOUS_MONTHLY`. [Review missing history or changed estimates](docs/usage.md#checking-estimates-before-publication) before replacing a published total.
- Resolve known Antigravity model IDs before estimating costs. Keep unknown IDs visible as unpriced usage and preserve separate retry costs.
- Distinguish confirmed $0 OpenRouter receipts from missing charges in live totals, recent activity and the model comparison. Flag missing charges even on requests with zero tokens.
- Count local Codie receipts with `openrouter`. Compare served models by team role, charge completeness, cache split, errors, time to first text and p50/p95 elapsed time.
- Read Grok Bot slots from one explicit Cursor export with `GROK_BOT_USAGE_CSV`. Preserve equal rows and keep date-only records out of recent activity.
- Filter native Claude Code and Codex sessions by strong T3 Code v2 links with `t3code`. Keep this view out of combined totals.
- Add weekly Hermes reports and foreground live and stream views for OpenRouter, T3 Code, Hermes, Muse and Grok Bot. Reconcile revised balances, late subagent logs and Hermes model switches.
- Add `stream --insights` for trailing 60- and 300-second usage, per-model costs, cache shares and five one-minute buckets. Exclude delayed imports and future timestamps from the arrival rate.
- Compare recent activity and estimated cost by device and model in the local monitor. Reconnect readers without counting history twice.
- Include transcript-only Antigravity sessions in reports and keep copied databases from replaying anonymous turns.
- End `--last` reports at today's date in the selected time zone. This keeps tomorrow's logs from a machine with a fast clock out of daily, weekly, monthly and dashboard totals.

## 1.3.0 · 2026-12-12

- Count records with variable fractional timestamp precision, including microseconds and nanoseconds. Rescan Claude caches that may have missed those records.
- Price live Codex usage at the recorded service tier and count cached input toward the long-context threshold, including provider-prefixed model names.
- Preserve the opening count of an actively growing Claude log and discover a first session created while watching an empty machine.
- Skip copied histories in live Codex forks and archived logs. Read large transcripts in bounded chunks, and fold missing service-tier metadata into the original cost.
- Add `dashboard` to write an offline HTML report with date, model, device and agent breakdowns, cost comparisons and CSV and SVG exports. The [standalone example](examples/dashboard.html) also imports v1.2.1 daily exports.
- Compare equal periods by model, device or agent. Export signed token and cost changes, including sources that appear in only one period.
- Add `stream --totals` with daily replacement snapshots, observed tokens per minute, zero-priced token counts, heartbeats and optional `--no-cost`. Include a [multi-machine Node example](examples/live.mjs) with a local browser chart.
- Emit the net increase when a cumulative Claude response grows, reduce stream startup memory and reuse cached days for eligible Claude weekly and monthly reports. [Reproduce the measurements](rust/bench/README.md).
- Respect contributor tiers in pricing matches, refresh offline GPT and Claude rates and support price changes beyond 272,000 input tokens where applicable.
- Retry transient release download failures up to twice in the npm installer. Invalid redirects and checksum failures still stop immediately.

## 1.2.1 · 2026-12-08

- Add `turbotokens gemini limits` (polling Cloud Code `retrieveUserQuota` via `GEMINI_OAUTH_ACCESS_TOKEN` or `oauth_creds.json`), `turbotokens gemini weekly`, and `turbotokens antigravity statusline` subcommand routing.
- Enrich `turbotokens [antigravity] limits` with active-window local token and API-equivalent cost accounting plus estimated remaining capacity at current model mix (both in terminal output and JSON fields `remainingPercent`, `windowLocalTokens`, `windowLocalCostUsd`, `estimatedRemainingTokens`, `estimatedRemainingCostUsd`).

## 1.2.0 · 2026-12-08

- Turbo Tokens is part of commits.sh: the repository moved to `commits-sh/turbotokens` (old `seammoney/turbotokens` links, installs and downloads redirect), the README and artwork say so, and the [developer guide](https://commits.sh/docs/turbotokens) on commits.sh covers building a real-time token feed. The `turbotokens` npm package and command names are unchanged.
- Support Gemini 4 (`argon`, `carbon`, `neon`, `hydrogen`, `live`), Gemini 3.8/3.5/3.1/3/2.5/2.0/1.5, Gemma 3/4, Gemini Orchestrators, Nano Banana, Deep Research, Robotics, Genie, and Antigravity (`agy` CLI / Desktop 2.0 / IDE): dynamic per-DB `model_id` resolution, guarded single-model `transcript.jsonl` fallback, embedded offline Google/Gemini/Gemma pricing, and date-effective Jan 1, 2027 `gemini-3.8-flash` pricing cutover ($0.75/$3.75 -> $1.50/$7.50) across all adapters while respecting `--pricing` overrides.
- Support `GEMINI_CLI_HOME`, `.antigravity` and macOS Application Support roots, and `turbotokens doctor` detection for Antigravity and Gemini CLI.
- Add `turbotokens [antigravity] limits` polling `agy usage --json`, real-time `turbotokens live` / `stream` for `--agent antigravity` (`agy`) and `--agent gemini`, and native Antigravity `statusLine.command` support in `turbotokens statusline`.
- Update `serde_json` to `1.0.157` and `rustix` to `1.1.6` (RUSTSEC-2026-0486).

## 1.1.8 · 2026-11-01

- Invalidate Claude parse and report caches so 1.1.7's fix reaches existing history. 1.1.7 kept the cache format version, so a cache warmed by 1.1.6 kept omitting every unchanged log's rows whose `iterations[].model` is null and only new rows were counted. On one Mac a 1.1.6-warmed cache gave 71.56B Claude tokens under 1.1.7; a fresh one gave 73.07B.

## 1.1.7 · 2026-11-01

- Count Claude Code responses whose `message.usage.iterations[].model` is `null`, which Claude Code 2.1.268 and later writes on ordinary responses. The null-field check matched that nested key and dropped the whole row; it now rejects `null` only at the fields the TypeScript loader validates. On one Mac's history this restored 1.50B tokens across 12 days, and every other day and model was unchanged.

## 1.1.6 · 2026-10-25

- Add Muse, Meta's `muse` coding-agent CLI: `turbotokens muse daily|weekly|monthly|session`, and agent `muse` in every unified report. It reads `~/.local/share/muse/sessions` (or `MUSE_DATA_DIR`, or `$XDG_DATA_HOME/muse`), including subagent logs, and counts reminder side-calls that Muse records only in the parent session.
- Price Muse at Meta's published rates, offline too, matched by exact model id. A bare id never takes a `-contributor` price, and a `-contributor` id never takes the full price.
- Update rustls-webpki and webpki-roots to patched versions (RUSTSEC-2026-0381, RUSTSEC-2026-0382).

## 1.1.5 · 2026-10-19

- Preserve Codex live totals when logs are replaced or truncated, without counting retained checkpoints again. Keep real counter resets and new sessions distinct.
- Preserve model and pricing metadata when usage records arrive before their metadata.
- Gate every native release on Codex replacement/truncation replay checks across macOS, Linux, and Windows on arm64 and x64.
- Update the Rustls dependency chain to patched versions.
- Move the project to `seammoney/turbotokens`; keep the `turbotokens` npm package and command names.

## 1.1.4 · 2026-09-08

- Fix fish completions printing missing-argument errors at the root and Claude command prompts.
- Keep partial Claude commands and flags in the right completion context; `turbotokens claude da` completes to `daily`, and `claude daily --mo` offers `--mode`.
- Add a real-fish regression check to CI. Usage report and cache behavior are unchanged.

## 1.1.3 · 2026-09-08

- Add `turbotokens stream` for a newline-delimited JSON feed of live token events (`live --json` is the same stream). Each usage event includes `totalTokens`.
- Add `turbotokens live --agent grok` / `stream --agent grok`, tailing Grok Build's `logs/unified.jsonl`.
- Include `agent` on live/stream usage events and snapshots (`claude`, `codex`, or `grok`).
- Restyle README graphics and native SVG exports: drop the glass frame and tracked type, use a flat page, and put terminal captures on a dark field.

- Keep Claude cached reports and live/daemon totals correct after rewrites, truncation, deletion/restoration, and duplicate winners moving between dates. Cache validation includes Unix and Windows change metadata.
- Bound derived report caches to 256 slots per report kind. Full-key validation turns slot collisions into cache misses; repeated updates no longer leave a file for every old history.
- Read mutable logs into owned buffers to avoid a crash when a file is truncated during an uncached scan. Uncached scans do more copying; unchanged reports still use both cache layers.
- Accept whitespace-formatted Claude and Codex JSON records without changing report schemas. Reject unreadable or malformed explicit configuration before printing a report.
- Isolate daemon IPC under the user's home directory and verify source, timezone, and cost context before reuse. Stop daemons through their verified protocol.
- Escape log-supplied terminal controls and give metrics responses an absolute write deadline.
- Fix npm installation from Git Bash on Windows by selecting the native ZIP extractor even when another `tar` appears first on PATH.
- Verify shell-install checksums and staged executables before replacing an install. Forward npm launcher shutdown signals and wait for the native child.
- Ship static Linux binaries checked on Ubuntu 22.04, Debian 12, and Alpine 3.22, for x64 and ARM64. All six native release targets now check report counts, cache invalidation, live rewrites, and deterministic log mutations.
- Add clearer macOS, Windows, and Linux installation instructions, a ccusage migration guide, and standalone documentation inside release archives.

## 1.1.2 · 2026-09-06

- Restyle heatmap and wrapped SVG exports with a shared Liquid Glass inspired material, brighter edges, and dark text. Report data and terminal output are unchanged.
- Apply the same material to README artwork, comparison charts, terminal previews, and the live recording.

## 1.1.1 · 2026-09-06

- Fix a panic when opening `turbotokens completions --help`. All declared help pages now have a rendering regression test.
- Include the full final calendar day when filtering unified sessions with `--until`, using the requested timezone. This also restores wrapped project statistics for sessions active on the final day. Affected filtered totals can increase because previously omitted sessions are included; report schemas are unchanged.
- Give SVG heatmaps a date range, usage total, and enough space for the legend even in one-day exports.
- Improve contrast and typography in yearly SVG cards. Long project/model labels fit the card and retain their full value in a tooltip; every agent appears in a wrapping legend.
- Publish reproducible native-binary comparisons against ccusage 20.0.20 and tokscale 4.15.1, with raw samples, hashes, and token-category checks.
- Replace README visuals with a consistent theme, direct CLI exports, and a live recording from isolated synthetic data. Expand installation, workflows, integrations, agent coverage, and troubleshooting.
- Generate the release checksum manifest automatically after all six platform builds finish.

See [GitHub releases](https://github.com/commits-sh/turbotokens/releases) for earlier versions and downloadable binaries.
