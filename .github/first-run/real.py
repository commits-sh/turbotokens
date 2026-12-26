"""Makes a fresh test machine look like a developer's own Mac: logged-in agents (made-up logins), Cursor, logs in custom folders. No real login, no real usage."""
import base64, json, os, shutil, sqlite3, subprocess, time
assert os.environ.get("CI"); home = os.path.expanduser("~")
def write(path, text, mode=0o600):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f: f.write(text)
    os.chmod(path, mode)
def jwt(claims):
    part = lambda v: base64.urlsafe_b64encode(json.dumps(v).encode()).decode().rstrip("=")
    return f"{part({'alg': 'none'})}.{part(claims)}.made-up"
later = int(time.time()) + 86400
# Claude Code keeps its login in the Keychain, written by /usr/bin/security.
subprocess.run(["security", "add-generic-password", "-U", "-a", os.environ["USER"], "-s", "Claude Code-credentials", "-w", json.dumps({"claudeAiOauth": {
    "accessToken": "made-up-access", "refreshToken": "made-up-refresh", "expiresAt": later * 1000, "scopes": ["user:inference", "user:profile"], "subscriptionType": "max", "rateLimitTier": "default_claude_max_20x"}})], check=True)
write(f"{home}/.codex/auth.json", json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "last_refresh": "2026-12-25T00:00:00Z", "tokens": {
    "id_token": jwt({"email": "dev@example.com", "exp": later, "https://api.openai.com/auth": {"chatgpt_plan_type": "pro", "chatgpt_account_id": "made-up"}}),
    "access_token": jwt({"exp": later}), "refresh_token": "made-up", "account_id": "made-up"}}))
# Cursor's own database, with a login in it.
db = f"{home}/Library/Application Support/Cursor/User/globalStorage/state.vscdb"; os.makedirs(os.path.dirname(db), exist_ok=True)
with sqlite3.connect(db) as c:
    c.execute("CREATE TABLE IF NOT EXISTS ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)")
    c.execute("INSERT INTO ItemTable VALUES ('cursorAuth/accessToken', ?)", (jwt({"sub": "auth0|made-up", "exp": later}),))
    c.execute("INSERT INTO ItemTable VALUES ('cursorAuth/cachedEmail', 'dev@example.com')")
for folder in ("Library/Application Support/Claude", "Documents/project/.claude", "Desktop/notes"): os.makedirs(f"{home}/{folder}", exist_ok=True)
# Two accounts: the main one lives in a folder set in .zshrc, the side one behind an alias.
if os.environ.get("CUSTOM") == "yes" and os.path.isdir(f"{home}/.claude/projects"):
    os.makedirs(f"{home}/work", exist_ok=True); shutil.move(f"{home}/.claude", f"{home}/work/claude")
    side = f"{home}/.claude-side/projects/-Users-runner-side"; os.makedirs(side)
    logs = sorted(os.listdir(f"{home}/work/claude/projects/-Users-runner-demo"))
    for name in logs[: len(logs) // 3]: shutil.move(f"{home}/work/claude/projects/-Users-runner-demo/{name}", f"{side}/{name}")
    write(f"{home}/.zshrc", '# made-up settings\nexport EDITOR=vim\nexport CLAUDE_CONFIG_DIR="$HOME/work/claude"\nalias claude-side=\'CLAUDE_CONFIG_DIR=~/.claude-side claude\'\n', 0o644)
print("looks like a developer's Mac now")
