#!/usr/bin/env python3
"""Compare Codex counter histories against a released binary and a turn ledger.

Run with two binaries built with the same pricing. Each history has its own
session and UTC day, so a surplus cannot cancel a loss in another history.
"""
import argparse
from collections import Counter
from datetime import date, timedelta
from itertools import product
import json
import os
from pathlib import Path
import subprocess
import tempfile


def histories():
    # Each new turn can supply both counters, only its delta, or only the
    # cumulative value. The ledger counts logical turns, never replay records.
    for first, second, last in product("BLT", repeat=3):
        shapes = first + second + last
        a = (0, first, 100, 100)
        b = (1, second, 200, 300)
        c = (2, last, 300, 600)
        yield "advance", shapes, 600, [a, b, c]
        yield "equal", shapes, 300, [a, (1, second, 100, 200), (2, last, 100, 300)]
        yield "idle", shapes, 600, [a, b, (2, "T", 0, 300), (3, last, 300, 600)]
        yield "delayed", shapes, 600, [a, b, (0, "L", 100, 100), c]
        yield "retimed", shapes, 600, [a, b, (0, "L", 100, 100), c]
        # New model and fresh counter. Both pairs of turns use 300 tokens,
        # even if the counter repeats.
        yield "reset", shapes, 600, [a, b, (2, "B", 100, 100), (3, last, 200, 300)]


def session(day, kind, records):
    opening = f"{day}T08:00:00.000Z"
    yield dict(type="session_meta", timestamp=opening, payload=dict(id=day, timestamp=opening))
    yield dict(type="turn_context", payload=dict(model="gpt-5"))
    for index, (second, shape, delta, total) in enumerate(records):
        if kind == "reset" and index == 2:
            yield dict(type="turn_context", payload=dict(model="gpt-5.1"))
        stamp = f"{day}T08:00:{second:02}.000Z"
        if kind == "retimed" and index == 2:
            stamp = stamp.replace(".000Z", "Z")
        info = {}
        if shape in "BL":
            info["last_token_usage"] = dict(input_tokens=delta)
        if shape in "BT":
            info["total_token_usage"] = dict(input_tokens=total)
        yield dict(type="event_msg", timestamp=stamp, payload=dict(type="token_count", info=info))


def compare(home, baseline, candidate):
    sessions = home / "codex/sessions"
    sessions.mkdir(parents=True)
    (home / "claude/projects").mkdir(parents=True)
    expected = {}
    for index, (kind, shapes, tokens, records) in enumerate(histories()):
        day = (date(2026, 12, 25) - timedelta(days=index)).isoformat()
        expected[day] = (kind, shapes, tokens)
        rows = session(day, kind, records)
        (sessions / f"{day}.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rows))

    def report(binary, mode):
        env = dict(HOME=str(home), USERPROFILE=str(home), PATH=os.environ["PATH"],
                   CODEX_HOME=str(home / "codex"), CLAUDE_CONFIG_DIR=str(home / "claude"),
                   TURBOTOKENS_CACHE_DIR=str(home / "cache"), TURBOTOKENS_CACHE=mode, TZ="UTC")
        return subprocess.check_output([binary, "daily", "--by-agent", "--json", "--offline",
                                        "--timezone", "UTC"], env=env, cwd=home, timeout=90)

    def days(data):
        rows = json.loads(data)["daily"]
        by_day = {row["period"]: row for row in rows}
        if len(rows) != len(by_day) or by_day.keys() != expected.keys():
            raise SystemExit("Expected one daily row per counter history")
        return by_day

    reference = report(baseline, "off")
    old = days(reference)
    changed = False
    for label, mode in [("cold", "on"), ("warm", "on"), ("uncached", "off")]:
        actual = report(candidate, mode)
        new = days(actual)
        counts = Counter()
        for day, (kind, shapes, target) in expected.items():
            before, after = (rows[day]["totalTokens"] for rows in (old, new))
            if old[day] != new[day] or (before != target and label == "cold"):
                print(day, kind, shapes, "expected", target, "baseline", before, "candidate", after)
            counts["old"] += before == target
            counts["new"] += after == target
            counts["worse"] += abs(after - target) > abs(before - target)
        print(f"{label}: {len(expected)} histories, baseline correct {counts['old']}, "
              f"candidate correct {counts['new']}, worse {counts['worse']}, "
              f"identical JSON {actual == reference}")
        changed |= actual != reference
    if changed:
        raise SystemExit("Counter report changed. Review every difference.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="tt-counters-") as temp:
        compare(Path(temp), args.baseline.resolve(), args.candidate.resolve())
