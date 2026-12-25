# turbotokens-adapter-claude

The Claude Code adapter: it turns the JSONL transcripts Claude Code writes per project and session
into the usage entries the reports render.

## Owns

- `daily.rs` — daily reports, including agent-progress records that session reports omit.
- `paths.rs` — environment variables, default directories, and file discovery.
- `cache.rs` — on-disk parse cache: per-file scanned entries keyed by path and file identity/change metadata.
- `live.rs` — the `turbotokens live` real-time telemetry stream (dashboard, NDJSON, and human-line output modes).

Anything that is not specific to this source belongs in `turbotokens-core` or
`turbotokens-adapter-common` instead.

## Data source

- `~/.claude/projects/**/*.jsonl` and `~/.config/claude/projects/**/*.jsonl`

Record shapes, token mapping, and cost rules are documented in [`src/README.md`](src/README.md).

Reads plain files through `turbotokens-adapter-common`, which handles file
discovery and ordered parallel reads.

## Watching active logs

Live readers check both default directories even if your first session starts
after the collector. For a log that grows during the first read, the collector
checks the opening bytes again, reports that history and consumes the suffix
on its next pass. If a file is temporarily unreadable at startup, the first
successful read adds its history without raising the live token rate.
The stream processes a JSONL record when its terminating newline arrives.

## Parse cache

Daily and full reports share one `combined-*.bin` entry per log in
`parse-v1/claude`. The old daily entries lacked session fields. The old
full entries omitted daily-only agent-progress wrappers. The first scan
builds a combined projection, tagging those extra rows so that sessions and
period reports skip them. It leaves the separate 1.6.0 files intact for
downgrades. Unfiltered scans remove combined entries outside the discovered
file set and abandoned combined-cache temporary files older than 24 hours.
Changing the configured roots can therefore cause a cache miss.

The scanner retains the final line even without a newline. For a growing
file, it verifies the bytes through the last newline, then parses from that
boundary. A mismatch forces a full parse. On macOS a matching write
generation and identity permit reuse without opening the log. An unavailable
or zero generation bypasses caching. On other platforms exact hits include
a streamed content check to catch same-size edits with unchanged timestamps.

The default cache lives in `~/Library/Caches/turbotokens` on macOS,
`$XDG_CACHE_HOME/turbotokens` (or `~/.cache/turbotokens`) on other Unix systems,
and `%LOCALAPPDATA%/turbotokens` on Windows. Without a usable home directory,
automatic caching is disabled.

`TURBOTOKENS_CACHE_DIR` selects a trusted cache directory explicitly.
`TURBOTOKENS_CACHE=off` disables the cache. New cache directories and files use
Unix permissions `0700` and `0600`, respectively. `turbotokens doctor` reports
the selected location. Existing temporary caches are left untouched.

Whole-report caches keep at most 256 blobs per report kind in `report-v2`.
New report keys replace colliding slots; every read verifies the complete key
and checksum before using the result. Storage grows with report size, rather
than the number of history updates. Legacy `report-v1` caches are left untouched.

Offline summary keys cover the resolved time zone, model aliases, embedded
prices, overrides, cost mode, project grouping and filter, and the ordered
source paths and file identities. An empty project filter differs from an
omitted filter. Multiple account paths resolving to one projects directory
contribute its files once.

Daily reports use a resident daemon only when its indexed Claude directories,
pricing, aliases and load options match the current configuration. Older
daemons without these checks are bypassed. Restart the daemon after upgrading
to use its in-memory index.

Report scans use 128 KiB buffers and finish the last line of each chunk
before parsing. An unusually long line can grow that buffer. Up to four
workers deliver one file each in discovery order for duplicate resolution.
Failed reads veto publication of both daily and period reports. Concurrent
writes can still change history during a report. Rerun after writes settle
for stable totals.

Live and resident indexes check file identity/change metadata on each poll,
including Unix inode and change time, and Windows file change time. When a file
changes, they verify its
existing bytes before treating growth as an append. Rewritten,
truncated, deleted, or restored logs rebuild the in-memory totals, including
duplicates that survive in other files. This rebuild does not emit historical
records as new usage; it clears the trailing burn window. Unchanged files need
no content reads, while verifying an append reads the active file's full prefix.
If a surviving file changes during a rebuild read, the previous index stays in
place until a later poll can read every surviving file coherently. Poll intervals
set scan cadence; verification time grows with the active file size.

## Public surface

- `paths::timestamp_from_line`
- `paths::claude_paths`
- `paths::extract_project`
- `paths::extract_session_parts`
- `paths::usage_files`
- `load_entries`
- `load_daily_summaries`
- `run_live`
- `usage_limit_reset_time_from_line`

## Depends on

- `turbotokens-adapter-common`
- `turbotokens-core`
- `jiff`
- `memchr`
- `rustc-hash`
- `serde`
- `serde_json`

## Build layer

Built in the `adapters` Crane artifact layer; the layer compiles all adapters in one Cargo invocation, so they build concurrently.
