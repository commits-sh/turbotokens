#!/usr/bin/env python3
"""Compare native Claude stream startup on a temporary synthetic history (Linux/macOS)."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import select
import statistics
import subprocess
import sys
import tempfile
import time

MODELS = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"]
COUNTERS = ["inputTokens", "outputTokens", "cacheCreationTokens", "cacheReadTokens"]
COMMAND = ["stream", "--agent", "claude", "--timezone", "UTC", "--offline"]


def sample(binary, args, env, expected, day):
    start = time.perf_counter()
    child = subprocess.Popen([binary, *args], env=env, cwd=env["HOME"], stdout=subprocess.PIPE)
    try:
        if not select.select([child.stdout], [], [], 60)[0]:
            raise RuntimeError("No first line within 60 seconds")
        first = child.stdout.readline()
        seconds = time.perf_counter() - start
    finally:
        # wait4 reports peak RSS for this specific process, not the high-water
        # mark across all children of the harness.
        child.terminate()
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        child.stdout.close()
    row = json.loads(first)
    kind = "totals" if "--totals" in args else "snapshot"
    if row["type"] != kind or row["date"] != day:
        raise RuntimeError("Unexpected stream header or UTC day changed during test")
    if [row[key] for key in COUNTERS] != expected or row["totalTokens"] != sum(expected):
        raise RuntimeError("Initial totals do not match generated token categories")
    return {"seconds": seconds, "peak_rss_bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path, help="Native released binary")
    parser.add_argument("--candidate", required=True, type=Path, help="Native build with stream --totals")
    parser.add_argument("--billions", type=float, default=1)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if args.runs < 3 or args.billions <= 0 or not sys.platform.startswith(("darwin", "linux")):
        parser.error("Use Linux or macOS, a positive dataset size and at least three runs")
    started = datetime.now(timezone.utc)
    day = started.date().isoformat()
    with tempfile.TemporaryDirectory(prefix="tt-startup-") as temp:
        folder = Path(temp)
        data = folder / ".claude"
        env = {"HOME": temp, "USERPROFILE": temp, "PATH": os.environ["PATH"], "TZ": "UTC",
               "CLAUDE_CONFIG_DIR": str(data), "TURBOTOKENS_CACHE_DIR": str(folder / "cache")}
        subprocess.run([sys.executable, Path(__file__).with_name("gen_scaling_data.py").resolve(),
                        data, str(args.billions), "--day", day, "--models", *MODELS],
                       check=True, env=env, cwd=temp)
        files = list(data.rglob("*.jsonl"))
        expected = [0] * 4
        for file in files:
            with file.open() as rows:
                for raw in rows:
                    counts = json.loads(raw)["message"]["usage"]
                    for i, key in enumerate(("input_tokens", "output_tokens", "cache_creation_input_tokens",
                                             "cache_read_input_tokens")):
                        expected[i] += counts[key]
        if sum(expected) != int((data / "TOTAL_TOKENS").read_text()):
            raise RuntimeError("Generator total disagrees with JSONL counters")

        variants = {"release": (args.baseline.resolve(), COMMAND),
                    "source": (args.candidate.resolve(), COMMAND),
                    "source_totals": (args.candidate.resolve(), COMMAND + ["--totals"])}
        results = {}
        for name, (binary, command) in variants.items():
            results[name] = {
                "version": subprocess.check_output([binary, "--version"], env=env, text=True).strip(),
                "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "args": command, "samples": []}
            sample(binary, command, env, expected, day)
        names = list(variants)
        for i in range(args.runs):
            offset = i % len(names)
            for name in names[offset:] + names[:offset]:
                binary, command = variants[name]
                results[name]["samples"].append(sample(binary, command, env, expected, day))
        for name, item in results.items():
            for key in ("seconds", "peak_rss_bytes"):
                item["median_" + key] = statistics.median(s[key] for s in item["samples"])
            print(name, round(item["median_seconds"] * 1000, 1), "ms",
                  round(item["median_peak_rss_bytes"] / 2**20, 1), "MiB")
        metadata = {
            "measured_at": started.isoformat(), "platform": platform.platform(), "models": MODELS,
            "method": "Warm OS reads. One warm-up each, rotating order. Start to first complete stdout line. "
                      "Peak process RSS up to termination after that line. All records on the same UTC day.",
            "files": len(files), "bytes": sum(path.stat().st_size for path in files),
            "counters": dict(zip(COUNTERS, expected)), "token_parity": True, "tools": results}
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(metadata, indent=2) + "\n")


if __name__ == "__main__":
    main()
