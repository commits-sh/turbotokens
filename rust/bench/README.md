# Benchmarks and accounting checks

The December 12, 2026 UTC measurements distinguish the [published v1.2.1 release](https://github.com/commits-sh/turbotokens/releases/tag/v1.2.1) from the [source build at e3ec843](https://github.com/commits-sh/turbotokens/tree/e3ec84351cfcb12fc6633b5f3a1ce387d34b04f9). Both report the workspace version `1.2.1`. The executable SHA-256 values in [the raw data](results/2026-12-12) identify them unambiguously.

## Live accounting

Starting an agent monitor and noticing a new record are separate measurements.

| Session data | Command | Median time to first line | Median peak memory |
| --- | --- | ---: | ---: |
| [Claude Code](results/2026-12-12/live-startup.json) | v1.2.1 `stream` | 752 ms | 1,200 MiB |
| Claude Code | Source `stream` | 336 ms | 485 MiB |
| Claude Code | Source `stream --totals` | 309 ms | 317 MiB |
| [Codex](results/2026-12-12/codex-startup.json) | v1.2.1 `stream` | 390 ms | 541 MiB |
| Codex | Source `stream` | 227 ms | 104 MiB |
| Codex | Source `stream --totals` | 216 ms | 81 MiB |

The Claude run covers 317,010 synthetic records in six files (725 MB). The Codex run uses one 233 MB session with 100,000 turns, each with a response and a usage record. All records fall on one UTC day. Each reader must return the same four token categories as the generated records. For both agents, `daily --json --no-cost` also matched byte for byte across the two builds outside the timer.

The timer runs from launching a native process until the first complete line of stdout. Peak RSS is measured through termination immediately after that line. Twelve rotated runs per mode follow one warm-up. The regular stream can replay events after that first line. The totals stream skips this replay.

In a separate [accounting replay](live-replay.md), the [release](results/2026-12-12/release-live.json) failed 3 of 114 checks on growing Claude responses. The [source build](results/2026-12-12/source-live.json) passed all 114. With a running stream, 20 small synthetic Claude writes took **18 ms median, 103 ms p95** from append to matching event at the default 100 ms check interval. Model generation, agent buffering, SSH, UI rendering and external services are outside that timer.

## Report cache parity

Run `python3 bench/scan-replay.py /path/to/1.6.0 /path/to/candidate` from
`rust/` with two builds using the same pricing snapshot. The script creates
an isolated home and cache, seeds the cache with the baseline, and compares
both `models` and `session` JSON against an uncached baseline after each
synthetic edit. It exercises copies, forks, growing and replaced logs,
unterminated tails, renames and corrupt cache entries.

### What the repeated reads cost

On December 25, 2026, a synthetic macOS run compared v1.6.0 (`f96575c`)
and the new reader. Both arm64 release builds used Rust 1.95.0 and the
same offline pricing snapshot. Each had its own `TURBOTOKENS_CACHE_DIR`.
The four files contained 65,013,317 bytes in total. Both reports counted
184 input tokens and 2 output tokens for December 10–12 UTC.

| Warm command | Wall time, old → new | CPU time, old → new | Log bytes read, old → new |
| --- | ---: | ---: | ---: |
| `models` | 354.098 → 79.310 ms | 56.791 → 11.331 ms | 127,947,286 → 0 |
| `session --no-cost` | 305.242 → 71.952 ms | 64.617 → 13.937 ms | 127,947,286 → 0 |

Each command used `--offline --json --timezone UTC --since 20261210 --until 20261212`.
Times are medians of five alternating warm runs per binary on a busy Mac.
CPU includes user and system time. A separate trace counted successful
`read(2)` bytes by file. macOS reported zero physical disk bytes on these
warm samples. Wall times are sensitive to other work on the machine.
Including cache reads, the trace recorded 127,947,483 → 2,728 bytes for
`models` and 127,947,468 → 2,741 bytes for `session --no-cost`.

The Claude file (30,408,893 bytes) hit its cache in both versions. The old
Codex reader scanned the child (5,243,397 bytes) twice. It read the parent
(18,874,935 bytes) and its partial copy (10,486,092 bytes) four times each,
plus 8,192 bytes each to locate opening counters. These passes supplied
report rows, the session index, parent history and copy context. The new
reader shared the first scan across those steps. With empty caches,
`models` read 158,356,179 log bytes in v1.6.0 and 65,013,317 in the new
build. Appending 182 bytes to the parent caused a single 18,875,117-byte
read of that file, then zero log bytes on the next run.

With only the parent, v1.6.0 scanned it once per report. Adding the fork
alone raised that to three scans of the parent and two of the child.
Repeating both roots and adding a nested symlink in separate trials did
not add reads. An unterminated Claude log showed a separate cache miss.
The old reader compared the length through the last newline with the full
file size, so it read all 30,409,081 bytes on each of two consecutive
`session` runs. The new reader served the second run from cache.

## Repeated reports

All numbers below are milliseconds, lower is faster. The release (`baseline` in the raw files) and source build (`turbotokens`) ran alongside the other tools. Each had its own cache.

| Data | Report and samples | v1.2.1 | Source | ccusage 20.1.3 | Tokscale 4.25.0 |
| --- | --- | ---: | ---: | ---: | ---: |
| 72 MB, 6 files | [Daily](results/2026-12-12/daily.json) | 18.3 | 13.9 | 48.4 | — |
| 72 MB, 1,000 files | [Daily](results/2026-12-12/many.json) | 15.3 | 14.3 | 47.7 | — |
| 725 MB, 6 files | [Daily](results/2026-12-12/daily.json) | 16.5 | 13.2 | 245.3 | — |
| 72 MB, 6 files | [Monthly](results/2026-12-12/monthly.json) | 45.7 | 14.5 | 40.0 | 127.8 |
| 725 MB, 6 files | [Monthly](results/2026-12-12/monthly.json) | 310.2 | 9.6 | 261.4 | 867.3 |

The released monthly command took longer than ccusage at both sizes. The source build reuses daily Claude cache entries for unfiltered monthly and weekly reports. A separate [cache experiment](results/2026-12-12/cache.json) on 725 MB took **303.80 ms** with the parse cache disabled and **11.61 ms** with it enabled. Every cached and uncached daily JSON result matched byte for byte. Both modes used warm OS reads. A cold disk or a history being modified can give different results.

### What we measured

- Apple M1 Max, macOS 26.6. Native ARM64 executables, one warm-up per tool, then twelve runs rotating the starting tool equally often. Median process wall time includes startup and JSON output. All tools used offline pricing. No daemon, network downloads or package manager in the timed command.
- Identical synthetic Claude logs, seed 42, heavy on cache reads. 31,701 or 317,010 records, each containing roughly 2 KB of simulated content. The 1B and 10B names describe recorded counters. These tools read counts from logs. They do no text tokenization here.
- Before timing, the harness sums input, output, cache writes and cache reads directly from the synthetic records and checks their sum against the generator total. Every trial must match all four independent counts. Cost estimates depend on pricing sources and were excluded from timed comparisons. The separate [release](results/2026-12-12/release-compat.json) and [source](results/2026-12-12/source-compat.json) compatibility suites compare 17 historical Claude cases with ccusage using fixed recorded costs.
- Tokscale's daily views and graph export serve a different purpose. The comparison with Tokscale uses the matching monthly JSON commands. File count, OS cache residency, background work, changes to the logs and choice of agent affect the result. These timings do not describe every adapter.

### Reproduce the December run

Run from the repository root with Python 3.9+, `file` and the four native binaries on the same architecture. On this Mac the competitors came from `@ccusage/ccusage-darwin-arm64@20.1.3` and `@tokscale/cli-darwin-arm64@4.25.0` via `npm pack`. The source was built in [release mode](../../README.md#build-from-source) with a [LiteLLM snapshot](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json) whose SHA-256 was `f4277e6bb6d4f0295ee6824db69e615fb7eac9a6cff9582ab1041b396fbd7736`.

```sh
source_bin="$PWD/rust/target/release/turbotokens"
release_bin=/path/to/v1.2.1/turbotokens
ccusage_bin=/path/to/native/ccusage
tokscale_bin=/path/to/native/tokscale
results=$(mktemp -d)
echo "$results"

for size in 1 10; do
  python3 rust/bench/gen_scaling_data.py "$results/tok-${size}B" "$size" \
    --models claude-opus-5-5 claude-sonnet-5-5 claude-fable-5-2
done
python3 rust/bench/shard_data.py "$results/tok-1B" "$results/many/tok-1B" 1000

for report in daily monthly; do
  python3 rust/bench/compare.py --turbotokens "$source_bin" --baseline "$release_bin" \
    --ccusage "$ccusage_bin" --tokscale "$tokscale_bin" --tokscale-offline \
    --data "$results" --sizes 1 10 --report "$report" --runs 12 \
    --output "$results/$report.json"
done
python3 rust/bench/compare.py --turbotokens "$source_bin" --baseline "$release_bin" \
  --ccusage "$ccusage_bin" --data "$results/many" --sizes 1 --report daily \
  --runs 12 --output "$results/many.json"

for build in release source; do
  binary="$source_bin"
  if [ "$build" = release ]; then binary="$release_bin"; fi
  python3 rust/bench/verify-ccusage.py --turbotokens "$binary" --ccusage "$ccusage_bin" \
    --output "$results/$build-compat.json"
done

CLAUDE_CONFIG_DIR="$results/tok-10B" TURBOTOKENS_BIN="$source_bin" \
  bash rust/bench/warm-bench.sh 12 "$results/cache.json"
python3 rust/bench/live-startup.py --baseline "$release_bin" --candidate "$source_bin" \
  --billions 10 --runs 12 --output "$results/live-startup.json"
python3 rust/bench/live-startup.py --baseline "$release_bin" --candidate "$source_bin" \
  --agent codex --billions 2 --runs 12 --output "$results/codex-startup.json"
python3 rust/bench/live-replay.py --turbotokens "$source_bin" \
  --samples 20 --output "$results/source-live.json"
```

The startup script creates a separate temporary history and is supported on Linux and macOS. For the published replay failures, run the last command with `"$release_bin"` and a new output name. It exits nonzero and retains an evidence directory next to the JSON. Only the temporary directory path is removed from the recorded failure report.

<details>
<summary>September 6, 2026 archive · v1.1.0 and older competitor builds</summary>

## Recorded comparisons

- [Daily reports: raw samples](results/comparison-daily.json), turbotokens 1.1.0 and ccusage 20.0.20.
- [Monthly reports: raw samples](results/comparison.json), turbotokens 1.1.0, ccusage 20.0.20, and tokscale 4.15.1.
- Apple M1 Max, macOS 26.6, September 6, 2026. All three binaries are **native arm64**, confirmed with `file`; hashes are in the results. The timing driver is Python under x64/Rosetta, but it launches the ARM binaries directly.
- Five measured runs per tool and size. A warm-up runs each tool first; timed runs rotate tool order. Charts and tables show medians. Raw samples retain variability, including the slower 1.81 GB ccusage daily result.
- Application caches and OS file reads are warmed before measurement. Actual OS cache residency and background work are not controlled. No daemon, npm launcher, package download, or initial pricing fetch is inside the timer.
- turbotokens and ccusage use `--offline`. Tokscale has no offline report flag in this release; its pricing cache is populated during warm-up. Its configuration and message cache use an isolated `TOKSCALE_CONFIG_DIR`.
- Each subprocess must return the expected **input, output, cache creation, and cache read totals**, not only their sum. Cross-tool cost and byte parity are not asserted: pricing sources and output schemas differ.
- Six files per dataset, across three projects and two sessions. There is roughly 2 KB of synthetic message content per event. Recorded usage is cache-read-heavy. The generator uses seed 42.

| Log size | Recorded token counters | Daily: turbotokens | Daily: ccusage |
| --- | ---: | ---: | ---: |
| 72 MB | ~1B | 10.9 ms | 78.1 ms |
| 362 MB | ~5B | 11.8 ms | 277.9 ms |
| 725 MB | ~10B | 11.6 ms | 585.4 ms |
| 1.81 GB | ~25B | 16.6 ms | 4,487.9 ms |
| 3.63 GB | ~50B | 12.9 ms | 3,649.2 ms |

At the largest size, the daily elapsed-time ratio is 3.649209125 / 0.0128925 = **283.05**. This is a result for a warmed Claude daily workload, not a general speed ratio across agents or commands.

| Log size | Monthly: turbotokens | Monthly: ccusage | Monthly: tokscale |
| --- | ---: | ---: | ---: |
| 72 MB | 37.6 ms | 70.8 ms | 107.3 ms |
| 362 MB | 146.6 ms | 273.0 ms | 339.8 ms |
| 725 MB | 262.9 ms | 539.0 ms | 751.3 ms |
| 1.81 GB | 621.8 ms | 1,230.2 ms | 1,858.8 ms |
| 3.63 GB | 1,544.7 ms | 4,827.0 ms | 3,990.8 ms |

**Limits:** this tests Claude logs, not all supported agents. Six large files do not represent a history with thousands of short sessions. File count, cache state, transcript contents, memory pressure, and hardware matter. Recorded token counters are numbers in the logs; the tools are not tokenizing 50 billion tokens of text. These results do not measure interactive UI rendering, app installation, subscription APIs, or live-event latency.

## A history with more files

[comparison-many-files.json](results/comparison-many-files.json) checks the daily commands on the same 72 MB / ~1B-token-counter dataset redistributed across **1,000 files**. The recorded medians are **12.66 ms** for turbotokens and **71.94 ms** for ccusage, with the same four-category count checks and five rotating runs. This adds a different file shape; the records remain synthetic.

```sh
python3 rust/bench/shard_data.py /tmp/tt-cache-scaling/tok-1B /tmp/tt-many-files/tok-1B 1000
```

Then use `compare.py --report daily --sizes 1 --data /tmp/tt-many-files` with the same binary paths and a separate `--output`. The destination of `shard_data.py` must be new.

## Reproduce the comparisons

Use Python 3 and native binaries for the same architecture. Pin versions before measuring. Do not compare an ARM turbotokens build with a competitor running under Rosetta.

For the recorded macOS ARM run, turbotokens came from the v1.1.0 release asset. The competitors came from npm's `@ccusage/ccusage-darwin-arm64@20.0.20` and `@tokscale/cli-darwin-arm64@4.15.1` packages. These contain native binaries, even though the top-level npm entrypoints are JavaScript launchers. Download with `npm pack`, extract with `tar`, and make the binaries executable if necessary. Other platforms have different package names.

Generate the five datasets (about 6.6 GB total, plus application caches):

```sh
for size in 1 5 10 25 50; do
  python3 rust/bench/gen_scaling_data.py "/tmp/tt-cache-scaling/tok-${size}B" "$size"
done
```

Run the matching monthly commands:

```sh
python3 rust/bench/compare.py \
  --turbotokens /path/to/native/turbotokens \
  --ccusage /path/to/native/ccusage \
  --tokscale /path/to/native/tokscale \
  --data /tmp/tt-cache-scaling \
  --output /tmp/comparison.json
```

Repeat with `--report daily --output /tmp/comparison-daily.json` for the two-tool daily comparison. Use `--sizes 1` for a small trial. Run measurements after builds and other CPU-intensive work finish.

The exact report commands are:

```sh
turbotokens claude monthly --offline --json
ccusage claude monthly --offline --json
tokscale monthly --client claude --home /path/to/isolated/home --json --no-spinner
```

`CLAUDE_CONFIG_DIR` points the first two tools at the generated dataset. The isolated tokscale home contains a `.claude` symlink to that same dataset. For daily reports, replace `monthly` with `daily` for turbotokens and ccusage. The script records commands, versions, architecture, hashes, categories, and every timing sample.

Render the images separately; matplotlib is a documentation dependency, not a CLI dependency:

```sh
python3 rust/bench/plot_comparison.py /tmp/comparison-daily.json assets/comparison-daily.png
python3 rust/bench/plot_comparison.py /tmp/comparison.json assets/comparison-monthly.png
```

## Cache enabled versus disabled

[cache-scaling.json](results/cache-scaling.json) records a separate run with the released turbotokens 1.1.0 ARM binary on the same M1 Max.

Five alternating cache-disabled/cache-enabled runs per size; both modes use warmed OS reads and offline pricing. Cache-disabled runs set `TURBOTOKENS_CACHE=off`. Every output must match **byte for byte** and equal the generated token total.

| Log size | Parse cache disabled | Parse cache enabled |
| --- | ---: | ---: |
| 72 MB | 29 ms | 9 ms |
| 362 MB | 108 ms | 9 ms |
| 725 MB | 216 ms | 9 ms |
| 1.81 GB | 510 ms | 10 ms |
| 3.63 GB | 1.10 s | 9 ms |

```sh
python3 rust/bench/cache-scaling.py \
  --data /tmp/tt-cache-scaling \
  --binary /path/to/native/turbotokens \
  --output /tmp/cache-scaling.json
python3 rust/bench/plot_scaling.py /tmp/cache-scaling.json assets/scaling-chart.png
```

The 9 ms cache experiment and 13 ms comparative result are different runs. Neither is a hard latency guarantee. Disabling the parse cache does not flush the operating system's file cache.

## Comparison scope

Feature descriptions were checked against installed command help and these pinned upstream READMEs:

- [ccusage at 5c0de7c](https://github.com/ccusage/ccusage/blob/5c0de7cc6e05d0078b8140bbb593a9dc2b3d49a5/README.md): 18 sources, reporting commands, Claude billing-block monitoring, and status-line integration.
- [tokscale at 4664d38](https://github.com/junhoyeo/tokscale/blob/4664d3866b7000a4cc12682947dae0430be513d2/README.md): interactive views, contribution graphs, sharing, and provider integrations. Installed 4.15.1 help exposes more than 50 client filters.

Tokscale provides daily views inside its TUI and graph export, but no matching standalone `daily --json` command. We compare all three tools using their monthly JSON report instead of treating different commands as equivalent.

The feature table describes documented strengths; it is not an exhaustive absence-of-feature audit. All three versions tested use native Rust. A comparison against an old JavaScript ccusage release would tell a different story and is not the basis for these claims.

</details>

## Other checks

### Live accounting across Turbo Tokens and Commits

[`live-replay.py`](live-replay.md) replays synthetic Claude and Codex histories
through the released binary's reports and stream, plus the actual Commits local
reader when supplied. It checks duplicate records, response growth, partial
writes, retained-history rotation/truncation, restart boundaries, and matched
event latency. It records failures without treating them as accepted baselines.
See the guide for commands and the distinction between reader latency and
visible application latency.

### Randomized Claude cache stress

The [December run](results/2026-12-12/source-stress.json) used seed 42 and 600 mutations. All 752 checkpoints passed. The local binary path was removed from the evidence.

`stress-claude.py` uses Python 3.9+ and the standard library to mutate an isolated
synthetic history. Each checkpoint compares the four token categories and recorded
cost against an independent ledger, then requires cached, warm, and uncached
daily JSON to match byte for byte. It exercises whitespace, partial-line
completion, same-size and larger rewrites, truncation, deletion/restoration, and
identical duplicates across files. The fixture stays bounded at six files with
at most 64 records each.

```sh
python3 rust/bench/stress-claude.py \
  --turbotokens /absolute/path/to/turbotokens \
  --seed 42 --steps 100 --output /tmp/claude-stress.json
```

For a soak, add `--duration-seconds 36000`; duration replaces the step limit and
the harness finishes the current mutation before stopping. It prints progress
every 30 seconds. Each child has a 15-second timeout. The executable is copied
at startup so concurrent builds cannot change the binary under test.

Add `--max-report-cache-files 256` to check that a long run stays within the
report-cache limit. The harness samples file count and logical byte size every
30 seconds and at completion, and records the largest sampled file count.
This limit applies to the single Claude daily report kind used by the harness;
parse-cache files are outside this limit.

Failures save a directory next to `--output` containing the seed/step evidence,
before/after synthetic files, cache, executable, harness, and actual stdout/stderr. The
JSON evidence contains a replay command. Temporary data and owned subprocesses
are cleaned up on success, failure, or interruption. This checks explicit Claude
daily reports with offline pricing, display mode, and UTC; live telemetry and
daemon protocols need separate checks.

`warm-bench.sh` checks cached/uncached parity on an existing Claude history:

```sh
CLAUDE_CONFIG_DIR=/path/to/claude rust/bench/warm-bench.sh 10
```

The older `scaling-bench.sh` and `latency-probe.sh` are development probes. Their output is not the source of the README comparison or a live-latency claim.
