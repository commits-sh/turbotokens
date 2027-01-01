#!/bin/bash
# Installs the public commits.sh app the way a person does, then walks its first start.
cd "$(dirname "$0")"; OUT="$RUNNER_TEMP/first-run"; mkdir -p "$OUT"; ID=sh.commits.menubar
note(){ printf '%s  %s\n' "$(date +%T)" "$*" | tee -a "$OUT/notes.txt"; }
shot(){ screencapture -x "$OUT/$1.png" 2>/dev/null; }
swiftc -O ui.swift -o ui 2>&1 | grep error
tree(){ ./ui "${2:-$ID}" > "$OUT/$1.txt" 2>&1; note "== $1"; cat "$OUT/$1.txt"; }
press(){ note "$(./ui "${2:-$ID}" "$1" 2>&1)"; }
sw_vers; uname -m; sysctl -n hw.ncpu machdep.cpu.brand_string; spctl --status
[ "$LOGS" = yes ] && python3 logs.py
if [ "$REAL" = yes ]; then
  # Made-up logins must never reach a provider.
  for h in api.anthropic.com console.anthropic.com platform.claude.com claude.ai chatgpt.com auth.openai.com api.openai.com cursor.com www.cursor.com api2.cursor.sh; do echo "0.0.0.0 $h"; done | sudo tee -a /etc/hosts >/dev/null
  python3 real.py
fi
# Anything macOS puts in front of a person that is neither ours nor expected.
dialogs(){ ./ui windows | grep -vE "^(Window Server|Dock|Finder|Safari|commits.sh|CommitsSH|Control Center|SystemUIServer|Spotlight|WindowManager|Notification Center|Wallpaper|loginwindow|TextInputMenuAgent)	" | sort -u > "$OUT/dialogs-$1.txt"; [ -s "$OUT/dialogs-$1.txt" ] && { note "SOMETHING ELSE ON SCREEN at $1:"; cat "$OUT/dialogs-$1.txt" | tee -a "$OUT/notes.txt"; }; }
curl -fsSL -A "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15" -w '%{http_code} %{size_download} bytes in %{time_total}s\n' -o "$OUT/../app.dmg" "$DMG"
xattr -w com.apple.quarantine "0083;$(printf %x "$(date +%s)");Safari;$(uuidgen)" "$OUT/../app.dmg"
spctl -a -t open --context context:primary-signature -vv "$OUT/../app.dmg" 2>&1 | tee -a "$OUT/notes.txt"
open "$OUT/../app.dmg"; for i in $(seq 40); do ls -d /Volumes/commits* >/dev/null 2>&1 && break; sleep 1; done; sleep 4; shot 01-dmg; V=$(ls -d /Volumes/commits* | head -1); note "mounted $V after ${i}s"; ls -la "$V"
ls -lde /Applications; id -Gn; mkdir -p "$HOME/copytest"
note "Finder to a folder: $(osascript -e "tell application \"Finder\" to duplicate (POSIX file \"$V/commits.sh.app\" as alias) to (POSIX file \"$HOME/copytest\" as alias)" 2>&1 | tail -1 | cut -c1-150)"
note "Finder to Applications: $(osascript -e "tell application \"Finder\" to duplicate (POSIX file \"$V/commits.sh.app\" as alias) to folder \"Applications\" of startup disk with replacing" 2>&1 | tail -1 | cut -c1-150)"; shot 01b-copied
[ -d /Applications/commits.sh.app ] || { note "copying without Finder"; ditto "$V/commits.sh.app" /Applications/commits.sh.app; xattr -w com.apple.quarantine "0283;$(printf %x "$(date +%s)");;$(uuidgen)" /Applications/commits.sh.app; }
ls -d /Applications/commits.sh.app && xattr -p com.apple.quarantine /Applications/commits.sh.app; spctl -a -vv /Applications/commits.sh.app 2>&1
APP=/Applications/commits.sh.app
if [ "$FROM" = dmg ]; then rm -rf /Applications/commits.sh.app; APP="$V/commits.sh.app"; fi
note "opening $APP"; open "$APP" & sleep 8; shot 02-gatekeeper; tree 02-gatekeeper com.apple.coreservices.uiagent; press Open com.apple.coreservices.uiagent; sleep 5
T0=$(date +%s); for i in $(seq 25); do pgrep -f commits.sh.app/Contents/MacOS >/dev/null && break; sleep 1; done; note "running after ${i}s: $(pgrep -lf commits.sh.app/Contents/MacOS | head -3)"
sleep 4; shot 02b-move; tree 02b-move
for q in "Open from Applications" "Move to Applications"; do if ./ui $ID | grep -q "Button: $q"; then press "$q"; sleep 9; note "now running from $(pgrep -lf commits.sh.app/Contents/MacOS | cut -c1-120)"; fi; done
shot 03-first; tree 03-first; dialogs start
n=4; for b in $PAGES; do press "${b//_/ }"; sleep 2; shot "0$n-after-$b"; tree "0$n-after-$b"; dialogs "after-$b"; n=$((n+1)); done
sleep 15; dialogs menu; shot 90-menu; tree 90-menu; grep -q "^Popover" "$OUT/90-menu.txt" || press "commits.sh"; sleep 4; shot 91-menu; tree 91-menu
# The menu's own way to connect: one press, three steps in the same row, and back.
menu(){ ./ui $ID | grep -q "Chart timeframe" || { press "commits.sh"; sleep 3; }; }
press "Connect GitHub"; sleep 4; shot 93-connecting; tree 93-connecting; menu; shot 93b-connecting-menu; tree 93b-connecting-menu; press "Cancel connecting"; sleep 2; menu; shot 94-cancelled; tree 94-cancelled
# Agents answer while the menu is open: the LIVE chart moves with each answer and stands still without one.
python3 live.py 75 > "$OUT/live-written.txt" & for i in 1 2 3; do sleep 24; menu; shot "95-live-$i"; tree "95-live-$i"; done; wait $!; cat "$OUT/live-written.txt" | tee -a "$OUT/notes.txt"
sleep 66; menu; shot 96-paused; tree 96-paused; note "after a minute without an answer: $(grep -ioE "this mac · [a-z ]+" "$OUT/96-paused.txt" | head -1)"
press "LINE CHART"; sleep 2; shot 92-line; tree 92-line | grep -E "StaticText: [0-9]|Leaderboard|Not connected"; note "chart readers left: $(pgrep -fl 'turbotokens stream|limited-reader' | wc -l | tr -d ' ')"
APP_PID=$(pgrep -f commits.sh.app/Contents/MacOS | head -1); A0=$(ps -o cputime= -p "$APP_PID"); sleep 30; note "processor time over 30 s with the menu open: $A0 -> $(ps -o cputime= -p "$APP_PID")"
defaults read $ID 2>/dev/null | sed 's/publisher_id_v1" = .*/publisher_id" = (hidden)/' > "$OUT/settings.txt"; cat "$OUT/settings.txt" | head -60
log show --last 6m --style compact --predicate 'process == "commits.sh" OR process == "CommitsSH" OR eventMessage CONTAINS "commits.sh"' 2>/dev/null | grep -iE "error|fail|denied|commits.sh |crash|deny" | cut -c1-260 | tail -60 | tee "$OUT/log.txt"
note "macOS privacy checks for the app:"; log show --last 8m --style compact --predicate 'process == "tccd" AND eventMessage CONTAINS "sh.commits.menubar"' 2>/dev/null | grep -oE "kTCCService[A-Za-z]+|preflight=[a-z]+|Prompting policy[^,]*" | sort | uniq -c | tee -a "$OUT/notes.txt"
log show --last 8m --style compact --predicate 'process == "tccd" AND eventMessage CONTAINS "sh.commits.menubar"' 2>/dev/null | grep -E "AddressBook|Calendar|AppleEvents" | cut -c1-900 > "$OUT/privacy.txt"
ls ~/Library/Logs/DiagnosticReports 2>/dev/null | grep -i commit; ps -axo pcpu,rss,etime,command | grep -i "commits.sh.app" | grep -v grep | cut -c1-140
