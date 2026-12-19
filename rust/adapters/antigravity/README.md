# turbotokens-adapter-antigravity

The Antigravity adapter reads SQLite conversations and token-bearing CLI
transcripts for reports and live accounting. It is a separate source
boundary from the Gemini CLI adapter, so unified reports preserve source
attribution.

## Owns

- `loader.rs` — database discovery, ordered reads, and identity-based deduplication.
- `parser.rs` — SQLite row handling, generator/step metadata protobuf decoding, token buckets, retries, and model naming.
- `paths.rs` — environment variables, default roots, and `.db` discovery.
- `report.rs` — the JSON and table shapes where they differ from the shared ones.

Anything that is not specific to this source belongs in `turbotokens-core` or
`turbotokens-adapter-common` instead.

## Data source

Reports prefer a session's SQLite usage. If the database is missing or has
no usage yet, reports use `brain/<session>/.system_generated/logs/transcript.jsonl`.
A later database takes precedence on the next report. Live mode tails the
transcript if present and uses SQLite for other sessions. A partially flushed
session can differ between readers until both sources catch up.

The reader checks these default roots.

- `~/.gemini/antigravity/`
- `~/.gemini/antigravity-cli/`
- `~/.gemini/antigravity-ide/`
- `~/.gemini/antigravity-backup/`
- `~/.config/antigravity/`
- `~/.antigravity/`
- `~/Library/Application Support/Antigravity/` (with `conversations/` or `brain/`)

`ANTIGRAVITY_DATA_DIR` accepts one or more comma-separated data roots. Each
root may contain a `conversations/` child or be the conversation directory
itself. Each database read uses a read-only transaction so a concurrent save
cannot mix old generation rows with new steps. Changes committed during the
read appear on the next scan. Full reports use a 500 ms SQLite busy timeout
to let short saves finish. A persistent lock fails the report. Live and
statusline reads skip busy files without waiting. Databases must provide
the `gen_metadata` table.
When present, the `steps` table contributes step and retry usage, and
`trajectory_metadata_blob` supplies the timestamp fallback; otherwise the
database file's mtime is used. SQLite, row-iteration, and protobuf failures
are reported instead of becoming empty or partial reports.

Usage records report input, total output, cache creation, cache read,
reasoning, and visible output tokens. Reasoning is carried as an extra
total-token bucket and priced at the model's output rate. Models come from the
recorded model label or dynamic per-DB `model_id` resolution, normalized to
LiteLLM-style names; Google provider records also try the `google/`, `gemini/`,
`vertex_ai/`, and `openrouter/google/` pricing prefixes. Reference pricing for
`gemini-3.8-flash` switches from $0.75/$3.75 per 1M input/output to
$1.50/$7.50 starting January 1, 2027 at 00:00:00 UTC. Retries and duplicate
copies of the same conversation are deduplicated by response, provider, and
message identities, keeping the max token counts.

For older metadata that only contains a numeric model ID, the reader uses
the conversation's own model labels first. The fallback table recognizes
Carbon (M427), Hydrogen (M525, M530 and M531) and Neon (M532 to M535).
Other unknown IDs stay unresolved unless a label can be recovered.

With Turbo Tokens 1.2.0+, `--agent antigravity` (`agy`) supports `live`,
`stream`, and `turbotokens antigravity limits`; 1.2.1+ adds `turbotokens
antigravity statusline` and `estimatedRemainingTokens` /
`estimatedRemainingCostUsd` capacity estimates on active quota windows.

## Public surface

- `loader::load_entries`
- `report::summarize_entries`
- `run`

## Depends on

- `turbotokens-adapter-common`
- `turbotokens-core`
- `jiff`
- `serde_json`
- `sqlite`

## Build layer

Built in the `adapters` Crane artifact layer; the layer compiles all adapters in one Cargo invocation, so they build concurrently.
