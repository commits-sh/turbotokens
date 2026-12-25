# Turbo Tokens 1.6.2 after review

The macOS arm64 release binary built from the code at `6f54a33` had SHA-256
`84509b0356e1e690136e07fd7d14ee83364749787859147e52f5458476ca7232`.
It used the same pricing snapshot and published 1.6.0 control as the
[earlier comparison](1.6.2.md). All inputs were synthetic.

| Check | Result |
| --- | --- |
| Pi replies across five report paths | 30/30 byte-identical to 1.6.0, including missing outer IDs in either order and the colon collision |
| Claude project filter with both symlink orders | 6/6 returned 2,000 tokens cold, warm and uncached |
| Move Codex log into archive | 30/30 each with caching enabled and disabled, 100 tokens |
| Truncate Claude log | 30/30 each with caching enabled, disabled and a writable mapping, 2,000 tokens |
| Replace a file while reading | 30/30 each for Claude and Codex with caching enabled and disabled, 4,000 and 200 tokens respectively |
| Counter histories | 486/486 identical, 117/162 correct in both, 45 shared errors |
| Scanner replay | 264/264 byte-identical, including three checks with an unreadable Codex log |
| Memory harness | 43/43 byte-identical with three samples, parse cache reuse and archive pruning passed |
| Claude stress | 127/127 checkpoints across 100 mutations |
| Rust workspace | 1,043 passed, 5 ignored, 19 filtered per CI |
| npm, packaging and examples | 59, 23 and 87 passed, plus launcher smoke |
| Live replay, harness tests and agent checks | 84, 12 and 8 passed, latency p95 58.21 ms |

An earlier run observed one old total during a Claude replacement. It checked
the offset before creating the replacement and could not establish whether
the edit preceded EOF. The final harness prepared replacements ahead of
time and verified a positive offset before EOF with each test child stopped.
All 270 edits happened during reads. The harness missed zero windows and
never retried an edited trial.

The harness cycled through direct daily, monthly and session reports and unified
daily, session and models reports. Each total matched a clean 1.6.0 read
after the edit. Run `python3 bench/scan-races.py "$OLD" "$NEW" --runs 30`
from `rust/`.

Formatting, strict workspace Clippy, and the locked release build passed.
Linux, Windows, Fish and the optional Swift comparison were outside this run.

The parallel fallback test passed 30/30 times and failed 30/30 with the
old size-balanced aggregation. Allowing incomplete daily or period summaries
to be written made the cache test fail independently for each kind. Both
Pi tests failed when the outer-ID change was restored.

## Three-sample medians from 1.6.0 to the review build

| Report | Peak MiB | CPU seconds | Wall seconds |
| --- | ---: | ---: | ---: |
| Cold models | 128.67 → 83.36 | 0.750 → 0.565 | 0.240 → 0.268 |
| Session after models | 130.95 → 76.42 | 0.726 → 0.193 | 0.221 → 0.097 |
| Warm models | 106.42 → 73.23 | 0.720 → 0.176 | 0.188 → 0.091 |
| Warm session | 125.16 → 78.03 | 0.753 → 0.197 | 0.215 → 0.107 |
| Cold session | 121.03 → 85.41 | 0.750 → 0.571 | 0.234 → 0.259 |

Warm reports completed about twice as fast as 1.6.0. Cold models and session
took 28 and 25 ms longer on the shared Mac. These are comparisons with
the published binary. They do not isolate the cost of the retry checks.
The separate 262,144-checkpoint case still used more memory on cold models
(66.83 MiB versus 7.33 MiB). Both versions counted 100 tokens.
