#!/usr/bin/env python3
"""Change a synthetic log *during* a read, then compare with a clean reference.
macOS and Linux only. Observe only the child launched for this check.
"""
import argparse
import ctypes
import json
import mmap
import os
from pathlib import Path
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time


if sys.platform == "darwin":
    libproc = ctypes.CDLL("/usr/lib/libproc.dylib")


def offset(pid, path):
    """Read the child's file position. A sleep alone can miss the race."""
    if sys.platform == "darwin":
        # sys/proc_info.h: PROC_PIDLISTFDS, then PROC_PIDFDVNODEPATHINFO.
        fds = ctypes.create_string_buffer(4096)
        n = libproc.proc_pidinfo(pid, 1, 0, fds, len(fds))
        info = ctypes.create_string_buffer(4096)
        for fd, kind in struct.iter_unpack("iI", fds.raw[:max(0, n)]):
            if kind == 1:
                size = libproc.proc_pidfdinfo(pid, fd, 2, info, len(info))
                if size > 0 and os.fsencode(path) + b"\0" in info.raw[:size]:
                    return struct.unpack_from("q", info, 8)[0]
    else:
        proc = Path("/proc") / str(pid)
        try:
            for fd in (proc / "fd").iterdir():
                if os.readlink(fd) == str(path):
                    for row in (proc / "fdinfo" / fd.name).read_text().splitlines():
                        if row.startswith("pos:"):
                            return int(row.split()[1])
        except FileNotFoundError:
            pass
    return 0


def record(agent, tokens):
    stamp = "2026-12-11T12:00:00Z"
    if agent == "claude":
        rows = [dict(timestamp=stamp, requestId="r", sessionId="alpha",
                     message=dict(id="m", model="claude-sonnet-4",
                                  usage=dict(input_tokens=tokens - 100, output_tokens=100)))]
    else:
        rows = [dict(type="session_meta", payload=dict(id="alpha"), timestamp=stamp),
                dict(type="turn_context", payload=dict(model="gpt-5")),
                dict(type="event_msg", timestamp=stamp, payload=dict(
                    type="token_count", info=dict(last_token_usage=dict(input_tokens=tokens))))]
    return b"".join(json.dumps(r, separators=(",", ":")).encode() + b"\n" for r in rows)


def run(root, template, baseline, candidate, agent, edit, mode, index):
    home = root / "home"
    path = home / (".claude/projects/demo/alpha.jsonl" if agent == "claude"
                   else ".codex/sessions/main.jsonl")
    path.parent.mkdir(parents=True)
    archive = home / ".codex/archived_sessions/copy.jsonl"
    if edit == "move" and index % 2:
        archive.parent.mkdir()
    shutil.copyfile(template, path)
    size = path.stat().st_size
    tokens = 2000 if agent == "claude" else 100
    original = tokens
    edited = False
    other = home / "replacement"
    if edit == "replace":
        tokens *= 2
        other.write_bytes(record(agent, tokens))
    reports = [[agent, "daily"], ["daily"], ["session"], ["models"],
               [agent, "monthly"], [agent, "session"]]
    args = reports[index % len(reports)] + ["--offline", "--json", "--timezone", "UTC"]
    env = dict(PATH=os.environ["PATH"], HOME=str(home), USERPROFILE=str(home), TZ="UTC",
               TURBOTOKENS_CACHE_DIR=str(home / "cache"),
               TURBOTOKENS_CACHE="off" if mode == "off" else "on")
    with path.open("r+b") as source:
        mapping = mmap.mmap(source.fileno(), 0, access=mmap.ACCESS_WRITE) if mode == "mapped" else None
        try:
            with subprocess.Popen([candidate, *args], env=env, cwd=home,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                deadline = time.monotonic() + 30
                while child.poll() is None and time.monotonic() < deadline:
                    pos = offset(child.pid, path)
                    if 0 < pos < size:
                        # The child can finish between observing the offset
                        # and renaming the file. Stop only our child, confirm
                        # the descriptor is still mid-read, then edit it.
                        child.send_signal(signal.SIGSTOP)
                        # send_signal polls first and can reap a finished child.
                        if child.returncode is not None:
                            break
                        _, status = os.waitpid(child.pid, os.WUNTRACED)
                        if not os.WIFSTOPPED(status):
                            child.returncode = os.waitstatus_to_exitcode(status)
                            break
                        try:
                            pos = offset(child.pid, path)
                            if not 0 < pos < size:
                                break
                            if edit == "move":
                                archive.parent.mkdir(exist_ok=True)
                                path.rename(archive)
                            elif edit == "truncate":
                                source.truncate(len(record(agent, tokens)))
                            else:
                                other.replace(path)
                            edited = True
                        finally:
                            child.send_signal(signal.SIGCONT)
                        break
                    time.sleep(0.0005)
                out, err = child.communicate(timeout=60)
                if child.returncode:
                    raise RuntimeError((args, child.returncode, err))
        finally:
            if mapping is not None:
                mapping.close()
    if not edited:
        # This was a clean report, not a race. Check its output and record
        # the missed window separately. Never retry an actual edit.
        if json.loads(out)["totals"]["totalTokens"] != original:
            raise AssertionError(("wrong unmodified total", agent, args, original))
        shutil.rmtree(home)
        return None
    reference = subprocess.check_output([baseline, *args], env=dict(env, TURBOTOKENS_CACHE="off"), cwd=home)
    totals = [json.loads(data)["totals"]["totalTokens"] for data in (out, reference)]
    if totals != [tokens, tokens]:
        raise AssertionError((agent, edit, mode, index, args, pos, totals, tokens))
    shutil.rmtree(home)
    return pos


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--runs", type=int, default=30)
    args = parser.parse_args()
    if sys.platform not in ("darwin", "linux") or args.runs < 1:
        parser.error("use macOS or Linux and a positive number of runs")
    with tempfile.TemporaryDirectory(prefix="tt-races-") as tmp:
        root = Path(tmp).resolve()
        template = root / "template"
        for agent, edit, modes in [
            ("codex", "move", ["off", "on"]),
            ("claude", "truncate", ["off", "mapped", "on"]),
            ("codex", "replace", ["off", "on"]),
            ("claude", "replace", ["off", "on"]),
        ]:
            with template.open("wb") as f:
                f.write(record(agent, 2000 if agent == "claude" else 100))
                block = b'{"type":"ignored"}'.ljust(255) + b"\n"
                for _ in range(40):
                    f.write(block * 4096)
            for mode in modes:
                positions = []
                missed = 0
                while len(positions) < args.runs:
                    pos = run(root, template, args.baseline.resolve(), args.candidate.resolve(),
                              agent, edit, mode, len(positions))
                    if pos is None:
                        missed += 1
                        if missed >= 5:
                            raise RuntimeError(f"missed five read windows for {agent} {edit} {mode}")
                    else:
                        positions.append(pos)
                print(agent, edit, mode, f"{len(positions)}/{args.runs}",
                      f"read offsets {min(positions)}..{max(positions)}",
                      f"missed before edit {missed}", flush=True)


if __name__ == "__main__":
    main()
