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
        report = json.loads(p.stdout)
        if args == ("hermes", "session"):
            # A session report names the requested grouping key. It must be
            # absent from every other field and from the aggregate reports.
            assert [row["sessionId"] for row in report["sessions"]] == ["private-s"]
            redacted = [{k: v for k, v in row.items() if k != "sessionId"} for row in report["sessions"]]
            assert "private-" not in json.dumps(report | {"sessions": redacted})
        else:
            assert "private-" not in p.stdout
        return report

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
               role="reviewer", requestedModel="lab/test", model="lab/test-served", inputTokens=50, cacheReadTokens=40,
               cacheCreationTokens=10, outputTokens=30, reasoningTokens=15, totalTokens=130, byok=True,
               costUsd=0.00036, latencyMs=800, firstTokenMs=120, finish="stop")
    target.write_text(json.dumps(row) + "\n")
    with p.stream("openrouter") as stream:
        verify(stream.next(), 130, 130, 0)
        (p.receipts / "2000-01-01.jsonl").write_bytes(target.read_bytes())
        quiet(stream)
        line = json.dumps(row | dict(generation="b" * 64, role="builder", costUsd=0.0, firstTokenMs=None, finish="length"))
        with target.open("a") as f:
            f.write(line[:30])
        quiet(stream)
        with target.open("a") as f:
            f.write(line[30:] + "\n")
        v = stream.next()
        verify(v, 260, 260, 130)
        assert v["cost"] == 0.00036, v
        assert v["zeroChargeTokens"] == v["zeroCostTokens"] == 130 and "unpricedRows" not in v, v
        with target.open("a") as f:
            f.write(json.dumps(row | dict(generation="c" * 64, costUsd=None, latencyMs=1900, finish="error")) + "\n")
        v = stream.next()
        verify(v, 390, 390, 260)
        info = v["insights"]
        for part in [v, info["last60s"], info["last300s"], *info["modelsToday"]]:
            assert (part["zeroCostTokens"], part["zeroChargeTokens"], part["unpricedRows"]) == (260, 130, 1), part
    daily = p.report("openrouter", "daily")
    assert daily["billing"] == dict(complete=False, zeroChargeRows=1, unpricedRows=1,
                                     recordedCostUsd=0.00036, byokRows=3), daily
    detail = daily["generations"]
    by_role = {r["role"]: r for r in detail["byRoleAndModel"]}
    review, build = by_role["reviewer"], by_role["builder"]
    assert review["model"] == "lab/test-served" and review["requestedModels"] == ["lab/test"]
    assert (review["totalTokens"], review["count"], review["errors"]) == (260, 2, 1)
    assert review["billing"]["meanCostUsd"] is None and review["billing"]["unpricedRows"] == 1
    assert review["latencyMs"]["p95"] == 1900 and review["firstTokenMs"]["p50"] == 120
    assert build["billing"]["meanCostUsd"] == 0 and build["firstTokenMs"]["samples"] == 0
    assert build["outputTokensPerRequestSecond"] == 37.5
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
    # A failed generation can carry no tokens and still lack a final charge.
    failed = row | dict(generation="d" * 64, model="lab/empty", finish="error", costUsd=None,
                        inputTokens=0, cacheReadTokens=0, cacheCreationTokens=0, outputTokens=0,
                        reasoningTokens=0, totalTokens=0, firstTokenMs=None)
    prefix = target.read_text()
    target.write_text(prefix + json.dumps(failed) + "\n")
    with p.stream("openrouter", ("--totals",)) as stream:
        first = stream.next()
        assert first["unpricedRows"] == 2 and first["totalTokens"] == 390
        # Correcting null to zero changes billing, never the arrival rate.
        tmp = target.with_suffix(".tmp")
        tmp.write_text(prefix + json.dumps(failed | dict(costUsd=0)) + "\n")
        tmp.replace(target)
        fixed = stream.next()
        assert fixed["unpricedRows"] == 1 and fixed["zeroChargeTokens"] == 130
        assert fixed["tokensPerMinute"] == 0 and fixed["cost"] == first["cost"]
    with p.stream("openrouter", ("--insights", "--no-cost")) as stream:
        redacted = json.dumps(stream.next()).lower()
        assert all(key not in redacted for key in ("cost", "unpriced", "charge", "lab/empty")), redacted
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
        p.export.write_text(export + row.replace(",20,370,", ",18,368,") + day)
        verify(s.next(), 1108, 738, 368)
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
    with p.stream("muse") as stream:
        verify(stream.next(), 420, 280, 0)
        t = time_ns() // 1000
        reminder = dict(usage_id="side", usage_family="provider",
                        owner=dict(owner_id="private-child", owner_type="reminder_child", session_id="parent-run"),
                        quantity=dict(reported=True, input_tokens=100, cached_tokens=40, output_tokens=30))
        parent = row | dict(id="r", recorded_at=t, payload={"event": dict(kind="goal_usage_attribution", record=reminder)})
        with path.open("a") as f:
            f.write(json.dumps(parent) + "\n")
        verify(stream.next(), 550, 410, 130)
        child = path.parent / "subagent" / "private-child" / "session.jsonl"
        child.parent.mkdir(parents=True)
        actual = row | dict(id="child-r", recorded_at=t, stream={"id": "private-child"},
                            payload={"event": dict(kind="model_completed", model="muse-spark-1.3",
                                                   usage=usage | {"cache_write_tokens": 0})})
        child.write_text(json.dumps(actual) + "\n")
        verify(stream.next(), 550, 410, 130)
    print("muse: partial writes, mirrored logs, file dates and reminder replacement checked")


def hermes(p):
    import sqlite3
    import time
    from contextlib import closing
    with closing(sqlite3.connect(p.hermes / "state.db")) as conn:
        conn.executescript("""
            PRAGMA journal_mode=WAL;
            CREATE TABLE sessions (id TEXT PRIMARY KEY,model TEXT,billing_provider TEXT,started_at REAL,
                message_count INTEGER,input_tokens INTEGER,output_tokens INTEGER,cache_read_tokens INTEGER,
                cache_write_tokens INTEGER,reasoning_tokens INTEGER,estimated_cost_usd REAL,actual_cost_usd REAL);
            CREATE TABLE session_model_usage (session_id TEXT,model TEXT,billing_provider TEXT,
                input_tokens INTEGER,output_tokens INTEGER,cache_read_tokens INTEGER,cache_write_tokens INTEGER,
                reasoning_tokens INTEGER,estimated_cost_usd REAL,actual_cost_usd REAL,last_seen REAL,cost_status TEXT);
        """)
        now = time.time() - 3
        conn.execute("INSERT INTO sessions VALUES ('private-s','lab/a','openrouter',?,2,100,30,20,10,15,0.30,NULL)", (now,))
        conn.execute("INSERT INTO session_model_usage VALUES ('private-s','lab/b','openrouter',50,20,10,5,10,0.2,0,?,'estimated')", (now,))
        conn.commit()
        v = p.report("hermes", "daily")
        assert v["totals"]["totalTokens"] == 160 and abs(v["totals"]["totalCost"] - .3) < 1e-9, v
        assert sorted(v["daily"][0]["modelsUsed"]) == ["lab/a", "lab/b"]
        assert v["daily"][0]["messageCount"] == 2, v
        with p.stream("hermes") as stream:
            verify(stream.next(), 160, 0, 0)
            # Attribute the remaining 75 tokens to a third model. No consumption.
            conn.execute("INSERT INTO session_model_usage VALUES ('private-s','lab/c','openrouter',50,10,10,5,5,.1,0,?,'estimated')", (now,))
            conn.commit()
            verify(stream.next(), 160, 0, 0)
            # Seventeen more tokens in both views of the session. Count exactly once.
            conn.execute("UPDATE sessions SET output_tokens=47, reasoning_tokens=22, estimated_cost_usd=.33")
            conn.execute("UPDATE session_model_usage SET output_tokens=37,reasoning_tokens=17,estimated_cost_usd=.23,last_seen=? WHERE model='lab/b'", (time.time(),))
            conn.commit()
            updated = stream.next()
            verify(updated, 177, 17, 17)
            assert abs(updated["cost"] - .33) < 1e-9, updated
            conn.execute("UPDATE sessions SET output_tokens=33, estimated_cost_usd=.31")
            conn.execute("UPDATE session_model_usage SET output_tokens=23,estimated_cost_usd=.21,last_seen=? WHERE model='lab/b'", (time.time(),))
            conn.commit()
            verify(stream.next(), 163, 3, 3)
            # The same growth is later reclassified as a cache hit. No new activity.
            conn.execute("UPDATE sessions SET output_tokens=30, cache_read_tokens=23")
            conn.execute("UPDATE session_model_usage SET output_tokens=20,cache_read_tokens=13 WHERE model='lab/b'")
            conn.commit()
            moved = stream.next()
            verify(moved, 163, 3, 3)
            assert moved["insights"]["last60s"]["cacheReadTokens"] == 3, moved
            conn.execute("UPDATE sessions SET estimated_cost_usd=.32")
            conn.execute("UPDATE session_model_usage SET estimated_cost_usd=.22 WHERE model='lab/b'")
            conn.commit()
            priced = stream.next()
            # On a slow machine an unchanged reading can repeat before the
            # new price is read. Skip those, then hold it to the exact cost.
            for _ in range(5):
                if abs(priced["cost"] - .32) < 1e-9:
                    break
                verify(priced, 163, 3, 3)
                priced = stream.next()
            verify(priced, 163, 3, 3)
            assert abs(priced["insights"]["last60s"]["cost"] - .02) < 1e-8, priced
            conn.execute("UPDATE sessions SET cache_read_tokens=20,estimated_cost_usd=.30")
            conn.execute("UPDATE session_model_usage SET cache_read_tokens=10,estimated_cost_usd=.2 WHERE model='lab/b'")
            conn.commit()
            fixed = stream.next()
            verify(fixed, 160, 0, 0)
            assert not fixed["insights"]["activeWithin90s"], fixed
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            quiet(stream)
        for period in ("daily", "weekly", "monthly", "session"):
            assert p.report("hermes", period)["totals"]["totalTokens"] == 160
        with p.stream("hermes") as stream:
            verify(stream.next(), 160, 0, 0)
    print("hermes: session residual, model reallocation, reasoning, WAL updates and restart checked")


def t3code(p):
    import sqlite3
    from contextlib import closing
    session = common["session"]
    claude_id = "00000001-0001-4000-9000-000000000001"
    codex_id = "00000002-0002-4000-9000-000000000002"
    weak_id = "00000003-0003-4000-9000-000000000003"
    claude = p.root / ".claude" / "projects" / "private-project" / f"{claude_id}.jsonl"
    codex = p.root / ".codex" / "sessions" / "2026" / "12" / "01" / f"rollout-2026-12-01T00-00-00-{codex_id}.jsonl"
    db = p.root / ".t3" / "userdata" / "statev2.sqlite"
    for file in (claude, codex, db):
        file.parent.mkdir(parents=True, exist_ok=True)
    claude.write_text(json.dumps(session("claude", stamp(3), 1, 20)) + "\n")
    codex.write_text(json.dumps(session("codex", stamp(5), 2, 30)) + "\n")
    unlinked = claude.with_name(f"{weak_id}.jsonl")
    unlinked.write_text(json.dumps(session("claude", stamp(6), 3, 700)) + "\n")
    stray = claude.parent / claude_id / "unrelated.jsonl"
    stray.parent.mkdir()
    stray.write_text(json.dumps(session("claude", stamp(9), 7, 999)) + "\n")
    copy = codex.with_name(f"copy-{codex_id}.jsonl")
    copy.write_text(json.dumps(session("codex", stamp(8), 4, 800)) + "\n")
    before = p.report("daily")["totals"]["totalTokens"]
    with closing(sqlite3.connect(db)) as conn:
        conn.executescript("""
            PRAGMA journal_mode=WAL;
            CREATE TABLE orchestration_v2_projection_provider_threads (driver TEXT,payload_json TEXT);
            INSERT INTO orchestration_v2_projection_provider_threads VALUES ('codex','malformed');
        """)

        def link(driver, native, strength="strong"):
            payload = dict(driver=driver, cwd="private-location", nativeThreadRef=dict(
                driver=driver, nativeId=native, strength=strength))
            conn.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES (?,?)", (driver, json.dumps(payload)))
            conn.commit()

        link("claudeAgent", claude_id)
        link("codex", codex_id)
        link("codex", codex_id)
        link("claudeAgent", weak_id, "weak")
        assert p.report("daily")["totals"]["totalTokens"] == before
        for period in ("daily", "weekly", "monthly"):
            result = p.report("t3code", period)
            assert result["scope"] == "T3-linked sessions", result
            assert result["totals"]["totalTokens"] == 250, result
            assert result["providers"]["claude"]["totalTokens"] == 120
            assert result["providers"]["codex"]["totalTokens"] == 130
            assert result["coverage"] == dict(claudeLinks=1, codexLinks=1, localSessionsWithUsage=2)
            assert all(key not in json.dumps(result) for key in (claude_id, codex_id, weak_id))
        with p.stream("t3code") as stream:
            verify(stream.next(), 250, 250, 0)
            link("codex", codex_id)
            quiet(stream)
            with codex.open("a") as f:
                f.write(json.dumps(session("codex", stamp(2), 5, 40)) + "\n")
            verify(stream.next(), 390, 390, 140)
            with claude.open("a") as f:
                f.write(json.dumps(session("claude", stamp(1), 6, 50)) + "\n")
            verify(stream.next(), 540, 540, 290)
            conn.execute("DELETE FROM orchestration_v2_projection_provider_threads WHERE driver='codex'")
            conn.commit()
            verify(stream.next(), 270, 270, 150)
        with p.stream("t3code", ()) as stream:
            assert stream.next()["type"] == "snapshot"
            for _ in range(2):
                turn = stream.next()
                assert claude_id not in json.dumps(turn) and turn["project"] == "claude", turn
        assert p.report("daily")["totals"]["totalTokens"] == before + 290
        alias = codex.with_name(f"{codex_id}.jsonl")
        alias.write_text(json.dumps(session("codex", stamp(12), 8, 35)) + "\n")
        link("codex", codex_id)
        linked = p.report("t3code", "daily")
        assert linked["coverage"]["localSessionsWithUsage"] == 2, linked
        assert linked["totals"]["totalTokens"] == 675, linked
        # Only the fork is linked. Parent contents anchor replay, but the
        # parent balance does not become an extra T3 charge. Different ISO
        # spellings of the child's final usage also denote the same turn.
        parent_id = "00000004-0004-4000-9000-000000000004"
        child_id = "00000005-0005-4000-9000-000000000005"
        parent = codex.with_name(f"{parent_id}.jsonl")
        child = codex.with_name(f"{child_id}.jsonl")
        fork = stamp(30)
        def metadata(uid, when, **other):
            return dict(type="session_meta", timestamp=when, payload=dict(id=uid, **other))
        parent.write_text("".join(json.dumps(row) + "\n" for row in (
            metadata(parent_id, stamp(50)), session("codex", stamp(40), 1, 100))))
        now = stamp(15).split(".")[0]
        last = session("codex", now + "Z", 3, 40)
        child.write_text("".join(json.dumps(row) + "\n" for row in (
            metadata(child_id, fork, forked_from_id=parent_id), session("codex", fork, 2, 100),
            last, last | {"timestamp": now + ".000Z"}, last | {"timestamp": now + "+00:00"})))
        conn.execute("DELETE FROM orchestration_v2_projection_provider_threads")
        link("codex", child_id)
        child_only = p.report("t3code", "daily")
        assert child_only["totals"]["totalTokens"] == 140, child_only
        assert "messageCount" not in child_only["daily"][0], child_only
        with p.stream("t3code") as stream:
            verify(stream.next(), 140, 140, 0)
            link("codex", parent_id)
            assert stream.next()["totalTokens"] == 340
        link("claudeAgent", claude_id)
        with claude.open("a") as f:
            unsafe = session("claude", stamp(), 11, 25)
            unsafe["message"]["model"] = "/private-username/path/model"
            f.write(json.dumps(unsafe) + "\n")
        assert p.report("t3code", "daily")["totals"]["totalTokens"] == 735
        with p.stream("t3code") as stream:
            assert stream.next()["insights"]["unattributedModelTokensToday"] == 125
    print("t3code: exact strong links, import scope, opt-in privacy, native replay and no combined double count checked")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--turbotokens", type=Path, required=True)
    binary = str(parser.parse_args().turbotokens.resolve())
    with tempfile.TemporaryDirectory() as folder:
        probe = Probe(binary, Path(folder))
        routers(probe)
        bots(probe)
        muse(probe)
        hermes(probe)
        t3code(probe)
