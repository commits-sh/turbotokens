#!/usr/bin/env python3
"""Time warm models reports while 20 synthetic logs grow and sessions appear."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import runpy
from statistics import median
import tempfile
from threading import Event
import time

memory = runpy.run_path(str(Path(__file__).with_name("scan-memory.py")))
clock, header, line, run = (memory[k] for k in ("clock", "header", "line", "run"))
FILES, TURNS, ACTIVE = 2048, 512, 20


def record(i, tick):
    # Unique timestamps prevent identical Codex turns from looking like copies.
    # Each writer tick reserves its last millisecond for the new session.
    key = f"{i}-{tick}"
    if tick < TURNS:
        stamp = clock(tick * FILES + i)
    else:
        stamp = clock(TURNS * FILES + (tick - TURNS) * (ACTIVE + 1) + min(i, ACTIVE))
    if i % 2:
        return line(timestamp=stamp, sessionId=str(i), requestId=key,
                    message=dict(id=key, model="claude-sonnet-4",
                                 usage=dict(input_tokens=90, output_tokens=10)))
    return line(type="event_msg", timestamp=stamp, payload=dict(
        type="token_count", info=dict(last_token_usage=dict(input_tokens=90, output_tokens=10))))


def create(root, i, ticks):
    folder = root / ("claude/projects/demo" if i % 2 else "codex/sessions")
    path = folder / f"{i:05}.jsonl"
    prefix = b"" if i % 2 else header(str(i), 0) + line(
        type="turn_context", payload=dict(model="gpt-5"))
    path.write_bytes(prefix + b"".join(record(i, tick) for tick in ticks))
    return path


def write(root, logs, tick, stop):
    start = time.monotonic()
    count = 0
    while not stop.wait(start + (count + 1) * 0.05 - time.monotonic()):
        for i, path in enumerate(logs):
            with path.open("ab") as f:
                f.write(record(i, tick + count))
        create(root, FILES + tick + count - TURNS, [tick + count])
        count += 1
    return count


def check(root, args):
    (root / "claude/projects/demo").mkdir(parents=True)
    (root / "codex/sessions").mkdir(parents=True)
    logs = [create(root, i, range(TURNS)) for i in range(FILES)]
    print(f"{FILES} logs, {sum(p.stat().st_size for p in logs):,} bytes", flush=True)
    tick = TURNS
    builds = {"1.6.0": args.baseline.resolve(), "candidate": args.candidate.resolve()}
    times = {key: {False: [], True: []} for key in builds}

    def report(name):
        return run(builds[name], ["models"], root, root / name, settings={})

    def tokens():
        return 100 * (FILES * TURNS + (tick - TURNS) * (ACTIVE + 1))

    with ThreadPoolExecutor(max_workers=1) as pool:
        for sample in range(args.samples):
            # Alternate both orders to spread out changes in machine load.
            for name in reversed(builds) if sample % 2 else builds:
                for busy in (True, False) if sample % 2 else (False, True):
                    # Bring this binary's separate cache fully up to date.
                    before = tokens()
                    warm = json.loads(report(name)[0])["totals"]["totalTokens"]
                    assert warm == before, (name, warm, before)
                    stop = Event()
                    if busy:
                        writer = pool.submit(write, root, logs[:ACTIVE], tick, stop)
                    try:
                        output, (_, cpu, wall) = report(name)
                    finally:
                        stop.set()
                    cycles = writer.result() if busy else 0
                    assert not busy or cycles > 0, "no concurrent writes"
                    tick += cycles
                    total = json.loads(output)["totals"]["totalTokens"]
                    assert before <= total <= tokens(), (before, total, tokens())
                    times[name][busy].append((cpu, wall))
                    print(name, "busy" if busy else "quiet", f"{cpu:.4f} CPU {wall:.4f} wall",
                          cycles, "writes per log", total, "tokens", flush=True)

    reference = report("1.6.0")[0]
    assert report("candidate")[0] == reference
    assert json.loads(reference)["totals"]["totalTokens"] == tokens()
    print(f"Final JSON identical, {tokens():,} tokens, {tick - TURNS} new sessions")
    for name, samples in times.items():
        for index, metric in enumerate(("CPU", "wall")):
            quiet, busy = (median(row[index] for row in samples[k]) for k in (False, True))
            print(f"{name} median {metric}: quiet {quiet:.4f}s busy {busy:.4f}s ({busy/quiet:.3f}x)")
            if name == "candidate" and busy > 1.3 * quiet:
                raise SystemExit(f"busy {metric} exceeded 1.3x quiet")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--samples", type=int, default=7)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("use a positive number of samples")
    with tempfile.TemporaryDirectory(prefix="tt-busy-") as folder:
        check(Path(folder), args)
