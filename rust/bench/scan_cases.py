"""Additional isolated scanner cases shared by the replay and RSS checks."""
import json


def line(**fields):
    return json.dumps(fields, separators=(",", ":")) + "\n"


def header(name, parent=None):
    at = "2026-12-11T12:00:05.000Z" if parent else "2026-12-11T12:00:00.000Z"
    return line(type="session_meta", timestamp=at, payload=dict(
        id=name, timestamp=at, forked_from_id=parent))


def delta(second, tokens):
    return line(type="event_msg", timestamp=f"2026-12-11T12:00:{second:02}.000Z",
                payload=dict(type="token_count", info=dict(
                    last_token_usage=dict(input_tokens=tokens))))


def advancing_log(path, observations):
    # Repeated usage with a fresh timestamp each millisecond cannot use
    # byte-identical checkpoint compression. Stream it into one file.
    usage = dict(input_tokens=100)
    row = line(timestamp="TIME", type="event_msg", payload=dict(
        type="token_count", info=dict(last_token_usage=usage, total_token_usage=usage)))
    with path.open("w") as log:
        log.write(header("idle") + line(type="turn_context", payload=dict(model="gpt-5")))
        for ms in range(observations):
            at = f"2026-12-11T12:{ms // 60000:02}:{ms // 1000 % 60:02}.{ms % 1000:03}Z"
            log.write(row.replace("TIME", at))


def cases(root, observations):
    """Yield mutations in order, reusing one candidate cache per home."""
    def parent_reports(session_tokens):
        # Session groups are per filename. Each parent file gets its own
        # group, while daily and models deduplicate their shared turn.
        return [(["models"], 300), (["session", "--no-cost"], session_tokens),
                (["codex", "daily", "--single-thread"], 300)]

    home = root / "copied-parent"
    sessions = home / "codex/sessions"
    sessions.mkdir(parents=True)
    (home / "claude/projects").mkdir(parents=True)
    short = header("p") + delta(1, 100)
    (sessions / "00.jsonl").write_text(short)
    for i in range(1, 12):
        (sessions / f"{i:02}.jsonl").write_text(header(f"unrelated-{i}"))
    (sessions / "12.jsonl").write_text(header("fork", "p") + delta(10, 100) + delta(15, 200))
    copy = sessions / "copy.jsonl"
    copy.write_text(short)
    yield "copied parent", home, {}, parent_reports(400)
    copy.write_text(short + delta(2, 200))
    yield "longer parent copy", home, {}, parent_reports(400)
    copy.unlink()
    yield "removed parent copy", home, {}, parent_reports(300)

    home = root / "aliases"
    project = home / "claude/projects/example"
    project.mkdir(parents=True)
    (home / "codex/sessions").mkdir(parents=True)
    rows = [line(requestId="req", sessionId="one", version="2.1.0",
                 timestamp=f"2026-12-{day}T12:00:00Z", message=dict(
                     id="same", model=model, usage=dict(input_tokens=1000, output_tokens=2)))
            for day, model in [(11, "claude-sonnet-4"), (12, "private-alpha")]]
    log = project / "duplicate.jsonl"
    log.write_text("".join(rows))
    low = {"TURBOTOKENS_MODEL_ALIASES": "private-alpha=claude-haiku-4-5"}
    high = {"TURBOTOKENS_MODEL_ALIASES": "private-alpha=claude-opus-4-6"}
    for label, aliases, day12 in [("low", low, 0), ("high", high, 1002), ("restored", low, 0)]:
        yield f"alias {label}", home, aliases, [
            (["claude", "daily", "--until", "20261211"], 1002 - day12),
            (["models", "--since", "20261212", "--until", "20261212"], day12),
            (["models"], 1002)]
    # Full-entry reports resolve ties without cost. Isolate the aliased
    # record so the price change is independently visible in that cache.
    log.write_text(rows[1])
    for label, aliases in [("low", low), ("high", high)]:
        yield f"period alias {label}", home, aliases, [
            (["claude", "monthly"], 1002), (["claude", "weekly"], 1002)]

    home = root / "advancing"
    sessions = home / "codex/sessions"
    sessions.mkdir(parents=True)
    (home / "claude/projects").mkdir(parents=True)
    advancing_log(sessions / "advancing.jsonl", observations)
    yield f"{observations:,} advancing checkpoints", home, {}, [
        (["models"], 100), (["session", "--no-cost"], 100),
        (["codex", "daily"], 100)]


def check_case(name, command, expected, reference, candidate):
    if candidate != reference:
        raise SystemExit(f"JSON mismatch: {name}, {command}")
    actual = json.loads(candidate)["totals"]["totalTokens"]
    if actual != expected:
        raise SystemExit(f"Incorrect total: {name}, {command}: expected {expected}, got {actual}")
