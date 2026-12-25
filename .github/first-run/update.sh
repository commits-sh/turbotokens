#!/bin/bash
# Starts an older public version of the app and waits for it to update itself to the current one.
cd "$(dirname "$0")"; OUT="$RUNNER_TEMP/first-run"; mkdir -p "$OUT"; ID=sh.commits.menubar; A=/Applications/commits.sh.app
note(){ printf '%s  %s\n' "$(date +%T)" "$*" | tee -a "$OUT/notes.txt"; }
shot(){ screencapture -x "$OUT/$1.png" 2>/dev/null; }
swiftc -O ui.swift -o ui 2>&1 | grep error
tree(){ ./ui "$ID" > "$OUT/$1.txt" 2>&1; note "== $1"; cat "$OUT/$1.txt"; }
version(){ plutil -extract CFBundleShortVersionString raw "$A/Contents/Info.plist" 2>/dev/null; }
pid(){ pgrep -f commits.sh.app/Contents/MacOS | head -1; }
sw_vers; python3 logs.py
curl -fsSL -o "$OUT/../old.dmg" "$OLD/downloads/commits-sh-mac.dmg" && hdiutil attach -nobrowse -quiet -mountpoint "$RUNNER_TEMP/old" "$OUT/../old.dmg" && ditto "$RUNNER_TEMP/old/commits.sh.app" "$A" && hdiutil detach -quiet "$RUNNER_TEMP/old"
FIRST=$(version); WANT=$(curl -fsSL https://commits.sh/downloads/commits-sh-mac.manifest.json | python3 -c "import json,sys;print(json.load(sys.stdin)['appVersion'])")
note "installed $FIRST, public is $WANT"; open "$A"; T0=$(date +%s); sleep 6; P0=$(pid); shot 01-old; tree 01-old
for i in $(seq 100); do [ "$(version)" = "$WANT" ] && [ -n "$(pid)" ] && [ "$(pid)" != "$P0" ] && break; sleep 2; done
note "after $(( $(date +%s) - T0 )) s: version $(version), process $P0 -> $(pid)"
sleep 12; shot 02-updated; tree 02-updated
./ui $ID | grep -q "^Popover" || note "$(./ui $ID commits.sh 2>&1)"; sleep 6; shot 03-menu; tree 03-menu
sleep 60; note "a minute later: version $(version), process $(pid)"; ls -la "$HOME/Library/Application Support/sh.commits.menubar/updates" "$HOME/Library/Application Support/commits.sh" 2>/dev/null | head -20
log show --last 6m --style compact --predicate 'process == "CommitsSH"' 2>/dev/null | grep -iE "update|rollback|relaunch|crash" | cut -c1-240 | tail -30 | tee "$OUT/log.txt"
ls ~/Library/Logs/DiagnosticReports 2>/dev/null | grep -i commit
[ "$(version)" = "$WANT" ] && [ -n "$(pid)" ]
