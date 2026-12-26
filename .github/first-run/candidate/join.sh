#!/bin/sh
# One command: Turbo Tokens + Commits MCP + browser-approved sharing.
set -eu
command -v node >/dev/null 2>&1 || { printf '%s\n' 'Node.js 20+ is required: https://nodejs.org/' >&2; exit 1; }
command -v curl >/dev/null 2>&1 || { printf '%s\n' 'curl is required.' >&2; exit 1; }
JOIN_ORIGIN="${COMMITS_SH_URL:-https://commits.sh}"
case "$JOIN_ORIGIN" in https://*) ;; *) printf '%s\n' 'Setup downloads require HTTPS.' >&2; exit 1 ;; esac
JOIN_TEMP="$(mktemp -d)"
trap 'rm -rf "$JOIN_TEMP"' 0
trap 'exit 130' INT
trap 'exit 1' HUP TERM
download() {
  curl -fsL --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 15 --max-time 60 "$@" || {
    printf '%s\n' 'Could not download setup. Run the same command again.' >&2
    exit 1
  }
}
# A deploy can put a cached file and its checksum briefly out of step.
for suffix in "" "?refresh=$$-$(date +%s)"; do
  download "$JOIN_ORIGIN/downloads/commits-sh-setup.mjs${suffix}" -o "$JOIN_TEMP/setup.mjs"
  download "$JOIN_ORIGIN/downloads/commits-sh-setup.mjs.sha256${suffix}" -o "$JOIN_TEMP/setup.sha256"
  if node --input-type=module - "$JOIN_TEMP/setup.mjs" "$JOIN_TEMP/setup.sha256" <<'NODE'
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
const expected = readFileSync(process.argv[3], 'utf8').trim().split(/\s+/)[0];
const actual = createHash('sha256').update(readFileSync(process.argv[2])).digest('hex');
process.exit(actual === expected.toLowerCase() ? 0 : 1);
NODE
  then break; fi
  if [ -n "$suffix" ]; then
    printf '%s\n' 'Setup checksum verification failed.' >&2
    exit 1
  fi
done
node "$JOIN_TEMP/setup.mjs"
