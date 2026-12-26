#!/bin/sh
# The one-line install on a machine with nothing on it, like a person who doesn't approve it in the browser.
SITE=$1
echo "== $(. /etc/os-release; echo "$PRETTY_NAME") $(uname -m), node: $(node --version 2>/dev/null || echo none), curl: $(command -v curl || echo none)"
command -v curl >/dev/null || { (apt-get update && apt-get install -y curl ca-certificates) >/dev/null 2>&1 || apk add -q curl; }
mkdir -p "$HOME/.claude/projects/x"; echo '{"type":"assistant","timestamp":"2026-12-25T10:00:00.000Z","sessionId":"s","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-6","usage":{"input_tokens":1000,"output_tokens":2000,"cache_read_input_tokens":300000,"cache_creation_input_tokens":4000}}}' > "$HOME/.claude/projects/x/a.jsonl"
T=$(date +%s); curl -fsSL "$SITE/install" > /tmp/i.sh; COMMITS_SH_URL=$SITE timeout -s INT 40 sh /tmp/i.sh > /tmp/out.txt 2>&1; echo "exit $? after $(( $(date +%s) - T )) s"; sed 's/^/    /' /tmp/out.txt
echo "== left behind"; find "$HOME/.local" "$HOME/.config" -maxdepth 6 -not -type d 2>/dev/null | head -20; ls -A /tmp | grep commits-install; [ -x "$HOME/.local/share/commits-sh/node/bin/node" ] && "$HOME/.local/share/commits-sh/node/bin/node" --version; cat "$HOME/.profile" "$HOME/.bashrc" 2>/dev/null | grep -i commits && echo "SHELL FILES TOUCHED"; true
