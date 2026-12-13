#!/usr/bin/env python3
"""Offline smoke test of the real live counters. Only temporary synthetic data."""
import argparse
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time


def stamp(seconds=0):
    return (datetime.now(timezone.utc) - timedelta(seconds=seconds)).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def session(agent, stamp, i, out):
    if agent == "claude":
        return {"type": "assistant", "timestamp": stamp, "sessionId": "private-thread", "requestId": f"req-{i}",
                "message": {"id": f"msg-{i}", "role": "assistant", "model": "claude-opus-5-5",
                            "usage": {"input_tokens": 20, "output_tokens": out, "cache_read_input_tokens": 80}}}
    if agent == "codex":
        return {"type": "event_msg", "timestamp": stamp, "payload": {"type": "token_count", "info": {
            "model": "gpt-6.3-astra", "last_token_usage": {"input_tokens": 100, "cached_input_tokens": 80,
            "output_tokens": out, "reasoning_output_tokens": 3, "total_tokens": 100 + out}}}}
    return {"type": "PLANNER_RESPONSE", "step_index": i, "status": "DONE", "created_at": stamp,
            "model": "gemini-4-neon", "input_tokens": 20, "cache_read_tokens": 80, "output_tokens": out}


class Stream:
    def __init__(self, binary, agent, env, root, flags):
        self.proc = subprocess.Popen([binary, "stream", "--agent", agent, "--offline", "--timezone", env["TZ"],
                                      "--interval", "100", *flags], cwd=root, env=env,
                                     stdout=subprocess.PIPE, text=True)
        self.lines = queue.Queue()
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def next(self):
        line = self.lines.get(timeout=15)
        if line is None:
            raise RuntimeError(f"stream quit with status {self.proc.wait()}")
        if "private-" in line:
            raise AssertionError("private project or session in totals")
        return json.loads(line)

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(timeout=10)


def check(binary, agent, root):
    home = root / "home"
    env = {"PATH": os.environ.get("PATH", ""), "HOME": str(home), "USERPROFILE": str(home),
           "CLAUDE_CONFIG_DIR": str(home / ".claude"), "CODEX_HOME": str(home / ".codex"),
           "ANTIGRAVITY_DATA_DIR": str(home / "agy"), "TZ": "UTC", "NO_COLOR": "1",
           "XDG_CACHE_HOME": str(home / ".cache"), "XDG_CONFIG_HOME": str(home / ".config")}
    for k in ("SYSTEMROOT", "WINDIR", "COMSPEC"):
        if k in os.environ:
            env[k] = os.environ[k]
    relative = {"claude": ".claude/projects/private-project/private-thread.jsonl",
                "codex": ".codex/sessions/private-thread.jsonl",
                "antigravity": "agy/brain/private-thread/.system_generated/logs/transcript.jsonl"}[agent]
    path = home / relative
    path.parent.mkdir(parents=True)
    # The date boundary is tested separately. Keep this probe in one local day.
    hour = datetime.now(timezone.utc).hour
    zone = "Etc/GMT+6" if hour in (0, 1, 23) else "UTC"
    current = stamp()
    old = session(agent, stamp(4000), 1, 40)
    with path.open("w") as f:
        f.write(json.dumps(old) + "\n")
    env["TZ"] = zone
    def start(*flags):
        return Stream(binary, agent, env, root, flags)
    stream = start("--insights")
    try:
        first = stream.next()
        assert first["totalTokens"] == 140 and first["tokensPerMinute"] == 0, first
        assert not first["insights"]["activeWithin90s"], first
        assert first["insights"]["last60s"]["totalTokens"] == 0, first
        line = json.dumps(session(agent, current, 2, 20)) + "\n"
        with path.open("a") as f:
            f.write(line[:25])
            f.flush()
            time.sleep(0.15)
            start_time = time.monotonic()
            f.write(line[25:])
        fresh = stream.next()
        elapsed = time.monotonic() - start_time
        assert fresh["totalTokens"] == 260 and fresh["tokensPerMinute"] == 120, fresh
        d = fresh["insights"]
        assert d["activeWithin90s"] and d["tokensByMinute"] == [0, 0, 0, 0, 120], d
        assert d["tokensPerSecond60s"] == 2 and d["cacheReadShareToday"] == 0.8, d
        assert d["last60s"]["outputTokens"] == 20 and d["modelsToday"][0]["totalTokens"] == 260, d
        with path.open("a") as f:
            f.write(json.dumps(session(agent, stamp(3700), 3, 30)) + "\n")
        late = stream.next()
        assert late["totalTokens"] == 390 and late["tokensPerMinute"] == 120, late
        assert late["insights"]["last300s"]["totalTokens"] == 120, late
    finally:
        stream.close()
    for flags in [("--insights", "--no-cost"), ("--totals",)]:
        stream = start(*flags)
        try:
            replay = stream.next()
            assert replay["totalTokens"] == 390 and replay["tokensPerMinute"] == 0, replay
            if "--insights" in flags:
                assert "cost" not in json.dumps(replay).lower(), replay
                assert replay["insights"]["last60s"]["totalTokens"] == 120, replay
            else:
                assert "insights" not in replay, replay
        finally:
            stream.close()
    report = json.loads(subprocess.check_output([binary, agent, "daily", "--offline", "--timezone", zone,
                                                 "--json"], cwd=root, env=env, timeout=20))
    assert report["totals"]["totalTokens"] == 390, report
    print(f"{agent}: daily=390, recent=120, append={elapsed * 1000:.0f}ms")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--turbotokens", type=Path, required=True)
    args = parser.parse_args()
    for name in ("claude", "codex", "antigravity"):
        with tempfile.TemporaryDirectory() as folder:
            check(str(args.turbotokens.resolve()), name, Path(folder))
