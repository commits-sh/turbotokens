#!/bin/bash
# Pastes the one-line install into a fresh Mac and times it, then runs it again in the other situations.
cd "$(dirname "$0")"; OUT="$RUNNER_TEMP/first-run"; mkdir -p "$OUT"; ID=sh.commits.menubar; now(){ python3 -c 'import time;print(time.time())'; }
note(){ printf '%s  %s\n' "$(date +%T)" "$*" | tee -a "$OUT/notes.txt"; }
shot(){ screencapture -x "$OUT/$1.png" 2>/dev/null; }
swiftc -O ui.swift -o ui 2>&1 | grep error; swiftc -O who.swift -o who 2>&1 | grep error
tree(){ ./ui $ID > "$OUT/$1.txt" 2>&1; }
line(){ note "\$ curl -fsSL $SITE/install | sh"; T0=$(now); curl -fsSL "$SITE/install" | COMMITS_SH_URL="$SITE" sh > "$OUT/$1.txt" 2>&1; R=$?; T1=$(now); note "exit $R after $(python3 -c "print('%.1f'%($T1-$T0))") s"; sed 's/^/    /' "$OUT/$1.txt" | tee -a "$OUT/notes.txt"; }
stop(){ local p; p=$(pgrep -x CommitsSH | head -1); [ -n "$p" ] || { note "nothing to stop"; return; }; kill "$p"; for i in $(seq 24); do kill -0 "$p" 2>/dev/null || { note "stopped after $((i*250-250)) ms"; return; }; sleep 0.25; done; note "NOT STOPPED BY SIGTERM: $(ps -o stat=,command= -p $p)"; kill -9 "$p"; sleep 1; }
version(){ echo "$(plutil -extract CFBundleShortVersionString raw /Applications/commits.sh.app/Contents/Info.plist) ($(plutil -extract CFBundleVersion raw /Applications/commits.sh.app/Contents/Info.plist))"; }
sw_vers; uname -m; python3 logs.py; python3 real.py
curl -s -o /dev/null -w 'a browser gets %{http_code} to %{redirect_url}\n' -A 'Mozilla/5.0 Safari/605.1.15' -H 'Accept: text/html' "$SITE/install" | tee -a "$OUT/notes.txt"
line 1-first
for i in $(seq 60); do ./ui $ID 2>/dev/null | grep -q "Get Started" && break; sleep 0.25; done; note "setup window $(python3 -c "import time;print('%.1f'%(time.time()-$T0))") s after pasting the line"; shot 1-first; tree 1-window
P=$(pgrep -x CommitsSH | head -1); note "running from $(ps -o command= -p $P)"; note "$(./who $P)"; note "quarantine: $(xattr -p com.apple.quarantine /Applications/commits.sh.app 2>&1 | tail -1)"; codesign --verify --deep --strict /Applications/commits.sh.app && note "signature intact"; ls -la /Applications | grep -i commits
sleep 6; ./ui $ID | grep MenuBarItem | cut -c1-160 | tee -a "$OUT/notes.txt"
./ui windows | grep -vE "^(Window Server|Dock|Finder|Safari|commits.sh|CommitsSH|Control Center|SystemUIServer|Spotlight|WindowManager|Notification Center|Wallpaper|loginwindow|TextInputMenuAgent)	" | sort -u | sed 's/^/something else on screen: /' | tee -a "$OUT/notes.txt"
line 2-again; note "still the same process: $([ "$(pgrep -x CommitsSH | head -1)" = "$P" ] && echo yes || echo NO)"
note "installed: $(version)"
stop; line 3-installed; sleep 4; note "running again: $(pgrep -x CommitsSH | head -1), was $P"
# A damaged copy: running, then not.
/usr/libexec/PlistBuddy -c 'Set CFBundleVersion 1' /Applications/commits.sh.app/Contents/Info.plist; line 4-damaged-running
stop; line 5-damaged; sleep 4; note "running again: $(pgrep -x CommitsSH | head -1), $(version)"; codesign --verify --deep --strict /Applications/commits.sh.app && note "signature intact"
# A real older version, from an earlier release of the site.
if [ -n "$OLD" ]; then
  stop; curl -fsSL -o /tmp/old.dmg "$OLD/downloads/commits-sh-mac.dmg" && hdiutil attach -quiet -nobrowse -mountpoint /tmp/old /tmp/old.dmg && rm -rf /Applications/commits.sh.app && ditto /tmp/old/commits.sh.app /Applications/commits.sh.app; hdiutil detach -quiet /tmp/old; note "back to $(version)"
  open -g /Applications/commits.sh.app; sleep 5; O=$(pgrep -x CommitsSH | head -1); line 6-older-running; note "still the same process: $([ "$(pgrep -x CommitsSH | head -1)" = "$O" ] && echo yes || echo NO), $(version)"
  stop; line 7-older; sleep 4; note "running again: $(pgrep -x CommitsSH | head -1), $(version)"; codesign --verify --deep --strict /Applications/commits.sh.app && note "signature intact"
fi
# Somebody else's app under that name stays.
stop; mv /Applications/commits.sh.app /tmp/ours.app; cp -R /System/Applications/Chess.app /Applications/commits.sh.app; line 8-other-app; note "still theirs: $(plutil -extract CFBundleIdentifier raw /Applications/commits.sh.app/Contents/Info.plist)"
# Two at once.
rm -rf /Applications/commits.sh.app; (curl -fsSL "$SITE/install" | COMMITS_SH_URL="$SITE" sh > "$OUT/9-a.txt" 2>&1; echo "a: exit $?" >> "$OUT/9-a.txt") & (curl -fsSL "$SITE/install" | COMMITS_SH_URL="$SITE" sh > "$OUT/9-b.txt" 2>&1; echo "b: exit $?" >> "$OUT/9-b.txt") & wait; cat "$OUT/9-a.txt" "$OUT/9-b.txt" | sed 's/^/    /' | tee -a "$OUT/notes.txt"; sleep 3; note "two at once: $(version), running $(pgrep -x CommitsSH | tr '\n' ' '), nested: $(ls -d /Applications/commits.sh.app/commits.sh.app 2>/dev/null || echo no)"; codesign --verify --deep --strict /Applications/commits.sh.app && note "signature intact"
rm -rf /tmp/np; mkdir /tmp/np; ls -A "${TMPDIR:-/tmp}" | grep commits-install && note "LEFT BEHIND" || note "nothing left in the temporary folder"; ls -A /Applications | grep commits-install && note "LEFT BEHIND in Applications"; ls -A ~/.commits* ~/.local 2>/dev/null
shot 9-end; exit 0
# against the live address, 2026-12-25
