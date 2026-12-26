# Where does the terminal setup stop on Alpine?
apk add -q curl; cat /etc/alpine-release; mkdir -p /tmp/s && cp -r /t/candidate /t/site.mjs /tmp/s/; cd /tmp/s
LOG=/tmp/uploads PORT=4711 node site.mjs & sleep 1
(COMMITS_SH_URL=http://127.0.0.1:4711 node candidate/commits-sh-setup.mjs < /dev/null > /tmp/out.txt 2>&1; echo "exit $?" >> /tmp/out.txt) &
sleep 25; echo "--- output so far"; cat /tmp/out.txt; echo "--- processes"; ps -o pid,ppid,etime,args | grep -v "ps -o" | head -20
for p in $(ps -o pid,args | grep -E "turbotokens|install-agent|commits-sh" | grep -v grep | awk '{print $1}'); do echo "pid $p: $(tr '\0' ' ' < /proc/$p/cmdline | cut -c1-120)"; cat /proc/$p/wchan 2>/dev/null; echo; done
T=$HOME/.local/share/commits-sh/turbotokens; ls -la $T 2>&1; echo "--- scanner alone"; (timeout 10 $T --version; echo "exit $?") 2>&1; (timeout 10 $T monthly --json --offline; echo "exit $?") 2>&1 | tail -3; head -c 4 $T | od -c | head -1; ldd $T 2>&1 | head -3
