#!/usr/bin/env python3
"""Compare a candidate with a full-read reference and its on-disk cache.
Use builds with the same pricing snapshot. All histories are disposable.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def timestamp(second):
    return f"2026-12-11T12:00:{second:02d}.000Z"


def line(**fields):
    return json.dumps(fields, separators=(",", ":")) + "\n"


def header(name, parent=None):
    return line(type="session_meta", timestamp=timestamp(5 if parent else 0),
                payload=dict(id=name, timestamp=timestamp(5 if parent else 0),
                             forked_from_id=parent))


def count(second, total, last=None):
    info = {"total_token_usage": {"input_tokens": total}}
    if last is not None:
        info["last_token_usage"] = {"input_tokens": last}
    return line(type="event_msg", timestamp=timestamp(second),
                payload=dict(type="token_count", info=info))


def claude(index, tokens):
    return line(timestamp=timestamp(index), sessionId="sample", requestId=str(index),
                version="2.1.0", message=dict(id=str(index), model="claude-sonnet-4",
                                            usage=dict(input_tokens=tokens, output_tokens=2)))


def change(path, content, replace=False):
    # Restore the original mtime to challenge mtime-only keys.
    before = path.stat()
    dest = path.with_suffix(".tmp") if replace else path
    dest.write_text(content)
    os.utime(dest, ns=(before.st_atime_ns, before.st_mtime_ns))
    if replace:
        dest.replace(path)


def append(path, text):
    with path.open("a") as out:
        out.write(text)


def scenarios(root):
    sessions = root / "codex" / "sessions"
    sessions.mkdir(parents=True)
    a = root / "claude" / "projects" / "example" / "sample.jsonl"
    a.parent.mkdir(parents=True)
    a.write_text(claude(1, 40))
    b = sessions / "parent.jsonl"
    ctx = header("parent") + line(type="turn_context", payload=dict(model="gpt-5"))
    first = ctx + count(1, 100, 100)
    b.write_text(first)
    child = sessions / "child.jsonl"
    child.write_text(header("child", "parent") + count(6, 100, 100) + count(8, 109, 9))
    yield "baseline cache"
    append(a, claude(2, 50))
    append(b, count(2, 135, 35))
    yield "append"
    append(a, claude(3, 60).rstrip())
    append(b, count(3, 155)[:50])
    yield "unterminated and split tails"
    append(a, "\n")
    append(b, count(3, 155)[50:])
    yield "finish tails"
    copy = sessions / "copy.jsonl"
    shutil.copyfile(b, copy)
    yield "exact copy"
    copy.write_text(header("parent") + count(2, 135, 35) + count(3, 155))
    yield "partial copy"
    fragment = sessions / "anonymous.jsonl"
    fragment.write_text(count(3, 155))
    yield "anonymous copy"
    copy.unlink()
    fragment.unlink()
    yield "remove copies"
    change(a, claude(1, 41) + claude(2, 50) + claude(3, 60))
    change(b, b.read_text().replace("100", "101"))
    yield "same-size edit and changed parent"
    change(a, claude(1, 42) + claude(2, 50) + claude(3, 60), True)
    change(b, b.read_text().replace("101", "102"), True)
    yield "same-size replacement"
    a.write_text(claude(1, 43))
    b.write_text(first)
    yield "truncate"
    pad = line(text="x" * 160000)
    a.write_text(pad + claude(1, 44) + pad)
    b.write_text(ctx + pad + count(1, 100, 100) + pad)
    yield "rewrite and grow"
    for path, old, new in [(a, b"44", b"45"), (b, b"100", b"103")]:
        pos = path.read_bytes().index(old, 160000)
        with path.open("r+b") as out:
            out.seek(pos)
            out.write(new)
        append(path, "{}\n")
    yield "middle edit plus append"
    a.rename(a.with_name("moved.jsonl"))
    b.rename(b.with_name("renamed.jsonl"))
    yield "rename"
    for path in (root / "cache").rglob("*.bin"):
        path.write_bytes(b"corrupt")
    yield "corrupt cache"
    child.write_text(header("orphan", "missing") + count(6, 40) + count(7, 70) + count(9, 99))
    yield "missing parent burst"
    (sessions / "headless.jsonl").write_text(
        line(timestamp=timestamp(10), usage=dict(input_tokens=27), model="gpt-5"))
    yield "headless"
    (sessions.parent / "config.toml").write_text('service_tier = "fast"\n')
    yield "changed home tier"
    append(child, line(timestamp=timestamp(11), type="event_msg", payload=dict(
        type="thread_settings_applied", thread_settings=dict(service_tier="standard"))))
    append(child, count(12, 119, 20))
    yield "changed recorded tier"


def compare(root, baseline, candidate):
    env = dict(PATH=os.environ["PATH"], HOME=str(root), USERPROFILE=str(root),
               CODEX_HOME=str(root / "codex"), CLAUDE_CONFIG_DIR=str(root / "claude"),
               TURBOTOKENS_CACHE_DIR=str(root / "cache"), TZ="UTC")
    args = ["--offline", "--json", "--timezone", "UTC",
            "--since", "20261210", "--until", "20261212"]

    def report(binary, command, mode):
        return subprocess.check_output([binary, *command, *args], cwd=root,
                                       env=dict(env, TURBOTOKENS_CACHE=mode))

    comparisons = 0
    for step, name in enumerate(scenarios(root)):
        for command in [["models"], ["session", "--no-cost"]]:
            expected = report(baseline, command, "off")
            if step == 0:
                assert report(baseline, command, "on") == expected
            for attempt, mode in enumerate(["on", "on", "off"]):
                actual = report(candidate, command, mode)
                if actual != expected:
                    raise SystemExit(f"JSON mismatch: {name}, {command}, {mode}, run {attempt}")
                comparisons += 1
            if command == ["models"]:
                data = json.loads(expected)
                tokens = data["totals"]["totalTokens"]
                if step == 0:
                    sources = {a["agent"] for row in data["models"] for a in row["agents"]}
                    assert sources == {"claude", "codex"}, sources
                assert tokens > 0
        print(f"{name}: {tokens:,} tokens")
    print(f"{comparisons} byte-identical candidate reports")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="tt-scan-") as folder:
        compare(Path(folder), args.baseline.resolve(), args.candidate.resolve())
