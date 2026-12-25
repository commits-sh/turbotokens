"""A made-up month of agent logs for a fresh test machine: sessions with slow and fast stretches. No real usage."""
import json, math, os, random, sys, uuid
from datetime import datetime, timedelta, timezone
home = os.path.expanduser("~"); assert os.environ.get("CI"); random.seed(11); now = datetime.now(timezone.utc)
iso = lambda t: t.strftime("%Y-%m-%dT%H:%M:%S.") + f"{t.microsecond // 1000:03d}Z"
d = f"{home}/.claude/projects/-Users-runner-demo"; os.makedirs(d, exist_ok=True); n = 0
for day in range(27, -1, -1):
    if day % 7 == 3: continue
    for start in sorted(random.sample([14, 16, 18, 20, 22], random.randint(1, 3))) if day else [max(0, now.hour - 3), max(0, now.hour - 1)]:
        t = (now - timedelta(days=day)).replace(hour=start, minute=random.randint(0, 40), second=0); end = t + timedelta(minutes=random.randint(25, 100)); s = str(uuid.uuid4()); level = random.gauss(0, .8)
        with open(f"{d}/{s}.jsonl", "w") as f:
            model = random.choice(["claude-opus-5-6"] * 3 + ["claude-sonnet-5-6"])
            while t < min(end, now - timedelta(seconds=40)):
                level += -.02 * level + random.gauss(0, .16); size = math.exp(level)
                f.write(json.dumps({"type": "assistant", "sessionId": s, "timestamp": iso(t), "requestId": f"req_{uuid.uuid4().hex[:20]}", "uuid": str(uuid.uuid4()), "version": "2.1.0", "cwd": f"{home}/demo", "message": {"id": f"msg_{uuid.uuid4().hex[:20]}", "type": "message", "role": "assistant", "model": model, "content": [],
                    "usage": {"input_tokens": random.randint(5, 900), "output_tokens": int(900 * size * random.uniform(.4, 1.6)) + 20, "cache_read_input_tokens": int(95000 * size * random.uniform(.6, 1.4)), "cache_creation_input_tokens": int(3000 * size * random.uniform(.3, 1.7))}}}) + "\n"); n += 1
                t += timedelta(seconds=random.uniform(6, 26))
for day in range(12, -1, -1):
    t = now - timedelta(days=day, hours=2); p = f'{home}/.codex/sessions/{t:%Y/%m/%d}'; os.makedirs(p, exist_ok=True); s = str(uuid.uuid4())
    with open(f'{p}/rollout-{t:%Y-%m-%dT%H-%M-%S}-{s}.jsonl', 'w') as f:
        f.write(json.dumps({'timestamp': iso(t), 'type': 'session_meta', 'payload': {'id': s, 'timestamp': iso(t), 'cwd': f'{home}/demo', 'originator': 'codex_cli_rs', 'cli_version': '0.90.0'}}) + '\n')
        f.write(json.dumps({'timestamp': iso(t), 'type': 'turn_context', 'payload': {'cwd': f'{home}/demo', 'model': 'gpt-6.3-astra'}}) + '\n')
        a = {'input_tokens': 0, 'cached_input_tokens': 0, 'output_tokens': 0, 'reasoning_output_tokens': 0, 'total_tokens': 0}
        for i in range(30):
            t += timedelta(minutes=3); l = {'input_tokens': random.randint(9000, 90000), 'output_tokens': random.randint(200, 3000)}
            l['cached_input_tokens'] = int(l['input_tokens'] * .8); l['reasoning_output_tokens'] = l['output_tokens'] // 3; l['total_tokens'] = l['input_tokens'] + l['output_tokens']
            a = {k: a[k] + l[k] for k in a}
            f.write(json.dumps({'timestamp': iso(t), 'type': 'event_msg', 'payload': {'type': 'token_count', 'info': {'total_token_usage': a, 'last_token_usage': l, 'model_context_window': 272000}}}) + '\n')
print(n, 'made-up Claude Code responses, and Codex sessions')
