#!/usr/bin/env python3
"""Report, replacement and replay tests. No provider accounts or existing logs."""
import argparse
from contextlib import contextmanager
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import queue
import runpy
import subprocess
import tempfile

common = runpy.run_path(str(Path(__file__).with_name("agent-insights.py")))
stamp, Stream = common["stamp"], common["Stream"]


class Probe:
    def __init__(self, binary, root):
        self.binary, self.root = binary, root
        self.receipts = root / "harness" / "usage" / "openrouter"
        self.receipts.mkdir(parents=True)
        self.export = root / "private-export.csv"
        self.muse = root / "muse"
        self.hermes = root / "hermes"
        self.hermes.mkdir()
        zone = "Etc/GMT+6" if datetime.now(timezone.utc).hour in (0, 1, 23) else "UTC"
        self.env = dict(PATH=os.environ.get("PATH", ""), HOME=str(root), USERPROFILE=str(root),
                        MUSE_DATA_DIR=str(self.muse), HERMES_HOME=str(self.hermes),
                        COMMITS_HARNESS_DIR=str(root / "harness"), NO_COLOR="1", TZ=zone)
        for key in ("SYSTEMROOT", "WINDIR", "COMSPEC"):
            if key in os.environ:
                self.env[key] = os.environ[key]

    def report(self, *args, strict=False, expect_error=False):
        env = self.env | ({"TURBOTOKENS_REQUIRE_PRICING": "1"} if strict else {})
        p = subprocess.run([self.binary, *args, "--json", "--offline", "--timezone", self.env["TZ"]],
                           cwd=self.root, env=env, text=True, capture_output=True, timeout=20)
        if expect_error:
            assert p.returncode != 0 and not p.stdout.strip() and "TURBOTOKENS_REQUIRE_PRICING" in p.stderr, p
            return
        assert p.returncode == 0, p.stderr
        assert "private-" not in p.stdout
        return json.loads(p.stdout)

    @contextmanager
    def stream(self, agent, flags=("--insights",)):
        stream = Stream(self.binary, agent, self.env, self.root, flags)
        try:
            yield stream
        finally:
            stream.close()


def quiet(s):
    try:
        line = s.lines.get(timeout=0.34)
    except queue.Empty:
        return
    raise AssertionError(f"unexpected replay: {line}")


def verify(v, total, recent, rate):
    assert v["totalTokens"] == total, v
    assert v["insights"]["last60s"]["totalTokens"] == recent, v
    assert v["tokensPerMinute"] == rate, v


def routers(p):
    day = stamp()[:10]
    target = p.receipts / f"{day}.jsonl"
    row = dict(schema="commits.openrouter.v1", timestamp=stamp(2), source="codie", generation="a" * 64,
               requestedModel="lab/test", model="lab/test-served", inputTokens=50, cacheReadTokens=40,
               cacheCreationTokens=10, outputTokens=30, reasoningTokens=15, totalTokens=130, byok=True,
               costUsd=0.00036, latencyMs=800, firstTokenMs=120, finish="stop")
    target.write_text(json.dumps(row) + "\n")
    with p.stream("openrouter") as stream:
        verify(stream.next(), 130, 130, 0)
        (p.receipts / "2000-01-01.jsonl").write_bytes(target.read_bytes())
        quiet(stream)
        line = json.dumps(row | dict(generation="b" * 64, costUsd=0.0, firstTokenMs=None, finish="length"))
        with target.open("a") as f:
            f.write(line[:30])
        quiet(stream)
        with target.open("a") as f:
            f.write(line[30:] + "\n")
        v = stream.next()
        verify(v, 260, 260, 130)
        assert v["cost"] == 0.00036, v
        with target.open("a") as f:
            f.write(json.dumps(row | dict(generation="c" * 64, costUsd=None, latencyMs=1900, finish="error")) + "\n")
        verify(stream.next(), 390, 390, 260)
    daily = p.report("openrouter", "daily")
    assert daily["billing"] == dict(complete=False, zeroChargeRows=1, unpricedRows=1,
                                     recordedCostUsd=0.00036, byokRows=3), daily
    detail = daily["generations"]
    assert detail["count"] == 3 and detail["reasoningTokensWithinOutput"] == 45
    assert detail["latencyMs"]["p95"] == 1900 and detail["firstTokenMs"]["samples"] == 2
    assert detail["errors"] == detail["outputLimitReached"] == 1
    assert daily["totals"]["totalTokens"] == 390 and daily["totals"]["totalCost"] == 0.00036
    for cmd in (["openrouter", "daily"], ["daily"]):
        assert p.report(*cmd)["totals"]["totalTokens"] == 390
        p.report(*cmd, strict=True, expect_error=True)
        redacted = json.dumps(p.report(*cmd, "--no-cost", strict=True)).lower()
        assert "cost" not in redacted and "billing" not in redacted
    assert p.report("openrouter", "monthly", "--until", "20000101", strict=True)["generations"]["count"] == 0
    print("openrouter: replay suppressed, input split, charge completeness, latency and hard failure checked")


def bots(p):
    p.env["GROK_BOT_USAGE_CSV"] = str(p.export)
    header = "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost\n"
    row = f"{stamp(2)},grok-bot.cua,150,100,200,20,370,0.25\n"
    export = header + row + row.replace("grok-bot.cua", "grok-bot-ops")
    p.export.write_text(export)
    with p.stream("grokbot") as s:
        current = s.next()
        verify(current, 370, 370, 0)
        day = row.replace(row.partition(",")[0], current["date"])
        p.export.write_text(export + day)
        verify(s.next(), 740, 370, 0)
        p.export.write_text(header + day + row)
        quiet(s)
        p.export.write_text(export + row + day)
        verify(s.next(), 1110, 740, 370)
    daily = p.report("grokbot", "daily")
    assert daily["export"]["dayOnlyRecords"] == 1 and daily["billing"]["recordedCostUsd"] == 0.75
    assert p.report("daily")["totals"]["totalTokens"] == 390 + 1110
    print("grokbot: reordered exports, identical turns, date-only rows and combined totals checked")


def muse(p):
    from time import time_ns
    path = p.muse / "sessions" / "private-run" / "session.jsonl"
    path.parent.mkdir(parents=True)
    usage = dict(input_tokens=100, output_tokens=30, cache_write_tokens=10, cache_read_tokens=40,
                 cached_tokens=40, reasoning_tokens=15)
    row = dict(id="private-a", stream={"id": "private-run"}, sequence=1,
               recorded_at=time_ns() // 1000, payload_type="runtime.session",
               payload={"event": dict(kind="model_completed", usage=usage, model="muse-wonder-1.0")})
    path.write_text(json.dumps(row) + "\n")
    with p.stream("muse") as stream:
        verify(stream.next(), 140, 140, 0)
        second = json.dumps(row | {"id": "private-b", "sequence": 2})
        with path.open("a") as f:
            f.write(second[:45])
        quiet(stream)
        with path.open("a") as f:
            f.write(second[45:] + "\n")
        verify(stream.next(), 280, 280, 140)
        mirror = path.parent.parent / "copy" / "session.jsonl"
        mirror.parent.mkdir()
        mirror.write_bytes(path.read_bytes())
        quiet(stream)
        missing = row | {"id": "private-c", "sequence": 3}
        del missing["recorded_at"]
        with path.open("a") as f:
            f.write(json.dumps(missing) + "\n")
        verify(stream.next(), 420, 280, 140)
    assert p.report("muse", "daily")["totals"]["totalTokens"] == 420
    print("muse: partial writes, backups and file-dated records checked")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--turbotokens", type=Path, required=True)
    binary = str(parser.parse_args().turbotokens.resolve())
    with tempfile.TemporaryDirectory() as folder:
        probe = Probe(binary, Path(folder))
        routers(probe)
        bots(probe)
        muse(probe)
