#!/bin/bash
# The new terminal setup from start to first report on a fresh machine, against a local stand-in for the site.
cd "$(dirname "$0")"; export LOG="$RUNNER_TEMP/uploads.jsonl"; : > "$LOG"; say(){ printf '\n== %s\n' "$*"; }
uname -sm; node --version; python3 logs.py; say "session"; echo "XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-}"; systemctl --user is-system-running 2>&1 | head -1; launchctl print "gui/$(id -u)" 2>/dev/null | head -1
PORT=4711 node site.mjs & sleep 1; export COMMITS_SH_URL=http://127.0.0.1:4711 CM_URL=
say "setup"; T0=$(date +%s); env -u CM_URL node candidate/commits-sh-setup.mjs < /dev/null; echo "exit $? after $(( $(date +%s) - T0 )) s"
say "files"; ls -la "$HOME/.config/commits-sh" "$HOME/.local/share/commits-sh" | sed "s#$HOME#~#"
say "first report by the background service"; for i in $(seq 75); do [ -s "$LOG" ] && break; sleep 1; done; echo "after ${i}s"; [ -s "$LOG" ] || { systemctl --user status commits-sh-agent.service --no-pager 2>&1 | tail -15; cat "$HOME/Library/Logs/commits-sh-agent.log" 2>/dev/null | tail -5; echo "by hand:"; env -u CM_URL "$HOME/.local/bin/commits-sh-agent" run; }
env -u CM_URL "$HOME/.local/bin/commits-sh-agent" run; python3 - "$LOG" <<'P'
import json, sys
for i, line in enumerate(open(sys.argv[1])):
    d = json.loads(line); h = d.get("device_history"); t = d["tokens"]
    print(f"report {i+1}: total {t['total']:,} cost {t.get('cost_usd_total')}", f"with {len(h)} days, {h[0][0]} to {h[-1][0]}, sum {sum(r[1] for r in h):,}, fits {sum(r[1] for r in h) <= t['total']}" if h else "without days", len(line), "bytes")
P
ls "$HOME/.config/commits-sh" | tr '\n' ' '; say "status"; "$HOME/.local/bin/commits-sh-agent" status; systemctl --user is-active commits-sh-agent.service 2>/dev/null; launchctl print "gui/$(id -u)/sh.commits.cli-agent" 2>/dev/null | grep -E "state|last exit" | head -3
say "Control-C while waiting"; PORT=4712 APPROVE_AFTER=0 node site.mjs & sleep 1; "$HOME/.local/bin/commits-sh-agent" logout | head -1
python3 - <<'P'
import os, signal, subprocess, time
env = dict(os.environ, COMMITS_SH_URL="http://127.0.0.1:4712"); env.pop("CM_URL", None)
p = subprocess.Popen(["node", "candidate/commits-sh-setup.mjs"], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, text=True, start_new_session=True)
time.sleep(14); os.killpg(p.pid, signal.SIGINT); out, _ = p.communicate(timeout=20); print(out); print("exit", p.returncode)
P
say "left behind"; pgrep -fl "commits-sh-(agent|setup)" | grep -v "run --watch" | head; ls "$HOME/.config/commits-sh" | tr '\n' ' '; kill %1 %2 2>/dev/null; exit 0
