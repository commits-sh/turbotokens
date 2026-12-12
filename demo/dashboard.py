#!/usr/bin/env python3
"""Refresh the interactive example from two synthetic homes, without reading local logs."""
import argparse
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import random
import subprocess
import tempfile

from showcase import ROOT, append, claude_event

END = datetime(2026, 12, 11, 12, tzinfo=timezone.utc)
FIELDS = ("inputTokens", "cacheCreationTokens", "cacheReadTokens", "outputTokens")
DASHBOARD = ROOT / "examples/dashboard.html"


def seed(home, device):
    rng = random.Random(417 + device)
    for day in range(30):
        stamp = END - timedelta(days=29 - day)
        when = stamp.isoformat()
        volume = rng.randint(1, 5) + day // 9
        if stamp.weekday() in (5, 6):
            volume //= 3
        if day in (8, 21, 28):
            volume += 6
        if volume == 0 or (device and day % 4 == 0):
            continue
        # Laptop sessions tend to use Claude Code. The second device runs
        # longer Codex batches and some Gemini CLI requests.
        if not device or day % 2:
            for turn in range(volume * (2 if device else 5)):
                event = claude_event(when, day * 100 + turn, "demo", rng)
                if device:
                    event["message"]["model"] = "claude-fable-5-2"
                append(home / ".claude/projects/demo/usage.jsonl", event)
        if device or day % 3:
            codex = home / ".codex/sessions" / f"day-{day}.jsonl"
            append(codex, {"type": "session_meta", "timestamp": when,
                           "payload": {"id": f"{device}-{day}", "cwd": "/demo/app"}})
            append(codex, {"type": "turn_context", "timestamp": when, "payload": {
                "model": "gpt-6.3-astra" if device else "gpt-6.2-sol"}})
            cumulative = {}
            for turn in range(volume * (2 if device else 1)):
                usage = {"input_tokens": rng.randint(35000, 155000), "output_tokens": rng.randint(290, 8100)}
                usage["cached_input_tokens"] = int(usage["input_tokens"] * rng.uniform(.48, .97))
                usage["total_tokens"] = usage["input_tokens"] + usage["output_tokens"]
                for key, count in usage.items():
                    cumulative[key] = cumulative.get(key, 0) + count
                append(codex, {"type": "event_msg", "timestamp": (stamp + timedelta(seconds=turn)).isoformat(),
                               "payload": {"type": "token_count", "info": {
                                   "total_token_usage": cumulative, "last_token_usage": usage}}})
        if device and day % 5 != 1:
            gemini = home / ".gemini/tmp/demo/chats" / f"session-{day}.jsonl"
            append(gemini, {"sessionId": f"demo-{day}", "projectHash": "demo", "startTime": when})
            for turn in range(volume):
                inputs, outputs = rng.randint(45000, 120000), rng.randint(240, 4900)
                append(gemini, {"id": f"{day}-{turn}", "timestamp": when, "type": "gemini",
                                "model": "gemini-4-carbon", "tokens": {
                                    "input": inputs, "output": outputs, "cached": inputs // 2,
                                    "total": inputs + outputs}})


def rows(binary, device, label):
    with tempfile.TemporaryDirectory(prefix="tt-example-") as folder:
        seed(Path(folder), device)
        env = {"HOME": folder, "USERPROFILE": folder, "PATH": os.environ["PATH"],
               "TZ": "UTC", "TURBOTOKENS_CACHE_DIR": str(Path(folder) / "cache")}
        output = subprocess.check_output(
            [binary, "daily", "--offline", "--timezone", "UTC", "--by-agent", "--json"],
            env=env, cwd=folder,
        )
        report = json.loads(output)
        for day in report["daily"]:
            for item in day["agents"]:
                model, = item["modelBreakdowns"]
                counts = [model[k] for k in FIELDS]
                assert sum(counts) == item["totalTokens"], (item["agent"], counts)
                assert model["cost"] > 0 and abs(model["cost"] - item["totalCost"]) < 1e-9
                yield [day["period"], label, item["agent"], model["modelName"], *counts, model["cost"]]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    binary = parser.parse_args().binary.resolve()
    data = [row for i, label in enumerate(("Laptop", "Workstation")) for row in rows(binary, i, label)]
    assert {row[2] for row in data} == {"claude", "codex", "gemini"}
    before, tag, rest = DASHBOARD.read_text().partition('<script type="application/json" id="sample-data">')
    assert tag and "</script>" in rest
    compact = ",\n".join(json.dumps(row, separators=(",", ":")) for row in data)
    assert "<" not in compact
    DASHBOARD.write_text(before + tag + "\n[\n" + compact + "\n]\n</script>" + rest.split("</script>", 1)[1])
    print(f"Embedded {len(data)} model days, {sum(sum(row[4:8]) for row in data):,} tokens")
