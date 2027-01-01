"""Agents answering right now, for the LIVE chart: made-up Claude Code responses, written the way the real ones are, only when an answer is finished."""
import json, math, os, random, sys, time, uuid
from datetime import datetime, timezone
assert os.environ.get("CI"); home = os.path.expanduser("~"); random.seed(5); d = f"{home}/.claude/projects/-Users-runner-demo"; os.makedirs(d, exist_ok=True)
agents = [str(uuid.uuid4()) for _ in range(4)]; level = {a: random.gauss(0, .5) for a in agents}; end = time.time() + float(sys.argv[1]); n = total = 0
while time.time() < end:
    a = random.choice(agents); level[a] += -.1 * level[a] + random.gauss(0, .3); size = math.exp(level[a])
    usage = {"input_tokens": random.randint(5, 900), "output_tokens": int(900 * size * random.uniform(.4, 1.6)) + 20, "cache_read_input_tokens": int(95000 * size * random.uniform(.6, 1.4)), "cache_creation_input_tokens": int(3000 * size * random.uniform(.3, 1.7))}
    now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"
    with open(f"{d}/{a}.jsonl", "a") as f: f.write(json.dumps({"type": "assistant", "sessionId": a, "timestamp": now, "requestId": f"req_{uuid.uuid4().hex[:20]}", "uuid": str(uuid.uuid4()), "version": "2.1.0", "cwd": f"{home}/demo",
        "message": {"id": f"msg_{uuid.uuid4().hex[:20]}", "type": "message", "role": "assistant", "model": "claude-opus-5-6", "content": [], "usage": usage}}) + "\n")
    n += 1; total += sum(usage.values()); time.sleep(random.expovariate(1 / 1.6) + .3)
print(f"{n} answers, {total} tokens in {sys.argv[1]} s")
