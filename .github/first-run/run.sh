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
curl -fsSL -A "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15" -w '%{http_code} %{size_download} bytes in %{time_total}s\n' -o "$OUT/../app.dmg" "$DMG"
xattr -w com.apple.quarantine "0083;$(printf %x "$(date +%s)");Safari;$(uuidgen)" "$OUT/../app.dmg"
spctl -a -t open --context context:primary-signature -vv "$OUT/../app.dmg" 2>&1 | tee -a "$OUT/notes.txt"
open "$OUT/../app.dmg"; for i in $(seq 40); do ls -d /Volumes/commits* >/dev/null 2>&1 && break; sleep 1; done; sleep 4; shot 01-dmg; V=$(ls -d /Volumes/commits* | head -1); note "mounted $V after ${i}s"; ls -la "$V"
ls -lde /Applications; id -Gn; mkdir -p "$HOME/copytest"
note "Finder to a folder: $(osascript -e "tell application \"Finder\" to duplicate (POSIX file \"$V/commits.sh.app\" as alias) to (POSIX file \"$HOME/copytest\" as alias)" 2>&1 | tail -1 | cut -c1-150)"
note "Finder to Applications: $(osascript -e "tell application \"Finder\" to duplicate (POSIX file \"$V/commits.sh.app\" as alias) to folder \"Applications\" of startup disk with replacing" 2>&1 | tail -1 | cut -c1-150)"; shot 01b-copied
[ -d /Applications/commits.sh.app ] || { note "copying without Finder"; ditto "$V/commits.sh.app" /Applications/commits.sh.app; xattr -w com.apple.quarantine "0283;$(printf %x "$(date +%s)");;$(uuidgen)" /Applications/commits.sh.app; }
ls -d /Applications/commits.sh.app && xattr -p com.apple.quarantine /Applications/commits.sh.app; spctl -a -vv /Applications/commits.sh.app 2>&1
note "opening"; open /Applications/commits.sh.app & sleep 8; shot 02-gatekeeper; tree 02-gatekeeper com.apple.coreservices.uiagent; press Open com.apple.coreservices.uiagent; sleep 5
for i in $(seq 25); do pgrep -f commits.sh.app/Contents/MacOS >/dev/null && break; sleep 1; done; note "running after ${i}s: $(pgrep -lf commits.sh.app/Contents/MacOS | head -3)"
sleep 4; shot 03-first; tree 03-first
n=4; for b in $PAGES; do press "${b//_/ }"; sleep 3; shot "0$n-after-$b"; tree "0$n-after-$b"; n=$((n+1)); done
sleep 15; shot 90-menu; tree 90-menu; press "commits.sh"; sleep 3; shot 91-menu; tree 91-menu
defaults read $ID 2>/dev/null | sed 's/publisher_id_v1" = .*/publisher_id" = (hidden)/' > "$OUT/settings.txt"; cat "$OUT/settings.txt" | head -60
log show --last 6m --style compact --predicate 'process == "commits.sh" OR process == "CommitsSH" OR eventMessage CONTAINS "commits.sh"' 2>/dev/null | grep -iE "error|fail|denied|commits.sh |crash|deny" | cut -c1-260 | tail -60 | tee "$OUT/log.txt"
ls ~/Library/Logs/DiagnosticReports 2>/dev/null | grep -i commit; ps -axo pcpu,rss,etime,command | grep -i "commits.sh.app" | grep -v grep | cut -c1-140
