#!/usr/bin/env python3
"""Gate first-run RSS and exact report parity against a v1.6.0 release build.

Use two native binaries built with the same pricing snapshot. Requires wait4
(macOS or Linux). The disposable tree includes forks, overlapping exports,
idle checkpoints and the two Claude row shapes.
"""
import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

from scan_cases import cases, check_case


def line(**fields):
    return json.dumps(fields, separators=(",", ":")).encode() + b"\n"


def clock(ms):
    return f"2026-12-11T12:{ms // 60000:02}:{ms // 1000 % 60:02}.{ms % 1000:03}Z"


def header(name, ms, parent=None):
    return line(type="session_meta", timestamp=clock(ms), payload=dict(
        id=name, timestamp=clock(ms), forked_from_id=parent))


def generate(root, families, turns, repeats, padding):
    sessions = root / "codex/sessions"
    sessions.mkdir(parents=True)
    context = line(type="turn_context", payload=dict(model="gpt-5"))
    message = line(type="response_item", payload=dict(text="z" * padding))
    for family in range(families):
        name = f"p{family}"
        start = family * (turns + 4)
        split = turns * 3 // 4
        with ((sessions / f"{name}.jsonl").open("wb") as original,
              (sessions / f"fork{family}.jsonl").open("wb") as fork,
              (sessions / f"copy{family}.jsonl").open("wb") as copy):
            original.write(header(name, start) + context)
            fork.write(header(f"child{family}", start + split, name) + context)
            copy.write(header(name, start))
            for i in range(1, turns + 1):
                event = line(type="event_msg", timestamp=clock(start + i), payload=dict(
                    type="token_count", info=dict(
                        last_token_usage=dict(input_tokens=99, output_tokens=1),
                        total_token_usage=dict(input_tokens=99*i, output_tokens=i))))
                record = message + event * (repeats + 1)
                original.write(record)
                if i <= split:
                    fork.write(record)
                if i >= turns // 2:
                    copy.write(record)
            fork.write(line(type="event_msg", timestamp=clock(start + turns + 1),
                            payload=dict(type="token_count", info=dict(
                                last_token_usage=dict(input_tokens=37, output_tokens=2)))))
    project = root / "claude/projects/synthetic"
    project.mkdir(parents=True)
    for file in range(4):
        with (project / f"{file}.jsonl").open("wb") as data:
            for i in range(turns):
                key = f"{file}-{i}"
                entry = dict(timestamp=clock(i), sessionId=str(file), requestId=key,
                             message=dict(id=key, model="claude-sonnet-4",
                                          usage=dict(input_tokens=10, output_tokens=1)))
                data.write(message)
                data.write(line(data=dict(message=entry)) if i % 5 == 0 else line(**entry))
    files = list(root.rglob("*.jsonl"))
    print(f"{len(files)} logs, {sum(p.stat().st_size for p in files):,} bytes", flush=True)
    return sessions


def run(binary, command, root, cache, settings=None):
    env = dict(PATH=os.environ["PATH"], HOME=str(root), USERPROFILE=str(root), TZ="UTC",
               CODEX_HOME=str(root / "codex"), CLAUDE_CONFIG_DIR=str(root / "claude"),
               TURBOTOKENS_CACHE_DIR=str(cache))
    args = [binary, *command, "--offline", "--json", "--timezone", "UTC"]
    if settings is None:
        args.extend(["--since", "20261125", "--until", "20261220"])
    else:
        env.update(settings)
    with tempfile.TemporaryFile() as output:
        start = time.monotonic()
        with subprocess.Popen(args, cwd=root, env=env, stdout=output) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
            elapsed = time.monotonic() - start
            if child.returncode:
                raise subprocess.CalledProcessError(child.returncode, args)
        output.seek(0)
        rss = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
        return output.read(), (rss, usage.ru_utime + usage.ru_stime, elapsed)


def entries(cache):
    result = {}
    for path in (cache / "parse-v1").rglob("*.bin"):
        stat = path.stat()
        result[path] = (stat.st_size, stat.st_mtime_ns, stat.st_ino)
    return result


def check(root, args):
    sessions = generate(root, args.families, args.turns, args.repeats, args.padding)
    tests = [("cold models", ["models"]), ("session after models", ["session", "--no-cost"]),
             ("warm models", ["models"]), ("warm session", ["session", "--no-cost"]),
             ("cold session", ["session", "--no-cost"])]
    binaries = [args.baseline.resolve(), args.candidate.resolve()]
    samples = {name: [[], []] for name, _ in tests}
    expected = {}
    failures = []
    comparisons = 0
    for sample in range(args.samples):
        for index in [sample % 2, 1 - sample % 2]:
            cache = root / f"cache-{sample}-{index}"
            for name, command in tests:
                target = cache if name != "cold session" else root / f"session-{sample}-{index}"
                output, measures = run(binaries[index], command, root, target)
                if expected.setdefault(command[0], output) != output:
                    raise SystemExit(f"JSON mismatch: {name} sample {sample + 1}, binary {index}")
                if command == ["models"]:
                    data = json.loads(output)
                    agents = {a["agent"] for m in data["models"] for a in m["agents"]}
                    tokens = data["totals"]["totalTokens"]
                    if agents != {"codex", "claude"} or tokens <= 0:
                        raise SystemExit("synthetic sources missing")
                    if sample == 0 and not index and name == "cold models":
                        print(f"1.6.0 models: {tokens:,} tokens", flush=True)
                comparisons += index
                samples[name][index].append(measures)
                if index and name == "cold models":
                    before = entries(cache)
                    size = sum(v[0] for v in before.values())
                    reports = sum(p.stat().st_size for p in (cache / "report-v2").rglob("*.bin"))
                    print(f"candidate parse cache: {len(before)} files, {size:,} bytes"
                          f" plus {reports:,} report bytes", flush=True)
                    if len(before) != 3 * args.families + 4:
                        failures.append("expected one parse entry for each source")
                if index and name == "session after models" and entries(cache) != before:
                    failures.append("session created or rewrote parse entries after models")
    print("median                            v1.6.0 -> candidate (MiB RSS, CPU s, wall s)")
    for name, _ in tests:
        rows = [tuple(statistics.median(col) for col in zip(*runs))
                for runs in samples[name]]
        print(f"{name:22}", " -> ".join(f"{rss/2**20:8.2f} {cpu:7.3f} {wall:7.3f}"
                                        for rss, cpu, wall in rows))
        if not name.startswith("warm") and rows[1][0] >= rows[0][0]:
            failures.append(f"{name}: peak RSS must stay below v1.6.0")
    # Move the logs only after all samples have used the same source tree.
    sessions.rename(sessions.with_name("archived_sessions"))
    cache = root / f"cache-{args.samples-1}-1"
    for command in (["models"], ["session", "--no-cost"]):
        old = run(binaries[0], command, root, root / "archive-ref")[0]
        new = run(binaries[1], command, root, cache)[0]
        if old != new:
            raise SystemExit(f"JSON mismatch after archive: {command}")
        comparisons += 1
    after = entries(cache)
    print(f"after archive: {len(after)} files, {sum(v[0] for v in after.values()):,} bytes")
    if not before or len(after) != len(before):
        failures.append("unexpected parse cache file count after archive")
    if any(p in after for p in before if p.parent.name == "codex"):
        failures.append("obsolete Codex parse entries survived archiving")
    # Keep the two established trees unchanged. These separate measurements
    # enforce correctness, with RSS reported independently of the tree gate.
    print("additional cases (v1.6.0 -> candidate peak MiB)")
    for name, home, settings, reports in cases(root / "extra", 262144):
        if home.name == "advancing":
            reports = [reports[0], *reports]
        for i, (command, tokens) in enumerate(reports):
            # The old derived cache ignores alias changes. Use its full read
            # as the reference while the candidate reuses the same cache.
            control = dict(settings, TURBOTOKENS_CACHE="off") if settings else settings
            # Only the second models run uses a warm advancing log. Measure
            # independent first reads for session and Codex daily.
            suffix = ""
            if home.name == "advancing":
                suffix = "-" + command[0]
            old, old_stats = run(binaries[0], command, home, home / ("ref" + suffix), control)
            new, new_stats = run(binaries[1], command, home, home / ("cache" + suffix), settings)
            check_case(name, command, tokens, old, new)
            comparisons += 1
            label = "warm " if suffix and i == 1 else ""
            print(f"{name}, {label}{' '.join(command)}: "
                  f"{old_stats[0]/2**20:.2f} -> {new_stats[0]/2**20:.2f}")
    print(f"{comparisons} byte-identical candidate reports")
    if failures:
        raise SystemExit("\n".join(sorted(set(failures))))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--families", type=int, default=48)
    parser.add_argument("--turns", type=int, default=1536)
    parser.add_argument("--repeats", type=int, default=1)
    parser.add_argument("--padding", type=int, default=768)
    parser.add_argument("--samples", type=int, default=1)
    args = parser.parse_args()
    if (min(args.families, args.samples) < 1 or args.turns < 4
            or min(args.repeats, args.padding) < 0 or args.families*(args.turns+4) >= 3600000):
        parser.error("use positive sizes, at least four turns, and less than one hour of events")
    with tempfile.TemporaryDirectory(prefix="tt-memory-") as directory:
        check(Path(directory), args)
