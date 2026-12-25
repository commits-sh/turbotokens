#!/bin/bash
# Runs the public one-line terminal setup like a person who does not approve it in the browser.
cd "$(dirname "$0")"; OUT="$RUNNER_TEMP/terminal"; mkdir -p "$OUT"
say(){ printf '\n== %s\n' "$*"; }
run(){ if command -v timeout >/dev/null; then timeout -s INT "$@"; else perl -e 'my $t=shift; my $p=fork; if(!$p){setpgrp(0,0);exec @ARGV} $SIG{ALRM}=sub{kill -2,$p}; alarm $t; waitpid $p,0; exit($?>>8||($?&127)+128*(($?&127)>0))' "$@"; fi; }
uname -a; node --version 2>&1; [ "$LOGS" = yes ] && python3 logs.py
say "the command from the page"; T0=$(date +%s)
run "${WAIT:-45}" sh -c 'curl -fsSL https://commits.sh/downloads/join.sh | sh' > "$OUT/join.txt" 2>&1; echo "exit $? after $(( $(date +%s) - T0 )) s"
sed -E 's/[A-Z0-9]{4}-[A-Z0-9]{4}/XXXX-XXXX/g' "$OUT/join.txt" | tee "$OUT/join-hidden.txt"; rm -f "$OUT/join.txt"
say "what it left"; find "$HOME/.local" "$HOME/.config/commits-sh" "$HOME/.commits-sh" -newer logs.py -type f 2>/dev/null | head -30; ls "$HOME/Library/LaunchAgents" 2>/dev/null; pgrep -fl commits-sh | head
export PATH="$HOME/.local/bin:$PATH"
say "help"; run 10 commits-sh-agent help 2>&1 | head -40
say "status"; run 10 commits-sh-agent status 2>&1
say "run without pairing"; run 10 commits-sh-agent run 2>&1
say "collect"; run 60 commits-sh-agent collect 2>&1 | cut -c1-600 | head -30
say "turbotokens"; run 60 "$HOME/.local/share/commits-sh/turbotokens" 2>&1 | head -40
exit 0
