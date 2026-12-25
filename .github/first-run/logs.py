"""Synthetic agent logs for a fresh test machine. No real usage."""
import json, os, random, uuid
from datetime import datetime, timedelta, timezone
random.seed(7); home = os.path.expanduser('~'); now = datetime.now(timezone.utc)
iso = lambda t: t.strftime('%Y-%m-%dT%H:%M:%S.') + f'{t.microsecond // 1000:03d}Z'
d = f'{home}/.claude/projects/-Users-runner-demo'; os.makedirs(d, exist_ok=True)
for day in range(24, -1, -1):
    s = str(uuid.uuid4())
    with open(f'{d}/{s}.jsonl', 'w') as f:
        t = now - timedelta(days=day, hours=3)
        for i in range(60):
            t += timedelta(minutes=2)
            f.write(json.dumps({'type': 'assistant', 'sessionId': s, 'timestamp': iso(t), 'requestId': f'req_{uuid.uuid4().hex[:20]}', 'uuid': str(uuid.uuid4()), 'version': '2.1.0', 'cwd': f'{home}/demo',
              'message': {'id': f'msg_{uuid.uuid4().hex[:20]}', 'type': 'message', 'role': 'assistant', 'model': 'claude-opus-4-8' if day % 3 else 'claude-sonnet-4-6', 'content': [],
                'usage': {'input_tokens': random.randint(5, 900), 'output_tokens': random.randint(200, 4000), 'cache_read_input_tokens': random.randint(20000, 160000), 'cache_creation_input_tokens': random.randint(500, 9000)}}}) + '\n')
for day in range(12, -1, -1):
    t = now - timedelta(days=day, hours=2); p = f'{home}/.codex/sessions/{t:%Y/%m/%d}'; os.makedirs(p, exist_ok=True); s = str(uuid.uuid4())
    with open(f'{p}/rollout-{t:%Y-%m-%dT%H-%M-%S}-{s}.jsonl', 'w') as f:
        f.write(json.dumps({'timestamp': iso(t), 'type': 'session_meta', 'payload': {'id': s, 'timestamp': iso(t), 'cwd': f'{home}/demo', 'originator': 'codex_cli_rs', 'cli_version': '0.90.0'}}) + '\n')
        f.write(json.dumps({'timestamp': iso(t), 'type': 'turn_context', 'payload': {'cwd': f'{home}/demo', 'model': 'gpt-5.5'}}) + '\n')
        a = {'input_tokens': 0, 'cached_input_tokens': 0, 'output_tokens': 0, 'reasoning_output_tokens': 0, 'total_tokens': 0}
        for i in range(30):
            t += timedelta(minutes=3); l = {'input_tokens': random.randint(9000, 90000), 'output_tokens': random.randint(200, 3000)}
            l['cached_input_tokens'] = int(l['input_tokens'] * .8); l['reasoning_output_tokens'] = l['output_tokens'] // 3; l['total_tokens'] = l['input_tokens'] + l['output_tokens']
            a = {k: a[k] + l[k] for k in a}
            f.write(json.dumps({'timestamp': iso(t), 'type': 'event_msg', 'payload': {'type': 'token_count', 'info': {'total_token_usage': a, 'last_token_usage': l, 'model_context_window': 272000}}}) + '\n')
print('synthetic logs written')
