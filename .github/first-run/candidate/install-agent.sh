#!/bin/sh
# Installs the commits.sh CLI collector for headless Macs and cloud servers.
set -eu

BASE_URL="${COMMITS_SH_URL:-https://commits.sh}"
SHARE_DIR="${HOME}/.local/share/commits-sh"
BIN_DIR="${HOME}/.local/bin"
AGENT="${SHARE_DIR}/commits-sh-agent.mjs"
WRAPPER="${BIN_DIR}/commits-sh-agent"

fail() {
  printf 'commits.sh installer: %s\n' "$*" >&2
  exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v node >/dev/null 2>&1 || fail "Node.js 20 or newer is required for the CLI option. Use the Mac app for a zero-dependency install."
NODE_MAJOR="$(node -p 'Number(process.versions.node.split(".")[0])')"
[ "$NODE_MAJOR" -ge 20 ] || fail "Node.js 20 or newer is required (found $(node --version))."

case "$BASE_URL" in
  https://*) ;;
  http://localhost:*|http://127.0.0.1:*) ;;
  *) fail "COMMITS_SH_URL must use HTTPS (localhost is allowed for development)." ;;
esac

# From Mac app 0.5.19 only a paired app publishes, and it retires this
# collector when it starts; an unpaired app leaves room for it. Older apps
# stop the collector at every launch, paired or not, so with one installed
# the collector must not start at all.
version_at_least() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    n = split(a, x, "."); m = split(b, y, ".");
    for (i = 1; i <= (n > m ? n : m); i++) {
      p = (i <= n ? x[i] + 0 : 0); q = (i <= m ? y[i] + 0 : 0);
      if (p != q) exit !(p > q);
    }
    exit 0
  }'
}
if [ "$(uname -s)" = "Darwin" ] && [ "${COMMITS_SH_FORCE_CLI:-0}" != "1" ]; then
  APP_PLIST="${COMMITS_SH_APP_PLIST:-/Applications/commits.sh.app/Contents/Info.plist}"
  if [ -f "$APP_PLIST" ]; then
    APP_VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP_PLIST" 2>/dev/null || true)"
    if ! version_at_least "$APP_VERSION" 0.5.19; then
      fail "The commits.sh Mac app ${APP_VERSION:-} is installed and stops this collector at every launch. Update the app and pair it, or set COMMITS_SH_FORCE_CLI=1."
    fi
  elif pgrep -x CommitsSH >/dev/null 2>&1; then
    fail "The commits.sh Mac app is running and streams this Mac; do not run a second collector."
  fi
  if [ -n "$(defaults read sh.commits.menubar login 2>/dev/null || true)" ]; then
    fail "The commits.sh Mac app is paired and already streams this Mac; do not run a second collector."
  fi
fi

mkdir -p "$SHARE_DIR" "$BIN_DIR"
TEMP="${AGENT}.$$"
CHECKSUM="${TEMP}.sha256"
trap 'rm -f "$TEMP" "$CHECKSUM"' 0
trap 'exit 130' INT
trap 'exit 1' HUP TERM

download() {
  if [ "${BASE_URL#https://}" != "$BASE_URL" ]; then
    set -- "$@" --proto '=https' --proto-redir '=https' --tlsv1.2
  fi
  curl -fsL --retry 3 --connect-timeout 15 --max-time 60 "$@" || fail "Could not download the collector. Run the same command again."
}

# A CDN may briefly serve a file and its checksum from different releases.
# Retry both once with a fresh cache key, never install unverified bytes.
for suffix in "" "?refresh=$$-$(date +%s)"; do
  download "${BASE_URL}/downloads/commits-sh-agent.mjs${suffix}" -o "$TEMP"
  download "${BASE_URL}/downloads/commits-sh-agent.mjs.sha256${suffix}" -o "$CHECKSUM"
  if node - "$TEMP" "$CHECKSUM" <<'JS'
const fs = require("node:fs");
const expected = fs.readFileSync(process.argv[3], "utf8").trim().split(/\s+/)[0];
const actual = require("node:crypto").createHash("sha256").update(fs.readFileSync(process.argv[2])).digest("hex");
process.exit(actual === expected.toLowerCase() ? 0 : 1);
JS
  then break; fi
  [ -z "$suffix" ] || fail "CLI agent checksum verification failed"
done
chmod 755 "$TEMP"
mv "$TEMP" "$AGENT"

INSTALL_NODE="$(node -p 'process.execPath')"
# A service manager starts outside this shell and may use a different cwd.
if [ -n "${COMMITS_SH_CONFIG_DIR:-}" ]; then
  COMMITS_SH_CONFIG_DIR="$(node -p 'require("node:path").resolve(process.env.COMMITS_SH_CONFIG_DIR)')"
  export COMMITS_SH_CONFIG_DIR
fi
node - "$WRAPPER" "$INSTALL_NODE" "$AGENT" 2>/dev/null <<'JS' || fail "Could not write the commits-sh-agent command."
const fs = require("node:fs");
const [file, node, agent] = process.argv.slice(2);
const quote = value => "'" + value.replaceAll("'", "'\\''") + "'";
const dir = process.env.COMMITS_SH_CONFIG_DIR;
const config = dir ? `[ -n "$COMMITS_SH_CONFIG_DIR" ] || export COMMITS_SH_CONFIG_DIR=${quote(dir)}\n` : "";
fs.writeFileSync(file, `#!/bin/sh\n${config}exec ${quote(node)} ${quote(agent)} "$@"\n`);
JS
chmod 755 "$WRAPPER"

"$WRAPPER" capture-env >/dev/null 2>&1 || fail "Could not save scanner locations. Check your home directory permissions."
COMMITS_SH_INSTALLING=1 CM_URL="$BASE_URL" "$WRAPPER" pair

BACKGROUND_STATUS="manual"
BACKGROUND_NOTE=""

case "$(uname -s)" in
  Darwin)
    PLIST="${HOME}/Library/LaunchAgents/sh.commits.cli-agent.plist"
    mkdir -p "${HOME}/Library/LaunchAgents" "${HOME}/Library/Logs"
    node - "$PLIST" "$INSTALL_NODE" "$AGENT" "${HOME}/Library/Logs/commits-sh-agent.log" 2>/dev/null <<'JS' || fail "Could not save the macOS background service."
const fs = require("node:fs");
const [file, node, agent, log] = process.argv.slice(2);
const xml = value => value.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;").replaceAll("'", "&apos;");
const dir = process.env.COMMITS_SH_CONFIG_DIR;
const config = dir ? `<key>EnvironmentVariables</key><dict><key>COMMITS_SH_CONFIG_DIR</key><string>${xml(dir)}</string></dict>` : "";
fs.writeFileSync(file, `
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>sh.commits.cli-agent</string>
  <key>ProgramArguments</key><array>
    <string>${xml(node)}</string><string>${xml(agent)}</string><string>run</string><string>--watch</string>
  </array>
  ${config}
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>NetworkState</key><true/></dict>
  <key>ProcessType</key><string>Background</string>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>${xml(log)}</string>
  <key>StandardErrorPath</key><string>${xml(log)}</string>
</dict></plist>\n`.trimStart());
JS
    DOMAIN="gui/$(id -u)"
    if launchctl print "$DOMAIN" >/dev/null 2>&1; then
      launchctl bootout "$DOMAIN/sh.commits.cli-agent" >/dev/null 2>&1 || true
      if launchctl bootstrap "$DOMAIN" "$PLIST" >/dev/null 2>&1 \
        && launchctl kickstart -k "$DOMAIN/sh.commits.cli-agent" >/dev/null 2>&1; then
        BACKGROUND_STATUS="running"
      else
        fail "macOS could not restart the LaunchAgent. Repair or stop the existing sh.commits.cli-agent job and run setup again."
      fi
    else
      BACKGROUND_STATUS="next-login"
    fi
    ;;
  Linux)
    if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
      SERVICE_DIR="${HOME}/.config/systemd/user"
      mkdir -p "$SERVICE_DIR"
      node - "${SERVICE_DIR}/commits-sh-agent.service" "$INSTALL_NODE" "$AGENT" 2>/dev/null <<'JS' || fail "Could not save the Linux background service."
const fs = require("node:fs");
const [file, node, agent] = process.argv.slice(2);
const quote = value => '"' + value.replaceAll("\\", "\\\\").replaceAll('"', '\\"').replaceAll("\n", "\\n").replaceAll("\r", "\\r").replaceAll("%", "%%") + '"';
// systemd expands dollar signs in ExecStart but not Environment.
const arg = value => quote(value).replaceAll("$", () => "$$");
const dir = process.env.COMMITS_SH_CONFIG_DIR;
const config = dir ? "Environment=" + quote("COMMITS_SH_CONFIG_DIR=" + dir) + "\n" : "";
fs.writeFileSync(file, `
[Unit]
Description=commits.sh aggregate AI usage streamer
After=network-online.target

[Service]
${config}ExecStart=${arg(node)} ${arg(agent)} run --watch
Restart=always
RestartSec=10

[Install]
WantedBy=default.target\n`.trimStart());
JS
      if systemctl --user daemon-reload >/dev/null 2>&1 \
        && systemctl --user enable --now commits-sh-agent.service >/dev/null 2>&1 \
        && systemctl --user restart commits-sh-agent.service >/dev/null 2>&1; then
        BACKGROUND_STATUS="running"
        loginctl enable-linger "$(id -un)" >/dev/null 2>&1 || true
        if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || true)" != "yes" ]; then
          BACKGROUND_NOTE="It starts at login. To start at boot, an administrator can run loginctl enable-linger $(id -un)."
        fi
      else
        fail "systemd could not enable or restart the service. Repair or stop the existing commits-sh-agent service and run setup again."
      fi
    fi
    ;;
esac

case "$BACKGROUND_STATUS" in
  running)
    printf '\nYour profile stays up to date in the background.\n'
    if [ -n "$BACKGROUND_NOTE" ]; then printf '%s\n' "$BACKGROUND_NOTE"; fi
    ;;
  next-login)
    printf '\nBackground updates start at the next graphical login. To start now, run:\n'
    printf '  ~/.local/bin/commits-sh-agent run --watch\n'
    ;;
  *)
    printf '\nNo service manager found. To keep your profile up to date, run:\n'
    printf '  ~/.local/bin/commits-sh-agent run --watch\n'
    ;;
esac

# Read just the public handle from the same config written by older agents too.
# During join, setup reads the two lines on fd 3 and prints them after the clients.
print_links() {
  node - "${COMMITS_SH_CONFIG_DIR:-$HOME/.config/commits-sh}/agent.json" "$BASE_URL" <<'JS'
const fs = require("node:fs");
console.log();
try {
  const { login } = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
  if (typeof login === "string" && /^[a-z0-9][a-z0-9-]{0,38}$/i.test(login)) {
    console.log("  Profile  " + new URL(process.argv[3]).origin + "/" + login);
  }
} catch { /* Never echo a credential or a config parsing error. */ }
console.log("  Status   ~/.local/bin/commits-sh-agent status");
JS
}
if [ "${COMMITS_SH_DEFER_LINKS:-}" = 1 ]; then
  print_links >&3
else
  print_links
fi
