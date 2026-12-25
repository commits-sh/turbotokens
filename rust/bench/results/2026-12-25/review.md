# Turbo Tokens 1.6.2 release checks

The macOS arm64 binary built from `4274c81` has SHA-256
`ebdad90ffcf9d5714728b0f8089842a7a02198c4a7de3cb1304701d96f037925`. Tests used synthetic homes,
the [published 1.6.0 binary and its pricing snapshot](1.6.2.md), offline
reports and the shared low-priority queue.

## Warm models reports during writes

| Binary | Quiet CPU | Busy CPU | Ratio | Quiet elapsed | Busy elapsed | Ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1.6.0 | 0.8368 s | 0.8158 s | 0.975× | 0.2807 s | 0.2911 s | 1.037× |
| 1.6.2 | 0.3865 s | 0.3893 s | 1.007× | 0.3163 s | 0.3320 s | 1.050× |

[The benchmark](../../scan-busy.py) starts with 2,048 logs split evenly
between Claude and Codex, 512 turns each, or 104,857,600 tokens. It warms
the binary's own parse cache before each timed `models --offline --json`
report. The writer appends to 10 Claude and 10 Codex logs and creates one
session every 50 ms. CPU is user plus system time of the report process.
Elapsed time includes scheduling on the shared Mac.

The table gives medians of [11 runs per condition](warm.csv), alternating
binary and writer order. Each measured total fell within the counts at
launch and exit. After 132 new sessions, both binaries returned byte-identical
JSON with 105,134,800 tokens. The limit is 1.30× quiet for both metrics.

The candidate used 52% less CPU during writes than 1.6.0 and took 41 ms
longer in elapsed time. The gate compares medians. Individual runs varied,
with one busy candidate run at 1.0604 s CPU and 0.5454 s elapsed.

An intermediate build passed the CPU limit at 1.107× but missed elapsed
time at 1.574× in seven samples. The final change also covers an append
between the cache lookup and opening the Codex file. The report keeps that
read in memory for replay, so it can use the same rows without reopening
the growing log. A new session can appear on the next invocation.

## Changes during a read

| Edit | Cache off | Cache on | Writable mapping | Tokens |
| --- | ---: | ---: | ---: | ---: |
| Codex move to archive | 30/30 | 30/30 | — | 100 |
| Claude truncation | 30/30 | 30/30 | 30/30 | 2,000 |
| Codex replacement | 30/30 | 30/30 | — | 200 |
| Claude replacement | 30/30 | 30/30 | — | 4,000 |

[The race harness](../../scan-races.py) paused each candidate child and
confirmed a position strictly inside the open 40 MiB file before editing.
It cycled through direct daily, monthly and session reports and unified
daily, session and models. All 270 totals matched both the expected count
and a clean 1.6.0 read after the edit. One extra uncached Claude
replacement trial finished before the edit and passed the original-total check.
No edited trial was retried.

The scanner keeps the rows it read before a move or truncation. For a
replacement, it reads the new file. A separate local run checked the
cache directories before running the reference. All 210 confirmed edits
left no parse entry for the edited log and no Claude summary for an
edited Claude file. These included 30 appends per provider, 30 moves,
60 truncations and 30 replacements per provider. Two other children
finished before the edit and passed the unchanged-total check.

## Aliases and unreadable neighbours

Both binaries passed each check. Each six-check set exercised both
`CLAUDE_CONFIG_DIR` orders with cold, warm and disabled caches.

| Fixture | Result per binary |
| --- | --- |
| Two aliases to `projects/account`, `claude daily --project demo` | 6/6 at 2,000 tokens |
| Same aliases in both orders, six other report and lookup commands | 12/12 at 2,000 tokens |
| Second log in the same project, `claude session` | 6/6 with separate `alpha` and `beta` sessions, 4,000 tokens |
| Ordinary account and an alias under `projects/`, `--project demo` | 6/6 at 2,000 tokens |
| T3 with one unreadable link and one readable neighbour per provider | 18/18 daily, weekly and monthly reports at 2,000 tokens and one session with usage |
| T3 streams on the same fixtures | 8/8 snapshots across `--totals` and `--insights`, including updates |

The blocked link contained 3,000 tokens and stayed at mode 000 throughout
each test. The readable log grew from 2,000 to 2,300 and then 2,600 tokens.
The tests ran separately for Claude and Codex.

## Other checks

| Check | Result |
| --- | --- |
| Locked release build, formatting, strict workspace Clippy | Passed |
| Rust workspace | 1,042 passed, 0 failed, 5 ignored, 19 pricing tests filtered per CI |
| Scanner replay | 264/264 byte-identical, including three with an unreadable Codex log |
| Counter replay | 486/486 byte-identical, 117/162 correct in both, 45 shared errors |
| Three-sample memory run | 43/43 byte-identical, cache reuse and archive pruning passed |
| Claude stress | 127/127 checkpoints across 100 mutations, seed 42 |
| Pi copies, missing IDs and colon collision | 30/30 byte-identical across five report paths |
| Live replay | 84/84 checks, five latency samples, p95 70.40 ms |
| Replay harness, agent insights and sources | 12, 3 and 5 passed |
| npm, packaging and examples | 59, 23 and 87 passed, plus local and global launcher and npx smoke checks |

## Memory and timing on the 148-log comparison

Three-sample medians show 1.6.0 → candidate. Both versions counted
7,442,256 tokens. Archiving the Codex logs left 148 parse entries.

| Report | Peak MiB | CPU seconds | Elapsed seconds |
| --- | ---: | ---: | ---: |
| Cold models | 128.89 → 84.45 | 0.742 → 0.550 | 0.220 → 0.225 |
| Session after models | 129.34 → 82.88 | 0.766 → 0.184 | 0.198 → 0.086 |
| Warm models | 122.69 → 75.08 | 0.739 → 0.175 | 0.189 → 0.074 |
| Warm session | 117.98 → 82.59 | 0.756 → 0.191 | 0.178 → 0.084 |
| Cold session | 120.98 → 88.00 | 0.767 → 0.578 | 0.189 → 0.233 |

The separate 262,144-checkpoint case still used more memory for cold
models (66.61 MiB versus 7.17 MiB). Both versions counted 100 tokens.
Linux, Windows, Fish and the optional Swift comparison were outside this run.
