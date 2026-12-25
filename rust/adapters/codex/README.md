# turbotokens-adapter-codex

The Codex adapter: it turns Codex session JSONL, including forked and replayed sessions
into the usage entries the reports render.

## Owns

- `aggregate.rs` — grouping events into report periods, including cross-session dedupe.
- `cache.rs` — caching per-file inputs to replay and verifying appends.
- `loader.rs` — reading the source, dedupe, and date filtering.
- `parser.rs` — raw record parsing, token mapping, and model naming.
- `paths.rs` — environment variables, default directories, and file discovery.
- `replay.rs` — detecting history that a forked or subagent session replays.
- `report.rs` — the JSON and table shapes where they differ from the shared ones.
- `speed.rs` — resolving the service tier that priced each request.
- `types.rs` — types that stay inside this adapter.

Anything that is not specific to this source belongs in `turbotokens-core` or
`turbotokens-adapter-common` instead.

## Data source

With several comma-separated `CODEX_HOME` paths, auto pricing applies each
home's default only to its own requests without a recorded tier. An empty
home cannot reprice another home's turns. For matching copies, a recorded
tier takes precedence over a default. When the only evidence is conflicting
defaults, the estimate uses the standard rate. Explicit `--speed` choices
still apply across the entire report.

- `~/.codex/sessions/**/*.jsonl`
- `~/.codex/archived_sessions/**/*.jsonl`

Record shapes, token mapping, and cost rules are documented in [`src/README.md`](src/README.md).

Reads plain files through `turbotokens-adapter-common`, which handles file
discovery and ordered parallel reads.

## Report cache

Reports encode the accounting inputs of each log as they scan it. The
`parse-v1/codex/rows-v2-*.bin` entry holds packed counters, model and tier
changes, headless usage, and a header index. Message bodies and instructions
stay out of the cache. The report retains IDs and offsets across files.
Copies look up only their opening counters. Forks compare parent prefixes
through fork time and release the counters when matching ends. Up to four
workers read report files. A lazy index can use up to four additional
workers, each holding one packed file. A replay lookup can temporarily hold
a second file alongside the child.

Standalone reports parse files in parallel and resolve duplicates in
discovery order, as in 1.6.0 with `--single-thread`. When a partial copy
infers the same model that the original recorded, the first matching event
determines the `isFallback` flag. Recorded service tiers still reconcile
across all copies.

An exact hit checks identity and timestamps. On macOS the write generation
must be available and nonzero. Other systems verify file contents as well.
The source modification time used for headless dates comes from that same
snapshot. A growing log needs a read of the complete prefix to rule out a
rewrite. If the hash matches, parsing resumes at the last newline, including
any unfinished line. Metadata is checked before prefix verification and
again after EOF. A rewrite, truncation or replacement discards buffered
bytes and starts a fresh read. A short reported length cannot cap a read.
Corrupt entries trigger a full scan.

Every use of a parent or copy in a report must match its first version.
If neither the original projection nor a fresh read supplies that version,
the report drops its rows and indexes and restarts without disk caching.
A second restart retains the packed logs for the rest of that report.
This exceptional path can use memory proportional to the entire history.

Each full discovery removes obsolete rows-v1 entries and rows-v2 entries
outside the current set of paths. A move to `archived_sessions` therefore
replaces the old entry. Switching configured roots may evict entries for the
previous roots. The sweep also removes abandoned parse-cache temporary
files older than 24 hours. Linked and live views skip this sweep.

Parse storage scales with retained records. A count with a 24-byte timestamp,
no model override and both last and total usage takes 110 bytes. With only
one usage it takes 70 bytes. A consecutive identical count in the same scan
of complete lines takes one byte and replays as a separate record.
Headers, model and tier changes, headless rows
and the per-file footer add to that size. There is no fixed byte limit.
Set `TURBOTOKENS_CACHE_DIR` for a separate cache or
`TURBOTOKENS_CACHE=off` to disable disk caching.

## Live file replay

`turbotokens codex live --json --offline` retains accounting checkpoints when
an atomic replacement or an observed file shrink rewinds the byte reader.
Retained token-count records do not spend tokens again or move the cumulative
baseline backwards. Model metadata is replayed so subsequent events retain
the correct price. A different `session_meta.id` starts a new logical counter.

Live mode uses the daily reader's parent-prefix rule for forks and spawned
threads. It also checks the daily event identity across paths, so archiving
a session or copying a log does not create a burst of new spend. A copy can
supply missing service-tier metadata. This can revise the estimate on the
next snapshot without adding tokens. Use `stream --totals` for a counter.
The default event feed does not retroactively change lines already printed.

When the parent is unavailable or a fork rewrote its history, both readers
use timestamp spacing to identify a replay burst. A partial log that contains
only one unrecognized inherited event cannot establish a burst. Reconcile
against the daily report when recovering incomplete histories.

The live estimate uses the same per-request pricing as `codex daily` in
automatic speed mode. The request size includes cached input. Recorded
standard and priority tiers take precedence over the configured default.
For requests without a recorded tier, auto mode checks the top-level
`service_tier` string in Codex's `config.toml`. A saved profile or an example
inside instructions cannot turn on fast pricing. An unreadable or invalid
configuration supplies no fast default.
When a log omits the model, check `turbotokens codex daily --json --offline`
for `isFallback` on the model. A fallback price is an estimate.

Both cumulative and timestamped `last_token_usage` records are covered.
Headless completions without request IDs use occurrence counts during a
re-read: two identical retained completions remain two, and another identical
append still counts. Missing history with indistinguishable headless events
cannot establish which occurrences are new.

This does not detect every concurrent rewrite: an in-place truncate followed
by regrowth past the old offset between polls can still look like an append.
The startup snapshot/historical-event contract and daily-report format are
unchanged. See the [live replay harness](../../bench/live-replay.md) and
[live integration tests](../../../examples/live.test.mjs) for fixtures.

## Public surface

- `aggregate::aggregate_events`
- `aggregate::filter_events_by_date`
- `aggregate::load_groups`
- `loader::load_codex_events`
- `loader::load_codex_events_from_directory`
- `report::calculate_codex_model_cost`
- `report::calculate_group_cost`
- `report::codex_model_missing_pricing`
- `report::non_cached_input_tokens`
- `speed::CodexSpeedPolicy`
- `speed::resolve_codex_speed`
- `types::CodexGroup`
- `types::CodexModelUsage`
- `types::CodexRawUsage`
- `types::CodexServiceTier`
- `types::CodexTokenUsageEvent`
- `types::CodexUsageBucket`
- `types::merge_codex_service_tiers`
- `run`
- `report_json`

## Depends on

- `turbotokens-adapter-common`
- `turbotokens-core`
- `compact_str`
- `jiff`
- `memchr`
- `rustc-hash`
- `serde`
- `serde_json`

## Build layer

Built in the `adapters` Crane artifact layer; the layer compiles all adapters in one Cargo invocation, so they build concurrently.
