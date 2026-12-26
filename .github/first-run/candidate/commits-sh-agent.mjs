#!/usr/bin/env node
// commits.sh headless collector — aggregate counts only, never prompts/code.
// Node 20+. Pair: commits-sh-agent pair. Run: commits-sh-agent run --watch.

import { execFileSync, spawn, spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  accessSync,
  chmodSync,
  constants as fsConstants,
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";

const VERSION = "0.5.3";
const CCUSAGE_VERSION = "20.0.9";
const HISTORY_MARK = "history-pending-";
const DEVICE_HISTORY_DAYS = 366;
// Only the first report brings the past days, so a long history may take a
// minute there. Every later report skips the scan.
const DEVICE_HISTORY_TIMEOUT_MS = Number(process.env.COMMITS_SH_HISTORY_TIMEOUT_MS) || 60_000;
const CONFIG_DIR = process.env.COMMITS_SH_CONFIG_DIR
  ?? path.join(os.homedir(), ".config", "commits-sh");
const CONFIG_FILE = path.join(CONFIG_DIR, "agent.json");
const INSTALLATION_ID_FILE = path.join(CONFIG_DIR, "installation-id");
const SCANNER_ENV_FILE = path.join(CONFIG_DIR, "scanner-env.json");
const SYNC_LOCK = path.join(CONFIG_DIR, "sync-lock");
const SCANNER_PATH_KEYS = new Set([
  "OPENROUTER_USAGE_DIR", "COMMITS_HARNESS_DIR", "XDG_STATE_HOME", "GROK_BOT_USAGE_CSV",
  "MUSE_DATA_DIR", "T3CODE_HOME",
]);
const SCANNER_ENV_KEYS = [
  "PATH", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "OPENCODE_DATA_DIR", "GEMINI_DATA_DIR",
  "GEMINI_CLI_HOME", "COPILOT_HOME", "HERMES_HOME", "PI_AGENT_DIR", "GROK_HOME",
  "ANTIGRAVITY_DATA_DIR", "AGY_HOME", "ZCODE_HOME", "AMP_DATA_DIR", "QWEN_DATA_DIR",
  "KIMI_DATA_DIR", "KILO_DATA_DIR", "GOOSE_PATH_ROOT", "DROID_SESSIONS_DIR",
  "CODEBUFF_DATA_DIR", "OPENCLAW_DIR", "PI_CONFIG_DIR", "XDG_DATA_HOME", "XDG_CONFIG_HOME",
  ...SCANNER_PATH_KEYS,
];
const SUPPORTED_COMMANDS = new Set(["run", "collect", "limits", "capture-env", "pair", "status", "logout", "help"]);

const rawCommand = process.argv[2] ?? "run";
const legacyHandle = SUPPORTED_COMMANDS.has(rawCommand) || rawCommand.startsWith("-") ? null : rawCommand;
const command = legacyHandle ? "run" : rawCommand;
const args = process.argv.slice(legacyHandle ? 3 : 3);
const watch = args.includes("--watch") || process.argv.includes("--watch");
const intervalIndex = process.argv.indexOf("--interval");
const intervalSeconds = Math.max(10, Number(process.argv[intervalIndex + 1]) || 30);

function reportTarget(config) {
  return {
    baseURL: (process.env.CM_URL ?? config?.url ?? "https://commits.sh").replace(/\/$/, ""),
    handle: legacyHandle ?? process.env.CM_HANDLE ?? config?.login,
    token: process.env.CM_TOKEN ?? config?.token,
  };
}

// Resolve relative paths where setup runs. Only Muse splits roots on commas,
// and only T3 expands a literal tilde in these scanner settings.
function capturedScannerValue(key, value) {
  if (!value || !SCANNER_PATH_KEYS.has(key)) return value;
  if (key === "MUSE_DATA_DIR") {
    return value.split(",").map(root => root.trim() ? path.resolve(root.trim()) : "").join(",");
  }
  if (key === "T3CODE_HOME") {
    if (!value.trim()) return value;
    if (value === "~" || value.startsWith("~/")) return path.resolve(os.homedir(), value.slice(2));
  }
  return path.isAbsolute(value) ? value : path.resolve(value);
}

if (command === "help" || process.argv.includes("--help") || process.argv.includes("-h")) {
  printHelp();
  process.exit(0);
}
if (process.argv.includes("--version") || process.argv.includes("-v")) {
  console.log(`commits-sh-agent ${VERSION}`);
  process.exit(0);
}
if (command === "capture-env") {
  mkdirSync(CONFIG_DIR, { recursive: true, mode: 0o700 });
  const env = Object.fromEntries(SCANNER_ENV_KEYS
    .filter(key => typeof process.env[key] === "string")
    .map(key => [key, capturedScannerValue(key, process.env[key])]));
  writeFileSync(SCANNER_ENV_FILE, `${JSON.stringify(env)}\n`, { mode: 0o600 });
  chmodSync(SCANNER_ENV_FILE, 0o600);
  console.log("Saved scanner locations for background sync. No credentials were captured.");
  process.exit(0);
}
try {
  const saved = JSON.parse(readFileSync(SCANNER_ENV_FILE, "utf8"));
  for (const key of SCANNER_ENV_KEYS) {
    if (typeof saved?.[key] !== "string") continue;
    if (key === "PATH") process.env.PATH = [...new Set([process.env.PATH, saved.PATH].filter(Boolean).flatMap(value => value.split(path.delimiter)))].join(path.delimiter);
    else if (!process.env[key]) process.env[key] = saved[key];
  }
} catch { /* Existing installs use the current process environment. */ }

if (command === "status") {
  printStatus();
  process.exit(0);
}
if (command === "logout") {
  rmSync(CONFIG_FILE, { force: true });
  clearHistoryMarks();
  console.log("Removed this machine's local commits.sh credential.");
  console.log("To revoke published-device access too, use https://commits.sh/connect.");
  process.exit(0);
}
if (command !== "run" && command !== "collect" && command !== "limits" && command !== "pair") {
  console.error(`Unknown command: ${command}`);
  printHelp();
  process.exit(2);
}

const initial = reportTarget(readConfig());
if (command === "run" && (!initial.handle || !initial.token)) {
  console.error("This machine is not paired. Run: commits-sh-agent pair");
  process.exit(2);
}
if (command === "run" && process.platform === "darwin" && process.env.COMMITS_SH_FORCE_CLI !== "1" && macAppOwnsStreaming()) {
  console.error("The commits.sh Mac app streams this Mac (it is paired, or older than 0.5.19); the CLI collector is stopping to prevent duplicate usage.");
  process.exit(3);
}

const profileJsonSource = {
  name: "profile-tokens.json",
  collect(handle) {
    const explicit = process.env.CM_TOKENS_FILE;
    const candidates = [
      explicit,
      path.join(os.homedir(), "maxmoneycash-profile", "data", "tokens.json"),
      path.join(os.homedir(), handle ?? "commit-markets-profile", "data", "tokens.json"),
      path.join(os.homedir(), "commit-markets-profile", "data", "tokens.json"),
    ].filter(Boolean);
    const file = candidates.find((candidate) => existsSync(candidate));
    if (!file) return null;
    const document = JSON.parse(readFileSync(file, "utf8"));
    const totals = document.totals ?? {};
    const models = aggregateModels(document);
    const cacheRead = totals.cacheReadTokens ?? 0;
    const freshInput = totals.inputTokens ?? 0;
    const tokens = {
      total: totals.totalTokens,
      cost_usd_total: totals.totalCost,
      cache_hit_rate: cacheRead + freshInput > 0 ? cacheRead / (cacheRead + freshInput) : undefined,
      input_total: totals.inputTokens,
      output_total: totals.outputTokens,
      cache_read_total: totals.cacheReadTokens,
      cache_write_total: totals.cacheCreationTokens,
      by_agent: Object.entries(document.agents ?? {})
        .map(([name, agent]) => ({ name, tokens: agent?.totals?.totalTokens ?? 0 }))
        .filter((agent) => agent.tokens > 0)
        .sort((a, b) => b.tokens - a.tokens),
      by_model: models,
      models_used: models.length || undefined,
    };
    return { tokens };
  },
};

const UUID_DIR = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

// Same homes as the Mac app's CodexAccountPaths.trackedHomes. Real paths
// collapse aliases. The joined CODEX_HOME is turbotokens-only: ccusage 20.0.9
// does not split it and double-counts re-emitted Codex token_count events.
function trackedCodexHomes(home) {
  const saved = [];
  try {
    const root = path.join(home, "Library", "Application Support", "commits.sh", "codex-accounts");
    for (const name of readdirSync(root)) {
      if (!UUID_DIR.test(name)) continue;
      const dir = path.join(root, name);
      const stat = lstatSync(dir);
      if (!stat.isDirectory() || stat.isSymbolicLink()) continue;
      saved.push(dir);
    }
  } catch {
    // No saved account directory. The default home is still listed once.
  }
  saved.sort();
  const seen = new Set();
  const homes = [];
  const custom = (process.env.CODEX_HOME ?? "").split(",").filter(dir => path.isAbsolute(dir) && existsSync(dir));
  for (const candidate of [path.join(home, ".codex"), ...custom, ...saved]) {
    let key = candidate;
    try { key = realpathSync(candidate); } catch { /* not created yet */ }
    if (seen.has(key)) continue;
    seen.add(key);
    homes.push(key);
  }
  return homes;
}

function scannerEnv(kind, home) {
  const env = {
    ...process.env,
    PATH: [
      path.join(home, ".local", "bin"),
      path.join(home, ".bun", "bin"),
      path.dirname(process.execPath),
      "/opt/homebrew/bin",
      "/usr/local/bin",
      process.env.PATH ?? "",
    ].join(":"),
  };
  if (kind === "turbotokens") env.CODEX_HOME = trackedCodexHomes(home).join(",");
  else if (typeof env.CODEX_HOME === "string" && env.CODEX_HOME.includes(",")) delete env.CODEX_HOME;
  return env;
}

function isExecutable(file) {
  try {
    accessSync(file, fsConstants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function scannerRuns(argv) {
  const home = os.homedir();
  const resources = process.env.COMMITS_SH_RESOURCES ?? "/Applications/commits.sh.app/Contents/Resources";
  const runs = [];
  const bundled = [
    path.join(home, ".local", "share", "commits-sh", "turbotokens"),
    ...(resources ? [path.join(resources, "turbotokens")] : []),
    path.join(home, ".local", "bin", "turbotokens"),
  ];
  for (const file of bundled) {
    if (isExecutable(file)) runs.push({ command: file, args: [...argv], kind: "turbotokens" });
  }
  runs.push({ command: "turbotokens", args: [...argv], kind: "turbotokens" });
  for (const file of [
    path.join(home, ".local", "share", "commits-sh", "ccusage"),
    ...(resources ? [path.join(resources, "ccusage")] : []),
  ]) {
    if (isExecutable(file)) runs.push({ command: file, args: [...argv], kind: "ccusage" });
  }
  runs.push({ command: "bunx", args: ["--bun", `ccusage@${CCUSAGE_VERSION}`, ...argv], kind: "ccusage" });
  runs.push({ command: "npx", args: ["-y", `ccusage@${CCUSAGE_VERSION}`, ...argv], kind: "ccusage" });
  return runs;
}

// The preview and first-report history each get one installed binary and
// one time budget. Neither may resolve a package runner or start a download.
function installedScan(args, timeout) {
  const run = scannerRuns(args).find(run => run.kind === "turbotokens" && path.isAbsolute(run.command));
  if (!run) return null;
  const result = spawnSync(run.command, run.args, {
    timeout, killSignal: "SIGKILL", encoding: "utf8", maxBuffer: 64 * 1024 * 1024,
    stdio: ["ignore", "pipe", "pipe"], env: scannerEnv(run.kind, os.homedir()),
  });
  if (result.error) throw result.error;
  if (result.status !== 0) return null;
  return { document: JSON.parse(result.stdout), costIsPartial: PARTIAL_COST_WARNING.test(result.stderr) };
}

// Only this signal leaves the scanner. Warning text can contain private paths.
const PARTIAL_COST_WARNING = /^(?:Partial cost for |WARN  Missing (?:embedded )?pricing for )/m;

function monthlyTotals(document) {
  const totals = document.totals ?? document;
  const total = totals.totalTokens ?? totals.tokensTotal ?? totals.total;
  if (!Number.isSafeInteger(total) || total < 0) return null;
  return { total, cost: finiteNumber(totals.totalCost ?? totals.costUsdTotal ?? totals.cost) };
}

const ccusageSource = {
  name: `ccusage@${CCUSAGE_VERSION}`,
  collect() {
    const home = os.homedir();
    for (const run of scannerRuns(["monthly", "--json", "--offline"])) {
      const args = run.kind === "turbotokens"
        ? ["monthly", "--by-agent", "--json", "--offline"]
        : run.args;
      try {
        const result = spawnSync(run.command, args, {
          timeout: 300_000,
          encoding: "utf8",
          maxBuffer: 64 * 1024 * 1024,
          stdio: ["ignore", "pipe", "pipe"],
          env: scannerEnv(run.kind, home),
          ...(run.command === "npx" && process.platform === "win32" ? { shell: true } : {}),
        });
        if (result.error || result.status !== 0) continue;
        const document = JSON.parse(result.stdout);
        // A scanner can succeed with no readable logs. That is missing
        // evidence, not a newly observed zero-token account.
        if (Array.isArray(document.monthly) && document.monthly.length === 0) continue;
        const totals = document.totals ?? document;
        const summary = monthlyTotals(document);
        if (!summary) continue;
        const cacheRead = totals.cacheReadTokens ?? 0;
        const freshInput = totals.inputTokens ?? 0;
        const byModel = aggregateModels(document);
        const byAgent = aggregateMonthlyAgents(document);
        // Stop on the first successful scan. Do not add ccusage afterwards.
        this.name = run.kind === "turbotokens" ? "turbotokens" : `ccusage@${CCUSAGE_VERSION}`;
        const tokens = {
          total: summary.total,
          cost_usd_total: summary.cost,
          input_total: totals.inputTokens,
          output_total: totals.outputTokens,
          cache_read_total: totals.cacheReadTokens,
          cache_write_total: totals.cacheCreationTokens,
          cache_hit_rate: cacheRead + freshInput > 0 ? cacheRead / (cacheRead + freshInput) : undefined,
          ...(byModel.length ? { models_used: byModel.length, by_model: byModel } : {}),
          ...(byAgent.length ? { apps_used: byAgent.length, by_agent: byAgent } : {}),
        };
        return { tokens, costIsPartial: PARTIAL_COST_WARNING.test(result.stderr) };
      } catch {
        // Try the next installed runner.
      }
    }
    return null;
  },
};

const AGENT_RE = /(claude|codex|cursor|kimi|droid|opencode|gemini|grok|hermes|antigravity|muse)/i;
const STRICT_AGY_RE = /^agy(?:\.exe)?$/i;
const LIVE_POLL_MS = 5 * 60_000;
let liveLastPoll = 0;
let consecutiveFailures = 0;
let stopping = false;

// Match /api/ingest's allowlist and merge key, then exclude filesystem paths.
// A provider/model separator is valid, but empty and traversal segments aren't.
const MODEL_NAMES = /^[a-z0-9 ._/:-]{1,160}$/i;
function publicModelName(value) {
  const name = typeof value === "string" ? value.trim() : "";
  if (!MODEL_NAMES.test(name) || /(?:^|[ :\/])(?:\.{0,2}\/|file:)|Bearer /i.test(name)) return "";
  if (/\.(?:gguf|ggml|safetensors|onnx|ckpt|pt|pth|bin)(?:[. :\/]|$)/i.test(name)) return "";
  if (name.split("/").some(part => /^\.{0,2}$/.test(part.trim()))) return "";
  return name;
}

// The desktop and terminal collectors share the 64 KiB device limit. Fit
// the final envelope so long IDs cannot cause the whole upload to fail.
function ingestBody(payload) {
  const maxBytes = 64 * 1024;
  const body = JSON.stringify(payload);
  if (Buffer.byteLength(body) <= maxBytes) return body;

  // Keep models first, then as many of the newest days as will fit.
  const rows = payload.tokens?.by_model ?? [];
  const days = payload.device_history ?? [];
  const encode = (count) => {
    const keepDays = count - rows.length;
    return JSON.stringify({
      ...payload,
      tokens: count >= rows.length ? payload.tokens
        : { ...payload.tokens, by_model: rows.slice(0, count), models_used: count },
      device_history: keepDays > 0 ? days.slice(-keepDays) : undefined,
    });
  };
  let low = 0, high = rows.length + days.length;
  while (low < high) {
    const mid = Math.ceil((low + high) / 2);
    if (Buffer.byteLength(encode(mid)) <= maxBytes) low = mid;
    else high = mid - 1;
  }
  const bounded = encode(low);
  if (Buffer.byteLength(bounded) > maxBytes) throw new Error("Device summary exceeds 64 KiB");
  return bounded;
}

function aggregateModels(document) {
  const aggregate = new Map();
  for (const month of document.monthly ?? []) {
    for (const model of month.modelBreakdowns ?? []) {
      const name = publicModelName(model?.modelName || model?.model);
      if (!name) continue;
      const key = name.toLowerCase();
      const current = aggregate.get(key)
        ?? { name, in: 0, out: 0, cacheRead: 0, cacheWrite: 0, cost: 0 };
      current.in += finiteNumber(model.inputTokens) ?? 0;
      current.out += finiteNumber(model.outputTokens) ?? 0;
      current.cacheRead += finiteNumber(model.cacheReadTokens) ?? 0;
      current.cacheWrite += finiteNumber(model.cacheCreationTokens) ?? 0;
      current.cost += finiteNumber(model.cost) ?? 0;
      aggregate.set(key, current);
    }
  }
  const totalTokens = (model) => model.in + model.out + model.cacheRead + model.cacheWrite;
  return [...aggregate.values()]
    .filter((model) => totalTokens(model) > 0 || model.cost > 0)
    .sort((a, b) => totalTokens(b) - totalTokens(a) || b.cost - a.cost)
    .slice(0, 256);
}

function aggregateMonthlyAgents(document) {
  const aggregate = new Map();
  for (const month of document.monthly ?? []) {
    for (const row of month.agents ?? []) {
      const name = typeof row?.agent === "string" ? row.agent : typeof row?.name === "string" ? row.name : "";
      if (!name || name === "all") continue;
      const tokens = Number(row.totalTokens ?? row.tokens ?? 0);
      if (!Number.isFinite(tokens) || tokens <= 0) continue;
      aggregate.set(name, (aggregate.get(name) ?? 0) + tokens);
    }
  }
  return [...aggregate.entries()]
    .map(([name, tokens]) => ({ name, tokens: Math.round(tokens) }))
    .sort((a, b) => b.tokens - a.tokens || a.name.localeCompare(b.name))
    .slice(0, 24);
}

function matchAgentProcess(comm) {
  const base = path.basename(comm).toLowerCase();
  if (STRICT_AGY_RE.test(base)) return "antigravity";
  const hit = base.match(AGENT_RE);
  return hit ? hit[1].toLowerCase() : null;
}

function scanAgents() {
  try {
    const output = execFileSync("ps", ["-A", "-o", "%cpu=,rss=,comm="], { encoding: "utf8" });
    const aggregate = new Map();
    for (const line of output.split("\n")) {
      const match = line.trim().match(/^([\d.]+)\s+(\d+)\s+(.*)$/);
      if (!match) continue;
      const name = matchAgentProcess(match[3]);
      if (!name) continue;
      const current = aggregate.get(name) ?? { name, cpu: 0, mem_mb: 0 };
      current.cpu += Number(match[1]);
      current.mem_mb += Number(match[2]) / 1024;
      aggregate.set(name, current);
    }
    return [...aggregate.values()]
      .map((agent) => ({ ...agent, cpu: +agent.cpu.toFixed(1), mem_mb: Math.round(agent.mem_mb) }))
      .sort((a, b) => b.cpu - a.cpu)
      .slice(0, 24);
  } catch {
    return [];
  }
}

function machine() {
  return {
    platform: `${os.platform()}-${os.arch()}`,
    cpu_cores: os.cpus().length,
    cpu_load_1m: +os.loadavg()[0].toFixed(2),
    mem_used_gb: +((os.totalmem() - os.freemem()) / 1_073_741_824).toFixed(1),
    mem_total_gb: +(os.totalmem() / 1_073_741_824).toFixed(0),
    uptime_h: +(os.uptime() / 3600).toFixed(1),
  };
}

function liveTokens() {
  if (Date.now() - liveLastPoll < LIVE_POLL_MS) return null;
  liveLastPoll = Date.now();
  return ccusageSource.collect();
}

class SyncBusy extends Error {
  constructor() { super("another collector is syncing this installation; retry after it finishes"); }
}

function acquireSync() {
  mkdirSync(CONFIG_DIR, { recursive: true, mode: 0o700 });
  const owner = `${process.pid}:${randomUUID()}`;
  const marker = path.join(SYNC_LOCK, "owner");
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      mkdirSync(SYNC_LOCK, { mode: 0o700 });
      writeFileSync(marker, owner, { mode: 0o600, flag: "wx" });
      return () => {
        try { if (readFileSync(marker, "utf8") === owner) rmSync(SYNC_LOCK, { recursive: true }); } catch { /* A failed cleanup is recovered by the next process. */ }
      };
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
      try {
        const info = lstatSync(SYNC_LOCK);
        if (!info.isDirectory() || info.isSymbolicLink()) throw new SyncBusy();
        let current = "";
        try { current = readFileSync(marker, "utf8"); } catch { /* Allow an acquiring process time to write its marker. */ }
        const pid = Number(current.split(":")[0]);
        if (Number.isSafeInteger(pid) && pid > 0) {
          try { process.kill(pid, 0); throw new SyncBusy(); }
          catch (error) { if (error.code !== "ESRCH") throw new SyncBusy(); }
        } else if (Date.now() - info.mtimeMs < 30_000) throw new SyncBusy();
        // Only one process may reclaim this particular abandoned directory.
        // Without this exclusive sentinel, a delayed second reclaimer could
        // delete a new, living owner's lock after the first one replaced it.
        const recovery = path.join(SYNC_LOCK, "recovery");
        writeFileSync(recovery, owner, { mode: 0o600, flag: "wx" });
        // Recheck identity before recovering an abandoned lock. Never expire
        // a living process merely because its scan is taking a long time.
        let latest = "";
        try { latest = readFileSync(marker, "utf8"); } catch { /* Still missing. */ }
        if (lstatSync(SYNC_LOCK).ino !== info.ino || latest !== current) {
          // We may have created the sentinel in the replacement directory.
          if (readFileSync(recovery, "utf8") === owner) rmSync(recovery);
          throw new SyncBusy();
        }
        rmSync(SYNC_LOCK, { recursive: true });
      } catch (error) { if (error.code !== "ENOENT") throw new SyncBusy(); }
    }
  }
  throw new SyncBusy();
}

async function tick() {
  const release = acquireSync();
  try { await scanAndPublish(); } finally { release(); }
}

// An empty file named after the connection, its site included, says that its
// past days still have to be sent there. Uploads never rewrite agent.json, so a slow one cannot bring back
// an account that logged out or was replaced while it ran.
function historyMark({ baseURL, token }) {
  return path.join(CONFIG_DIR, HISTORY_MARK + createHash("sha256").update(`${baseURL}\n${token}`).digest("hex").slice(0, 16));
}
function clearHistoryMarks() {
  try {
    for (const name of readdirSync(CONFIG_DIR)) if (name.startsWith(HISTORY_MARK)) rmSync(path.join(CONFIG_DIR, name), { force: true });
  } catch { /* Nothing was marked. */ }
}

const utcDay = at => new Date(at).toISOString().slice(0, 10);

function deviceHistory() {
  try {
    const scan = installedScan(["daily", "--json", "--offline", "--timezone", "UTC"], DEVICE_HISTORY_TIMEOUT_MS);
    if (!Array.isArray(scan?.document?.daily)) return null;
    const days = new Map();
    let sum = 0, cost = 0;
    for (const row of scan.document.daily) {
      const day = row?.period ?? row?.date;
      const tokens = row?.totalTokens;
      if (tokens === 0) continue;
      if (typeof day !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(day)
          || !Number.isFinite(Date.parse(day)) || utcDay(Date.parse(day)) !== day) return null;
      if (days.has(day) || !Number.isSafeInteger(tokens) || tokens < 0
          || finiteNumber(row.totalCost) === undefined || row.totalCost > 1e9) return null;
      days.set(day, [day, tokens, row.totalCost]);
      sum += tokens;
      cost += row.totalCost;
    }
    const total = scan.document.totals?.totalTokens ?? sum;
    if (!Number.isSafeInteger(total) || sum > total) return null;
    return { days, total, cost: finiteNumber(scan.document.totals?.totalCost) ?? cost };
  } catch {
    // A timeout, scanner failure or unreadable output must not block a report.
    return null;
  }
}

/** The days for a report measured at `at`, a year at most as of now. The
 * monthly scan runs after the daily one, and what it adds was used that day. */
function historyRows(history, tokens, at) {
  if (!history || !Number.isSafeInteger(tokens?.total) || history.total > tokens.total) return undefined;
  const today = utcDay(at), oldest = utcDay(Math.max(at, Date.now()) - (DEVICE_HISTORY_DAYS - 1) * 86_400_000);
  const days = new Map(history.days), newer = tokens.total - history.total;
  if (newer > 0) {
    const [, had = 0, cost = 0] = days.get(today) ?? [];
    days.set(today, [today, had + newer, cost + Math.max(0, (tokens.cost_usd_total ?? 0) - history.cost)]);
  }
  const rows = [...days.values()].filter(([day]) => day >= oldest && day <= today).sort(([a], [b]) => a.localeCompare(b));
  return rows.length ? rows : undefined;
}

async function scanAndPublish() {
  // Snapshot the current pairing under the sync lock. A hand-run pair or
  // an MCP sync may have changed it since the previous watch iteration.
  const target = reportTarget(readConfig());
  const { handle, token, baseURL } = target;
  if (!handle || !token) throw new Error("This machine is not paired. Run: commits-sh-agent pair");
  // Read days first so work done during this scan is in the later total.
  const mark = historyMark(target);
  const pending = existsSync(mark);
  const history = pending ? deviceHistory() : null;
  let reading = null;
  let source = "none";
  for (const candidate of [profileJsonSource, ccusageSource]) {
    try {
      reading = candidate.collect(handle);
      if (reading) {
        source = candidate.name;
        break;
      }
    } catch {
      // Try the next local aggregate source.
    }
  }
  let tokens = reading?.tokens;
  if (!hasTokenObservation(tokens)) {
    throw new Error("no supported aggregate token source is available");
  }
  const live = source === profileJsonSource.name ? liveTokens() : reading;
  if (live?.tokens.total != null) {
    liveLastPoll = Date.now();
    tokens = {
      ...tokens,
      live_total: live.tokens.total,
      ...(live.costIsPartial ? {} : { live_cost_usd: live.tokens.cost_usd_total }),
    };
  }

  const measuredAt = Date.now();
  const payload = {
    v: 0,
    handle,
    observed_at: measuredAt,
    publisher_id: publisherId(),
    machine: machine(),
    agents: scanAgents(),
    ...(tokens ? { tokens } : {}),
    // Another source counts by other rules, so its total says nothing about these days.
    device_history: source === "turbotokens" ? historyRows(history, tokens, measuredAt) : undefined,
  };
  // Scans take a while. Never publish for a connection that ended meanwhile.
  const current = reportTarget(readConfig());
  if (current.handle !== handle || current.token !== token || current.baseURL !== baseURL) {
    throw new Error("the connection changed during the scan");
  }
  const response = await fetch(`${baseURL}/api/ingest`, {
    method: "POST",
    headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
    body: ingestBody(payload),
    signal: AbortSignal.timeout(30_000),
  });
  if (!response.ok) {
    throw new Error(`upload returned HTTP ${response.status}`);
  }
  // Sending the same totals again is harmless; claiming a report that may not
  // have arrived is not.
  const receipt = await response.json().catch(() => null);
  if (!receipt || receipt.ok === false) throw new Error("the answer to the upload was cut off");
  // A report that came too soon is not stored, so it was not the first one.
  if (receipt.ok === true && !receipt.skipped) rmSync(mark, { force: true });
  consecutiveFailures = 0;
  console.log(`[commits.sh] ${new Date().toISOString()} live · ${source} · ${payload.agents.length} active agents`);
}

async function runLoop() {
  while (!stopping) {
    try {
      await tick();
    } catch (error) {
      consecutiveFailures += 1;
      console.error(`[commits.sh] ${new Date().toISOString()} retrying · ${error.message}`);
      if (!watch) process.exit(error instanceof SyncBusy ? 4 : 1);
    }
    if (!watch) break;
    const backoff = Math.min(300, intervalSeconds * 2 ** Math.min(4, consecutiveFailures));
    await delay((consecutiveFailures ? backoff : intervalSeconds) * 1000);
  }
}

function hasTokenObservation(tokens) {
  if (!tokens) return false;
  return [
    tokens.total,
    tokens.cost_usd_total,
    tokens.input_total,
    tokens.output_total,
    tokens.cache_read_total,
    tokens.cache_write_total,
  ].some((value) => typeof value === "number" && Number.isFinite(value))
    || Boolean(tokens.by_model?.length);
}

// From Mac app 0.5.19 the app publishes only once paired and retires this
// collector when it starts publishing, so an installed but unpaired app (used
// for its limits) must not stop a working collector. Older apps stop the
// collector at every launch, paired or not, so they still own the Mac.
function versionAtLeast(version, minimum) {
  const a = String(version).split(".").map((part) => Number.parseInt(part, 10) || 0);
  const b = minimum.split(".").map((part) => Number.parseInt(part, 10) || 0);
  for (let i = 0; i < Math.max(a.length, b.length); i++) {
    if ((a[i] ?? 0) !== (b[i] ?? 0)) return (a[i] ?? 0) > (b[i] ?? 0);
  }
  return true;
}

function macAppOwnsStreaming() {
  const plist = process.env.COMMITS_SH_APP_PLIST ?? "/Applications/commits.sh.app/Contents/Info.plist";
  if (existsSync(plist)) {
    let version = "";
    try {
      version = execFileSync("/usr/libexec/PlistBuddy", ["-c", "Print :CFBundleShortVersionString", plist], {
        encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: 5_000,
      }).trim();
    } catch { /* unreadable: treat as an older app */ }
    if (!versionAtLeast(version, "0.5.19")) return true;
  } else {
    try {
      execFileSync("pgrep", ["-x", "CommitsSH"], { stdio: "ignore" });
      return true;
    } catch { /* not running */ }
  }
  try {
    const login = execFileSync("defaults", ["read", "sh.commits.menubar", "login"], {
      encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: 5_000,
    });
    return login.trim().length > 0;
  } catch {
    return false;
  }
}

// Display only known product names. Scanner labels and warnings can contain private data.
const AGENT_NAMES = {
  claude: "Claude Code", "claude-code": "Claude Code", codex: "Codex", cursor: "Cursor",
  opencode: "OpenCode", amp: "Amp", gemini: "Gemini CLI", copilot: "GitHub Copilot",
  kimi: "Kimi", grok: "Grok Build", qwen: "Qwen", droid: "Droid", codebuff: "Codebuff",
  hermes: "Hermes", goose: "Goose", kilo: "Kilo", openclaw: "OpenClaw", pi: "pi-agent",
  antigravity: "Antigravity", zcode: "ZCode", muse: "Muse", openrouter: "OpenRouter",
  grokbot: "Grok Bot", t3code: "T3 Code",
};

function shortTokens(n) {
  if (n >= 1e12) return (n / 1e12).toFixed(2) + "T";
  if (n >= 1e9) return (n / 1e9).toFixed(2) + "B";
  if (n >= 1e6) return (n / 1e6).toFixed(1) + "M";
  if (n >= 1e3) return (n / 1e3).toFixed(0) + "K";
  return String(n);
}

function previewUsage() {
  const scan = installedScan(["monthly", "--by-agent", "--json", "--offline"], 20_000);
  if (!scan) return;
  const { document, costIsPartial } = scan;
  const summary = monthlyTotals(document);
  if (summary?.total === 0 || (Array.isArray(document.monthly) && !document.monthly.length)) {
    return "  No agent usage found yet. It adds up once you use one.";
  }
  if (!summary) return;
  const lines = [`  ${summary.total.toLocaleString("en-US")} tokens`];
  if (summary.cost > 0) {
    const partial = costIsPartial ? ", some models have no price" : "";
    lines.push(`  $${Math.round(summary.cost).toLocaleString("en-US")} estimated list value${partial}`);
  }
  const agents = aggregateMonthlyAgents(document);
  const shown = agents.filter(({ name }) => Object.hasOwn(AGENT_NAMES, name.toLowerCase())).slice(0, 4);
  if (shown.length) {
    const names = shown.map(({ name, tokens }) => `${AGENT_NAMES[name.toLowerCase()]} ${shortTokens(tokens)}`);
    if (agents.length > shown.length) names.push(`and ${agents.length - shown.length} more`);
    lines.push("  " + names.join(", "));
  }
  return lines.join("\n");
}

class PairError extends Error {}
const NOT_CONNECTED = "Not connected. Nothing was shared. Run the same command again to connect.";

async function requestPair(baseURL, remaining) {
  const response = await fetch(`${baseURL}/api/connect/pair?protocol=2`, {
    headers: { Accept: "application/json" },
    signal: AbortSignal.timeout(Math.min(15_000, remaining)),
  });
  if (!response.ok) throw new PairError(`Could not create a pair code (HTTP ${response.status}).`);
  const pair = await response.json();
  if (!pair?.deviceSecret || typeof pair.code !== "string" || !/^[A-Z0-9]{4}-?[A-Z0-9]{4}$/i.test(pair.code) || !pair.verifyUrl) {
    throw new PairError("Pairing response was incomplete.");
  }
  // Only the public code belongs in the browser or on screen.
  const url = new URL(pair.verifyUrl);
  if (!["http:", "https:"].includes(url.protocol)) throw new PairError("Invalid approval link.");
  return { code: pair.code, deviceSecret: pair.deviceSecret, verifyUrl: `${url.origin}/connect?code=${pair.code}` };
}

function hasBackgroundService() {
  const home = os.homedir();
  return existsSync(path.join(home, "Library/LaunchAgents/sh.commits.cli-agent.plist"))
    || existsSync(path.join(home, ".config/systemd/user/commits-sh-agent.service"));
}

async function pairDevice() {
  const { baseURL } = initial;
  const deadline = Date.now() + 60 * 60_000;
  // Flush the heading even when stdout is a pipe and the scan blocks Node.
  await new Promise(resolve => process.stdout.write("\nOn this machine\n", resolve));
  let preview;
  try {
    preview = previewUsage();
  } catch (error) {
    if (error.code === "ETIMEDOUT") preview = "  A long history. It is still being counted.";
  }
  console.log(preview ?? "  Could not read it yet.");

  // An outage must not discard the only secret that can collect an approval.
  // Only an explicit expiry rotates the code, without extending the deadline.
  let pair;
  let first = true;
  let retrying = false;
  function interrupted() {
    if (!retrying) console.log("Connection interrupted. Retrying with this code.");
    retrying = true;
  }
  while (Date.now() < deadline) {
    if (!pair) {
      try {
        pair = await requestPair(baseURL, deadline - Date.now());
      } catch (error) {
        if (Date.now() >= deadline) break;
        throw error;
      }
      if (Date.now() >= deadline) break;
      console.log(first
        ? "\nConnect GitHub to join the leaderboard. Open this page and approve:"
        : "\nThat code expired. Here is a new one:");
      console.log(`\n  ${pair.verifyUrl}\n\n  Pair code: ${pair.code}\n`);
      if (first) {
        console.log("Waiting for your approval. Nothing is shared before that. Control-C stops.");
        openBrowser(pair.verifyUrl);
        first = false;
      }
    }
    await delay(Math.min(2_000, deadline - Date.now()));
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    let poll;
    try {
      poll = await fetch(`${baseURL}/api/connect/pair?code=${encodeURIComponent(pair.code)}`, {
        headers: { "x-commits-device-secret": pair.deviceSecret, Accept: "application/json" },
        signal: AbortSignal.timeout(Math.min(15_000, remaining)),
        redirect: "error",
      });
    } catch { /* Network/timeout: keep this code and its private secret. */ }
    if (!poll || poll.status === 429 || poll.status >= 500) {
      await poll?.body?.cancel().catch(() => {});
      interrupted();
      continue;
    }
    if (!poll.ok) throw new PairError(`Pairing poll failed (HTTP ${poll.status}).`);
    let result;
    try {
      result = await poll.json();
    } catch (error) {
      if (error instanceof SyntaxError) throw new PairError("Pairing response was not valid JSON.");
      // The connection can drop or time out after headers arrive too.
      interrupted();
      continue;
    }
    if (!result || !["pending", "expired", "approved"].includes(result.status)) {
      throw new PairError("Pairing response was incomplete.");
    }
    retrying = false;
    if (result.status === "expired") pair = null;
    if (result.status === "approved") {
      if (typeof result.token !== "string" || !result.token || typeof result.login !== "string" || !/^[a-z0-9][a-z0-9-]{0,38}$/i.test(result.login)) {
        throw new PairError("Pairing response was incomplete.");
      }
      try {
        mkdirSync(CONFIG_DIR, { recursive: true, mode: 0o700 });
        clearHistoryMarks();
        // Before the connection itself: a collector that already runs may
        // report the moment it sees it, and that report brings the past days.
        writeFileSync(historyMark({ baseURL, token: result.token }), "", { mode: 0o600 });
        writeConfig({ version: 1, url: baseURL, login: result.login, token: result.token });
      } catch {
        throw new PairError("Could not save the connection. Check your home directory permissions and try again.");
      }
      console.log(`Connected as @${result.login}.`);
      if (process.env.COMMITS_SH_INSTALLING !== "1" && !hasBackgroundService()) {
        console.log("To start background updates, run the installer again:\n  curl -fsSL https://commits.sh/downloads/install-agent.sh | sh");
      }
      return;
    }
  }
  throw new PairError(NOT_CONNECTED);
}

function readConfig() {
  try {
    return JSON.parse(readFileSync(CONFIG_FILE, "utf8"));
  } catch {
    return null;
  }
}

function writeConfig(config) {
  mkdirSync(CONFIG_DIR, { recursive: true, mode: 0o700 });
  chmodSync(CONFIG_DIR, 0o700);
  const temporary = `${CONFIG_FILE}.${process.pid}.tmp`;
  writeFileSync(temporary, `${JSON.stringify(config, null, 2)}\n`, { mode: 0o600 });
  chmodSync(temporary, 0o600);
  renameSync(temporary, CONFIG_FILE);
}

function publisherId() {
  try {
    const existing = readFileSync(INSTALLATION_ID_FILE, "utf8").trim().toLowerCase();
    if (/^[a-f0-9]{8}-[a-f0-9-]{27}$/.test(existing)) return existing;
  } catch {
    // Create the non-secret installation identity below.
  }
  mkdirSync(CONFIG_DIR, { recursive: true, mode: 0o700 });
  chmodSync(CONFIG_DIR, 0o700);
  const created = randomUUID();
  const temporary = `${INSTALLATION_ID_FILE}.${process.pid}.tmp`;
  writeFileSync(temporary, `${created}\n`, { mode: 0o600 });
  chmodSync(temporary, 0o600);
  renameSync(temporary, INSTALLATION_ID_FILE);
  return created;
}

function printStatus() {
  if (existsSync(path.join(SYNC_LOCK, "recovery"))) {
    console.log("Sync recovery is in progress or was interrupted. If sync remains busy, stop CLI collectors before removing the sync-lock directory:");
    console.log(SYNC_LOCK);
  } else if (existsSync(SYNC_LOCK)) console.log("A collector holds the sync lock. A live scan is never interrupted by another agent.");
  const config = readConfig();
  if (!config?.login) {
    console.log("Not paired. Run: commits-sh-agent pair");
    return;
  }
  console.log(`Paired as @${config.login}`);
  console.log(`Endpoint: ${config.url ?? "https://commits.sh"}`);
  console.log(`Credential: ${CONFIG_FILE} (token hidden)`);
}

function openBrowser(url) {
  const command = process.platform === "darwin" ? "open" : process.platform === "win32" ? "cmd" : "xdg-open";
  const arguments_ = process.platform === "win32" ? ["/c", "start", "", url] : [url];
  try {
    const child = spawn(command, arguments_, { detached: true, stdio: "ignore" });
    child.on("error", () => { /* Keep polling: the printed URL works on another machine. */ });
    child.unref();
  } catch {
    // The printed URL remains the fallback on headless machines.
  }
}

function delay(milliseconds) {
  return new Promise((resolve) => setTimeout(resolve, milliseconds));
}

function safeLabel(value, max = 120) {
  if (typeof value !== "string") return "";
  const cleaned = value.trim().slice(0, max);
  if (!cleaned || /[@\\]|(?:^|\s)\/\S+|Bearer\s/i.test(cleaned)) return "";
  return cleaned;
}

const ISO_UTC_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?Z$/;

function finiteNumber(value) {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function sanitizeLimitWindow(window) {
  if (!window || typeof window !== "object") return null;
  const label = safeLabel(window.label);
  if (!label) return null;
  const entry = { label };
  const name = safeLabel(window.name, 64);
  if (name) entry.name = name;
  for (const key of [
    "utilizationPercent",
    "remainingPercent",
    "resetsInSeconds",
    "windowLocalTokens",
    "windowLocalCostUsd",
    "estimatedRemainingTokens",
    "estimatedRemainingCostUsd",
  ]) {
    const number = finiteNumber(window[key]);
    if (number !== undefined) entry[key] = number;
  }
  const resetsAt = typeof window.resetsAt === "string" ? window.resetsAt.trim() : "";
  if (ISO_UTC_RE.test(resetsAt)) entry.resetsAt = resetsAt;
  return entry;
}

function collectPlanLimits() {
  const home = os.homedir();
  const runs = scannerRuns(["limits", "--json", "--offline"]).filter(run => run.kind === "turbotokens");
  for (const run of runs) {
    try {
      const output = execFileSync(run.command, run.args, {
        timeout: 15_000,
        encoding: "utf8",
        maxBuffer: 4 * 1024 * 1024,
        stdio: ["ignore", "pipe", "ignore"],
        env: scannerEnv(run.kind, home),
      });
      const document = JSON.parse(output);
      if (!Array.isArray(document?.agents)) continue;
      const agents = [];
      for (const row of document.agents.slice(0, 16)) {
        const agent = safeLabel(row?.agent, 48);
        if (!agent) continue;
        const plan = safeLabel(row?.plan, 64) || null;
        const windows = Array.isArray(row?.windows)
          ? row.windows.slice(0, 12).map(sanitizeLimitWindow).filter(Boolean)
          : [];
        agents.push({
          agent,
          ok: Boolean(row?.ok),
          plan,
          windows,
        });
      }
      return { source: "turbotokens", observedAt: new Date().toISOString(), agents };
    } catch {
      // Try the next installed turbotokens binary.
    }
  }
  return null;
}

function printHelp() {
  console.log(`commits-sh-agent ${VERSION}

Usage:
  commits-sh-agent pair                 Pair this machine in your browser
  commits-sh-agent run [--watch]        Upload aggregate usage once or continuously
  commits-sh-agent collect              Print aggregate totals locally; uploads nothing
  commits-sh-agent limits               Print local AI plan windows; uploads nothing
  commits-sh-agent capture-env          Save scanner locations for background sync
  commits-sh-agent status               Show pairing state (never prints the token)
  commits-sh-agent logout               Remove this machine's local credential

Environment:
  CM_URL              Endpoint (default https://commits.sh)
  CM_TOKENS_FILE      Optional path to a profile-pipeline tokens.json
  CM_TOKEN/CM_HANDLE  Non-interactive credentials for managed environments`);
}

if (command === "pair") {
  process.once("SIGINT", () => {
    console.error(NOT_CONNECTED);
    process.exit(130);
  });
  try {
    await pairDevice();
  } catch (error) {
    console.error(error instanceof PairError ? error.message : "Could not connect. Check your connection and run the same command again.");
    process.exit(1);
  }
  process.exit(0);
}

process.on("SIGTERM", () => { stopping = true; });
process.on("SIGINT", () => { stopping = true; });
if (command === "collect") {
  // A deliberately narrow MCP/CLI surface: never return raw scanner documents,
  // local paths, project names, model strings or credentials.
  const reading = ccusageSource.collect();
  if (!reading || !Number.isSafeInteger(reading.tokens.total) || reading.tokens.total < 0) {
    console.error("No supported local usage found. Run ~/.local/share/commits-sh/turbotokens doctor to check log coverage.");
    process.exitCode = 1;
  } else {
    const totals = Object.fromEntries(Object.entries(reading.tokens).filter(([, value]) => finiteNumber(value) !== undefined));
    console.log(JSON.stringify({
      source: ccusageSource.name,
      observedAt: new Date().toISOString(),
      totals,
      ...(reading.costIsPartial ? { costIsPartial: true } : {}),
    }));
  }
} else if (command === "limits") {
  const reading = collectPlanLimits();
  if (!reading) {
    console.error("Plan limits are unavailable. Run ~/.local/share/commits-sh/turbotokens limits to check provider status.");
    process.exitCode = 1;
  } else {
    console.log(JSON.stringify(reading));
  }
} else {
  await runLoop();
}
