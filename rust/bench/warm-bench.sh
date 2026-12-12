#!/usr/bin/env bash
# Run cached and uncached Claude daily JSON on the same input. Optional second
# argument saves timing metadata only. No report, log names or paths are saved.
set -euo pipefail
binary="${TURBOTOKENS_BIN:-$(dirname "$0")/../target/release/turbotokens}"
exec python3 - "$binary" "${1:-10}" "${2:-}" <<'PY'
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import tempfile
import time

command = [Path(sys.argv[1]).resolve(), "claude", "daily", "--offline", "--json"]
runs = int(sys.argv[2])
if runs < 1:
    raise SystemExit("Specify a positive run count.")
history = Path(os.environ.get("CLAUDE_CONFIG_DIR", Path.home() / ".claude")).resolve()
if not history.is_dir():
    raise SystemExit("Set CLAUDE_CONFIG_DIR to a real or generated Claude configuration directory.")

with tempfile.TemporaryDirectory(prefix="tt-warm-") as folder:
    env = dict(PATH=os.environ["PATH"], HOME=folder, USERPROFILE=folder, TZ="UTC",
               TURBOTOKENS_CACHE_DIR=str(Path(folder) / "cache"), CLAUDE_CONFIG_DIR=str(history))
    def run(mode):
        start = time.perf_counter()
        data = subprocess.check_output(command, env=dict(env, TURBOTOKENS_CACHE=mode), cwd=folder)
        return data, (time.perf_counter() - start) * 1000

    expected, _ = run("off")
    if run("on")[0] != expected:
        raise SystemExit("Warm-up JSON differs from the uncached report.")
    timings = {"off": [], "on": []}
    for i in range(runs):
        for mode in (("off", "on") if i % 2 == 0 else ("on", "off")):
            output, ms = run(mode)
            if output != expected:
                raise SystemExit(f"JSON changed on run {i+1}, cache {mode}. Check for active writers.")
            timings[mode].append(ms)
    for mode, times in timings.items():
        print(f"cache {mode}: {statistics.median(times):.2f} ms median, {runs} runs")
    print("Every report was byte-identical.")
    if sys.argv[3]:
        evidence = {
            "measured_at": datetime.now(timezone.utc).isoformat(),
            "host": platform.platform(),
            "binary_sha256": hashlib.sha256(command[0].read_bytes()).hexdigest(),
            "args": command[1:],
            "method": "One warm-up per mode. Alternating order, milliseconds including JSON output.",
            "runs": runs, "byte_parity": True, "samples_ms": timings,
            "median_ms": {mode: statistics.median(times) for mode, times in timings.items()},
        }
        Path(sys.argv[3]).write_text(json.dumps(evidence, indent=2) + "\n")
PY
