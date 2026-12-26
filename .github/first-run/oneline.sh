#!/bin/bash
# Pastes the one-line install into a fresh Mac and times it, then runs it again in the other situations.
cd "$(dirname "$0")"; OUT="$RUNNER_TEMP/first-run"; mkdir -p "$OUT"; ID=sh.commits.menubar; now(){ python3 -c 'import time;print(time.time())'; }
note(){ printf '%s  %s\n' "$(date +%T)" "$*" | tee -a "$OUT/notes.txt"; }
shot(){ screencapture -x "$OUT/$1.png" 2>/dev/null; }
swiftc -O ui.swift -o ui 2>&1 | grep error; swiftc -O who.swift -o who 2>&1 | grep error
tree(){ ./ui $ID > "$OUT/$1.txt" 2>&1; }
line(){ note "\$ curl -fsSL $SITE/install | sh"; T0=$(now); curl -fsSL "$SITE/install" | COMMITS_SH_URL="$SITE" sh > "$OUT/$1.txt" 2>&1; R=$?; T1=$(now); note "exit $R after $(python3 -c "print('%.1f'%($T1-$T0))") s"; sed 's/^/    /' "$OUT/$1.txt" | tee -a "$OUT/notes.txt"; }
sw_vers; uname -m; python3 logs.py; python3 real.py
curl -s -o /dev/null -w 'a browser gets %{http_code} to %{redirect_url}\n' -A 'Mozilla/5.0 Safari/605.1.15' -H 'Accept: text/html' "$SITE/install" | tee -a "$OUT/notes.txt"
line 1-first
for i in $(seq 60); do ./ui $ID 2>/dev/null | grep -q "Get Started" && break; sleep 0.25; done; note "setup window $(python3 -c "import time;print('%.1f'%(time.time()-$T0))") s after pasting the line"; shot 1-first; tree 1-window
P=$(pgrep -x CommitsSH | head -1); note "running from $(ps -o command= -p $P)"; note "$(./who $P)"; note "quarantine: $(xattr -p com.apple.quarantine /Applications/commits.sh.app 2>&1 | tail -1)"; codesign --verify --deep --strict /Applications/commits.sh.app && note "signature intact"; ls -la /Applications | grep -i commits
sleep 6; ./ui $ID | grep MenuBarItem | cut -c1-160 | tee -a "$OUT/notes.txt"
./ui windows | grep -vE "^(Window Server|Dock|Finder|Safari|commits.sh|CommitsSH|Control Center|SystemUIServer|Spotlight|WindowManager|Notification Center|Wallpaper|loginwindow|TextInputMenuAgent)	" | sort -u | sed 's/^/something else on screen: /' | tee -a "$OUT/notes.txt"
line 2-again; note "still the same process: $([ "$(pgrep -x CommitsSH | head -1)" = "$P" ] && echo yes || echo NO)"
kill $P; sleep 3; line 3-installed; sleep 4; note "running again: $(pgrep -x CommitsSH | head -1)"
kill "$(pgrep -x CommitsSH | head -1)"; sleep 2; /usr/libexec/PlistBuddy -c 'Set CFBundleVersion 1' /Applications/commits.sh.app/Contents/Info.plist; line 4-broken-old; sleep 4; note "running again: $(pgrep -x CommitsSH | head -1), build $(plutil -extract CFBundleVersion raw /Applications/commits.sh.app/Contents/Info.plist)"; codesign --verify --deep --strict /Applications/commits.sh.app && note "signature intact"
rm -rf /tmp/np; mkdir /tmp/np; ls -A "${TMPDIR:-/tmp}" | grep commits-install && note "LEFT BEHIND" || note "nothing left in the temporary folder"; ls -A /Applications | grep commits-install && note "LEFT BEHIND in Applications"; ls -A ~/.commits* ~/.local 2>/dev/null
shot 9-end; exit 0
