# turbotokens-adapter-gemini

The Gemini CLI adapter: it turns chat JSON and JSONL files
into the usage entries the reports render.

## Owns

- `loader.rs` — reading the source, dedupe, and date filtering.
- `parser.rs` — raw record parsing, token mapping, and model naming.
- `paths.rs` — environment variables, default directories, and file discovery.
- `report.rs` — the JSON and table shapes where they differ from the shared ones.

Anything that is not specific to this source belongs in `turbotokens-core` or
`turbotokens-adapter-common` instead.

## Data source

- `${GEMINI_DATA_DIR}` comma-separated session directories, or
- `${GEMINI_CLI_HOME}/.gemini/tmp` (falling back to `${GEMINI_CLI_HOME}/tmp`), plus `~/.gemini/tmp/**/chats/*.{json,jsonl}`

Reads plain files through `turbotokens-adapter-common`, which handles walking, size-balanced
chunking, and ordered parallel reads. Reference pricing for `gemini-3.8-flash` switches from
$0.75/$3.75 per 1M input/output through December 31, 2026 UTC to $1.50/$7.50 starting
January 1, 2027 at 00:00:00 UTC. Antigravity SQLite data is owned by the standalone
`turbotokens-adapter-antigravity` source.

With Turbo Tokens 1.2.1+, `turbotokens gemini` also supports `weekly` (Monday week start)
and `limits` (queries Cloud Code `retrieveUserQuota` using `GEMINI_OAUTH_ACCESS_TOKEN`
or `~/.gemini/oauth_creds.json`; run `gemini` once when the token is expired),
alongside live `turbotokens live --agent gemini` / `turbotokens stream --agent gemini`.

## Public surface

- `loader::load_entries`
- `report::report_from_rows`
- `report::summarize_entries`
- `run`

## Depends on

- `turbotokens-adapter-common`
- `turbotokens-core`
- `jiff`
- `serde`
- `serde_json`

## Build layer

Built in the `adapters` Crane artifact layer; the layer compiles all adapters in one Cargo invocation, so they build concurrently.
