#!/usr/bin/env node
// The one-command setup is also importable for tests; imports never install.
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { realpathSync } from "node:fs";
import { access, chmod, copyFile, lstat, mkdir, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { isDeepStrictEqual, promisify, stripVTControlCharacters } from "node:util";

const exec = promisify(execFile);
export const TURBO_VERSION = "1.6.2";
// The Mac app and terminal installer use the same release. Check these hashes against SHA256SUMS.
// https://github.com/commits-sh/turbotokens/releases/tag/v1.6.2
export const TURBO_ARCHIVES = {
  "darwin-arm64": ["macos-arm64", "cd6fcd70a7c553bfb0a8cb31b422a17695627430c0a266b954779e196bc669bd"],
  "darwin-x64": ["macos-x64", "6b4349dd7ca30a202a6533dbda18095b07a4c6857dbf00cb0bb6c7e38ecac64d"],
  "linux-arm64": ["linux-arm64", "f1978fb014bc6f7971e8f2fc93f753c9cf43750319f56ab78e4a38b4e3e7a126"],
  "linux-x64": ["linux-x64", "c9ce4f0aa072ac79585d6a18be65384b86701f4aaa1d57fe1d6bfb9bc6e46849"],
};
const exists = async file => { try { await access(file); return true; } catch { return false; } };
const object = value => value !== null && typeof value === "object" && !Array.isArray(value);

export function setupOrigin(value) {
  const url = new URL(value);
  if ((url.protocol !== "https:" && !(url.protocol === "http:" && ["localhost", "127.0.0.1"].includes(url.hostname))) || url.username || url.password || url.pathname !== "/" || url.search || url.hash) throw Error("Setup requires an HTTPS origin (localhost is allowed for development).");
  return url.origin;
}

export function mergeMcpConfig(current, desired) {
  if (!object(current) || (current.mcpServers !== undefined && !object(current.mcpServers))) throw Error("Existing MCP configuration is not a JSON object; it was left untouched.");
  const servers = { ...(current.mcpServers ?? {}) };
  for (const [name, config] of Object.entries(desired)) {
    if (Object.hasOwn(servers, name) && !isDeepStrictEqual(servers[name], config)) throw Error(`An existing ${name} server has a different configuration; it was left untouched.`);
    servers[name] = config;
  }
  return { ...current, mcpServers: servers };
}

async function writeJsonMcpConfig(file, desired, label) {
  let original = null;
  let stat = null;
  try { stat = await lstat(file); } catch (error) { if (error.code !== "ENOENT") throw error; }
  if (stat) {
    if (stat.isSymbolicLink()) throw Error(`${label} MCP config is a symlink; configure it manually.`);
    original = await readFile(file, "utf8");
  }
  const next = `${JSON.stringify(mergeMcpConfig(original === null ? {} : JSON.parse(original), desired), null, 2)}\n`;
  if (next === original) return;
  if (original !== null) await copyFile(file, `${file}.commits-backup-${Date.now()}`);
  const temp = `${file}.${process.pid}.tmp`;
  await writeFile(temp, next, { mode: 0o600, flag: "wx" });
  await rename(temp, file);
}

// A matching name alone is not proof that a client points at our servers.
// Both Claude and Codex print labeled fields for `mcp get`.
function matchesServer(output, config) {
  const fields = new Map();
  for (const line of stripVTControlCharacters(output).split("\n")) {
    const match = line.match(/^\s*(url|command|args|enabled):\s*(.*?)\s*$/i);
    if (match) fields.set(match[1].toLowerCase(), match[2]);
  }
  if (fields.get("enabled") === "false") return false;
  return config.url
    ? fields.get("url") === config.url
    : fields.get("command") === config.command && fields.get("args") === config.args[0];
}

function listedServer(list, name, config) {
  // A name mentioned in another server's command or an ambiguous list
  // must never count as a verified installation.
  const mentioned = new RegExp(`(?:^|\\s)${name}(?=[:\\s]|$)`, "i");
  const rows = stripVTControlCharacters(list).split("\n").filter(line => mentioned.test(line));
  if (!rows.length) return null;
  const row = rows[0].trim().match(/^(\S+?)[:]?\s+(http|stdio)\s+(.+)$/i);
  if (rows.length !== 1 || !row || row[1] !== name) return "needs manual setup";
  const matches = config.url
    ? row[2].toLowerCase() === "http" && row[3] === config.url
    : row[2].toLowerCase() === "stdio" && row[3] === `${config.command} ${config.args[0]}`;
  return matches ? "existing" : "needs manual setup";
}

export async function configureMcp({ home, origin, mcpPath, run = exec, node = process.execPath }) {
  const desired = { "commits-sh": { url: `${origin}/api/mcp` }, "commits-sh-usage": { command: node, args: [mcpPath] } };
  const geminiDesired = { "commits-sh": { httpUrl: `${origin}/api/mcp` }, "commits-sh-usage": { command: node, args: [mcpPath] } };
  const results = [];
  for (const agent of ["claude", "codex"]) {
    try { await run(agent, ["--version"], { timeout: 10_000 }); } catch { results.push({ agent, status: "unavailable" }); continue; }
    for (const [name, config] of Object.entries(desired)) {
      try {
        // Client-native commands preserve unrelated servers and config syntax.
        // Never replace an existing named server, even when it points elsewhere.
        let current;
        try { current = (await run(agent, ["mcp", "get", name], { timeout: 10_000 }))?.stdout ?? ""; }
        catch (error) {
          if (!/No MCP server (?:named|found)|No server named/i.test(`${error.stdout ?? ""}\n${error.stderr ?? ""}`)) throw Error("Could not establish whether the server is already configured.");
        }
        if (current !== undefined) {
          results.push({ agent, name, status: matchesServer(current, config) ? "existing" : "needs manual setup" });
          continue;
        }
        const args = agent === "claude"
          ? config.url ? ["mcp", "add", "--scope", "user", "--transport", "http", name, config.url] : ["mcp", "add", "--scope", "user", name, "--", node, mcpPath]
          : config.url ? ["mcp", "add", name, "--url", config.url] : ["mcp", "add", name, "--", node, mcpPath];
        await run(agent, args, { timeout: 15_000 });
        results.push({ agent, name, status: "added" });
      } catch { results.push({ agent, name, status: "needs manual setup" }); }
    }
  }
  let agyListed = null;
  try {
    const out = await run("agy", ["mcp", "list"], { timeout: 10_000 });
    agyListed = `${out?.stdout ?? ""}\n${out?.stderr ?? ""}`;
  } catch { agyListed = null; }
  if (agyListed !== null) {
    for (const [name, config] of Object.entries(desired)) {
      try {
        const status = listedServer(agyListed, name, config);
        if (status) {
          results.push({ agent: "agy", name, status });
          continue;
        }
        const args = config.url
          ? ["mcp", "add", "--type", "http", name, config.url]
          : ["mcp", "add", name, "--", node, mcpPath];
        await run("agy", args, { timeout: 15_000 });
        results.push({ agent: "agy", name, status: "added" });
      } catch { results.push({ agent: "agy", name, status: "needs manual setup" }); }
    }
  } else if (await exists(path.join(home, ".gemini", "antigravity-cli")) || await exists(path.join(home, ".gemini", "config"))) {
    try {
      const agyConfigDir = path.join(home, ".gemini", "config");
      await mkdir(agyConfigDir, { recursive: true, mode: 0o700 });
      await writeJsonMcpConfig(path.join(agyConfigDir, "mcp_config.json"), desired, "Antigravity");
      results.push({ agent: "agy", status: "configured" });
    } catch { results.push({ agent: "agy", status: "needs manual setup" }); }
  }
  const geminiSettings = path.join(home, ".gemini", "settings.json");
  let hasGeminiCli = false;
  if (!(await exists(geminiSettings))) {
    try { await run("gemini", ["--version"], { timeout: 10_000 }); hasGeminiCli = true; } catch { hasGeminiCli = false; }
  }
  if (hasGeminiCli || await exists(geminiSettings)) {
    try {
      await mkdir(path.join(home, ".gemini"), { recursive: true, mode: 0o700 });
      await writeJsonMcpConfig(geminiSettings, geminiDesired, "Gemini CLI");
      results.push({ agent: "gemini", status: "configured" });
    } catch { results.push({ agent: "gemini", status: "needs manual setup" }); }
  }
  if (await exists(path.join(home, ".cursor"))) {
    try { await writeJsonMcpConfig(path.join(home, ".cursor", "mcp.json"), desired, "Cursor"); results.push({ agent: "cursor", status: "configured" }); }
    catch { results.push({ agent: "cursor", status: "needs manual setup" }); }
  }
  return results;
}

export function clientSummary(results) {
  const names = { claude: "Claude Code", codex: "Codex", cursor: "Cursor", agy: "Antigravity", gemini: "Gemini CLI" };
  const ready = [], manual = [];
  for (const [agent, label] of Object.entries(names)) {
    const rows = results.filter(row => row.agent === agent && row.status !== "unavailable");
    if (!rows.length) continue;
    const complete = rows.some(row => row.status === "configured") ||
      ["commits-sh", "commits-sh-usage"].every(name =>
        rows.some(row => row.name === name && ["added", "existing"].includes(row.status)));
    (complete ? ready : manual).push(label);
  }
  const list = new Intl.ListFormat("en");
  const lines = [];
  if (ready.length) lines.push(`Added to ${list.format(ready)}. Restart ${ready.length === 1 ? "it" : "them"} to use it.`);
  if (manual.length) lines.push(`${list.format(manual)} ${manual.length === 1 ? "needs" : "need"} a manual step: https://commits.sh/api-docs#mcp`);
  return lines;
}

async function download(url, maxBytes = 4_000_000) {
  const response = await fetch(url, { signal: AbortSignal.timeout(60_000) });
  if (!response.ok || !response.body) throw Error(`Download failed (HTTP ${response.status}).`);
  if (new URL(response.url).protocol !== "https:" && new URL(url).protocol === "https:") throw Error("Refusing an insecure download redirect.");
  const chunks = []; let length = 0;
  for await (const chunk of response.body) {
    length += chunk.length;
    if (length > maxBytes) throw Error("Download exceeded its size limit.");
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

export function verifyDownload(bytes, digest) {
  if (!/^[a-f0-9]{64}$/i.test(digest) || createHash("sha256").update(bytes).digest("hex") !== digest.toLowerCase()) throw Error("Download checksum verification failed.");
}

async function siteFile(origin, name, destination) {
  let bytes;
  for (const suffix of ["", `?refresh=${Date.now()}`]) {
    bytes = await download(`${origin}/downloads/${name}${suffix}`);
    const checksum = (await download(`${origin}/downloads/${name}.sha256${suffix}`, 1024)).toString("utf8").trim().split(/\s+/)[0];
    try {
      verifyDownload(bytes, checksum);
      break;
    } catch (error) {
      if (suffix) throw error;
    }
  }
  const temp = `${destination}.${process.pid}.tmp`;
  await writeFile(temp, bytes, { mode: 0o700, flag: "wx" });
  await rename(temp, destination);
}

export async function setup() {
  if (Number(process.versions.node.split(".")[0]) < 20) throw Error("Node.js 20 or newer is required.");
  const archive = TURBO_ARCHIVES[`${process.platform}-${process.arch}`];
  if (!archive) throw Error("This command supports macOS and Linux on ARM64 and x64. Windows setup is not available yet.");
  const origin = setupOrigin(process.env.COMMITS_SH_URL ?? "https://commits.sh");
  const home = os.homedir();
  const share = path.join(home, ".local", "share", "commits-sh");
  await mkdir(share, { recursive: true, mode: 0o700 });
  console.log("Setting up commits.sh. Prompts and code stay on this machine.");
  const scratch = await mkdtemp(path.join(os.tmpdir(), "commits-setup-"));
  try {
    const [platform, digest] = archive;
    const bytes = await download(`https://github.com/commits-sh/turbotokens/releases/download/v${TURBO_VERSION}/turbotokens-${platform}.tar.gz`, 100_000_000);
    verifyDownload(bytes, digest);
    const tar = path.join(scratch, "turbo.tar.gz");
    await writeFile(tar, bytes);
    await exec("tar", ["-xzf", tar, "-C", scratch], { timeout: 20_000 });
    const binary = path.join(scratch, "turbotokens");
    await chmod(binary, 0o700);
    const stagedBinary = path.join(share, `turbotokens.${process.pid}.tmp`);
    await copyFile(binary, stagedBinary);
    await rename(stagedBinary, path.join(share, "turbotokens"));
    await copyFile(path.join(scratch, "LICENSE"), path.join(share, "TURBOTOKENS_LICENSE"));
    const mcpPath = path.join(share, "commits-sh-mcp.mjs");
    await siteFile(origin, "commits-sh-mcp.mjs", mcpPath);
    const installer = path.join(scratch, "install-agent.sh");
    await siteFile(origin, "install-agent.sh", installer);
    // Inherit the terminal so pairing stays interactive even with piped stdin.
    // Older installers ignore fd 3 and print their own ending as usual.
    const child = spawn("sh", [installer], {
      env: { ...process.env, COMMITS_SH_URL: origin, CM_URL: origin, COMMITS_SH_DEFER_LINKS: "1", COMMITS_SH_INSTALLING: "1" },
      stdio: ["ignore", "inherit", "inherit", "pipe"],
    });
    let links = "";
    child.stdio[3].setEncoding("utf8").on("data", chunk => { links += chunk; });
    // Control-C goes to the whole foreground group. Let pair print the only
    // cancellation message, then propagate its status and clean up scratch.
    const onInterrupt = () => child.kill("SIGINT");
    process.on("SIGINT", onInterrupt);
    try {
      const status = await new Promise((resolve, reject) => {
        child.once("error", reject);
        child.once("close", (code, signal) => resolve(code ?? (signal === "SIGINT" ? 130 : 1)));
      });
      if (status !== 0) {
        process.exitCode = status;
        return;
      }
    } finally {
      process.off("SIGINT", onInterrupt);
    }
    const clients = await configureMcp({ home, origin, mcpPath });
    for (const line of clientSummary(clients)) console.log(line);
    process.stdout.write(links);
  } finally { await rm(scratch, { recursive: true, force: true }); }
}

/** True when node was asked to run this file. Compares real paths: on macOS
 * `mktemp -d` returns /var/folders/…, a symlink to /private/var/…, and the
 * module URL resolves through it, so a plain path comparison never matched and
 * join.sh exited 0 having installed nothing. */
export function isEntryScript(argv1, moduleUrl) {
  if (!argv1) return false;
  try { return realpathSync(path.resolve(argv1)) === realpathSync(fileURLToPath(moduleUrl)); } catch { return false; }
}

if (isEntryScript(process.argv[1], import.meta.url)) {
  setup().catch(error => {
    const message = error.code ? "Could not finish setup. Check your connection and home directory permissions." : error.message.split("\n")[0];
    console.error(`commits.sh setup: ${message}`);
    process.exitCode = 1;
  });
}
