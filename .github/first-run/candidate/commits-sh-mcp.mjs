#!/usr/bin/env node
// Local, dependency-free MCP stdio transport. Only aggregate usage crosses
// this boundary. Public GitHub/Cursor tools live on the separate HTTP server.
import { execFile } from "node:child_process";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const exec = promisify(execFile);
const collector = fileURLToPath(new URL("./commits-sh-agent.mjs", import.meta.url));
const tools = [
  { name: "get_local_usage", description: "Read aggregate token counts from supported local coding-agent logs with Turbo Tokens. Uploads nothing. Missing or deleted logs cannot be recovered.", inputSchema: { type: "object", properties: {}, additionalProperties: false }, annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false } },
  { name: "get_plan_limits", description: "Read local AI subscription quota windows (remaining %, reset time, and estimated capacity where supported) across Antigravity, Gemini CLI, Claude, and Codex with Turbo Tokens. Uploads nothing.", inputSchema: { type: "object", properties: {}, additionalProperties: false }, annotations: { readOnlyHint: true, destructiveHint: false, openWorldHint: false } },
  { name: "sync_usage", description: "Publish aggregate usage to the paired commits.sh profile and leaderboard. Requires prior browser approval. Never uploads prompts, code, project names or log contents. The installed background collector also syncs automatically.", inputSchema: { type: "object", properties: {}, additionalProperties: false }, annotations: { readOnlyHint: false, destructiveHint: false, idempotentHint: true, openWorldHint: true } },
];
const reply = (id, result) => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`);
const error = (id, code, message) => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, error: { code, message } })}\n`);
let pending = null;

async function handle(message) {
  if (!message || message.jsonrpc !== "2.0" || typeof message.method !== "string") return error(message?.id ?? null, -32600, "Invalid request");
  if (message.id === undefined) return; // initialized/cancelled notifications
  const { id, method, params } = message;
  if (method === "initialize") return reply(id, { protocolVersion: ["2024-11-05", "2025-03-26", "2025-06-18"].includes(params?.protocolVersion) ? params.protocolVersion : "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "commits-sh-usage", version: "0.1.0" } });
  if (method === "ping") return reply(id, {});
  if (method === "tools/list") return reply(id, { tools });
  if (method !== "tools/call") return error(id, -32601, "Method not found");
  if (!tools.some(tool => tool.name === params?.name) || (params.arguments != null && (typeof params.arguments !== "object" || Array.isArray(params.arguments) || Object.keys(params.arguments).length))) return error(id, -32602, "Expected a supported tool with no arguments");
  if (pending) return reply(id, { isError: true, content: [{ type: "text", text: "A usage scan is already running. Try again when it finishes." }] });
  const name = params.name;
  const subcommand = name === "get_local_usage" ? "collect" : name === "get_plan_limits" ? "limits" : "run";
  pending = exec(process.execPath, [collector, subcommand], { timeout: name === "get_plan_limits" ? 45_000 : 330_000, killSignal: "SIGKILL", maxBuffer: 64_000, windowsHide: true });
  try {
    const { stdout } = await pending;
    // Both collect and limits return only allowlisted fields without local paths or secrets.
    const text = name === "sync_usage" ? "Aggregate usage accepted by commits.sh. Your profile and leaderboard refresh automatically." : JSON.stringify(JSON.parse(stdout));
    reply(id, { content: [{ type: "text", text }] });
  } catch (failure) {
    // Child stderr may contain filesystem paths. Keep it out of agent context.
    const text = failure.code === 2 ? "Pair this machine first by running ~/.local/bin/commits-sh-agent pair in your terminal."
      : failure.code === 3 ? "The Mac app already owns sharing on this machine. It will publish usage automatically."
        : failure.code === 4 ? "Another collector is already syncing, or an interrupted recovery holds the sync lock. No additional sync was performed. Run ~/.local/bin/commits-sh-agent status if it stays busy."
        : name === "get_plan_limits" ? "Plan limits could not be read. Run ~/.local/share/commits-sh/turbotokens limits in your terminal."
        : "Usage could not be read or synced. Run ~/.local/bin/commits-sh-agent status and ~/.local/share/commits-sh/turbotokens doctor in your terminal. No successful sync is claimed.";
    reply(id, { isError: true, content: [{ type: "text", text }] });
  } finally { pending = null; }
}

const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on("line", line => {
  if (Buffer.byteLength(line) > 64_000) return error(null, -32600, "Request too large");
  try { void handle(JSON.parse(line)).catch(() => error(null, -32603, "Request failed")); } catch { error(null, -32700, "Invalid JSON"); }
});
