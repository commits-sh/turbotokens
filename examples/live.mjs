#!/usr/bin/env node
// One current UTC snapshot per machine and agent. Requires stream --totals.
// Uses only Node built-ins. Pass named SSH hosts you already trust and use.
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { FRESH_MS, combine, devices, readInsights, readTotals, sourceInsights, uncertainTokens } from "./live-insights.mjs";

const USAGE = `Usage: node examples/live.mjs [--json | --web] [--once] [--no-cost] [--insights] AGENT [HOST:AGENT ...]

Examples:
  node examples/live.mjs --demo
  node examples/live.mjs claude codex
  node examples/live.mjs --web claude codex
  node examples/live.mjs --web --insights claude codex buildbox:codex
  node examples/live.mjs --once --json claude buildbox:codex

--demo opens a synthetic snapshot without running any readers. Add --json to print it.
--insights includes model names, recent windows and device totals. Each reader must
support stream --insights. Omit the flag for the v1.3.0 totals feed.

Agents: claude, codex, gemini, grok, grokbot, openrouter, muse, hermes, t3code, antigravity
Hosts must be SSH aliases with known host keys and non-interactive authentication.
All clocks must agree. Use a single name per machine and separate histories.`;
const STARTUP_MS = 30_000;
const dateAt = ms => new Date(ms).toISOString().slice(0, 10);

export function parseSources(args) {
  if (!args.length) throw Error(USAGE);
  const seen = new Set();
  return args.map(arg => {
    const match = /^(?:([A-Za-z0-9][A-Za-z0-9._-]*):)?(claude|codex|gemini|grok|grokbot|openrouter|muse|hermes|t3code|antigravity)$/.exec(arg);
    if (!match) throw Error("Expected AGENT or HOST:AGENT. Use --help to see supported names.");
    const [,host,agent] = match;
    if (host && /^(?:local(?:host)?\.?$|127(?:\.|$))/i.test(host))
      throw Error("For this machine, specify the agent without a host.");
    const id = (host || "local") + ":" + agent;
    if (seen.has(id.toLowerCase())) throw Error("Duplicate source " + id);
    const machine = (host || "local").toLowerCase() + ":";
    const overlaps = agent === "t3code" ? ["claude", "codex"]
      : agent === "codex" || agent === "claude" ? ["t3code"] : [];
    if (overlaps.some(name => seen.has(machine + name)))
      throw Error("T3-linked sessions are included in Claude Code and Codex. Choose one view per host.");
    seen.add(id.toLowerCase());
    return {id, host, agent};
  });
}

export function invocation(source, noCost, executable = "turbotokens", insights = false) {
  const args = ["stream",insights ? "--insights" : "--totals","--offline","--agent",source.agent,"--timezone","UTC"];
  if (noCost) args.push("--no-cost");
  // The remote command contains only fixed options and a validated agent ID.
  // Never pass local paths, secrets, or arbitrary strings to the remote shell.
  return source.host
    ? ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
      "-o", "ConnectTimeout=10", source.host, "turbotokens", ...args]
    : [executable, ...args];
}

export function accept(source, sample, {insights = false,noCost = false} = {}) {
  const at = Date.parse(sample?.observedAt);
  if (sample?.type !== "totals" || sample.agent !== source.agent || !Number.isFinite(at)
    || sample.date !== dateAt(at) || !Number.isFinite(sample.tokensPerMinute) || sample.tokensPerMinute < 0)
    throw Error("Invalid totals. Use a Turbo Tokens build that supports stream --totals.");
  if (source.at > at) return false;
  const last = {date:sample.date,observedAt:new Date(at).toISOString(),...readTotals(sample,noCost),
    tokensPerMinute:sample.tokensPerMinute};
  if (insights) last.insights = readInsights(sample.insights,last,at);
  // A replayed line or a heartbeat must never increment a counter.
  source.at = at;
  source.last = last;
  source.waitingSince = null;
  return true;
}

export function snapshot(sources, now = Date.now(), {insights = false,byDevice = insights} = {}) {
  const date = dateAt(now);
  const rows = sources.map(({id,at,last,closed,waitingSince}) => {
    const today = last?.date === date;
    const fresh = today && Math.abs(now - at) < FRESH_MS;
    const status = closed ? "offline" : !last || waitingSince != null ? "waiting" : fresh ? "live" : "stale";
    const row = {id,status,observedAt:last?.observedAt ?? null};
    if (today) {
      Object.assign(row,readTotals(last));
      if (status === "live") row.tokensPerMinute = last.tokensPerMinute;
      if (insights) row.insights = sourceInsights(row,last.insights,now);
    }
    return row;
  });
  const {complete,...summary} = combine(rows,insights);
  const report = {date,complete,sources:rows,...summary};
  if (byDevice) report.devices = devices(rows,insights);
  return report;
}

export function nextPublishAt(sources, report, now) {
  let next = Date.parse(report.date + "T00:00:00Z") + 86400000;
  for (const [i,source] of sources.entries()) {
    if (source.closed) continue;
    const expiry = source.waitingSince != null ? source.waitingSince + STARTUP_MS : source.at + FRESH_MS;
    if (expiry > now) next = Math.min(next,expiry);
    // Keep the same strict boundary as snapshot when a remote clock runs ahead.
    const freshFrom = source.at - FRESH_MS + 1;
    if (source.waitingSince == null && freshFrom > now) next = Math.min(next,freshFrom);
    const activity = report.sources[i].insights?.lastActivityInWindowAt;
    if (activity == null) continue;
    // Only live readers expose activity. Allow for clock skew and the
    // inclusive 90-second activity window, which can end before the next heartbeat.
    const last = Date.parse(activity);
    const change = last > now ? last : last + FRESH_MS + 1;
    if (change > now) next = Math.min(next,change);
  }
  return next;
}

// Keep a retry tied to the original command. A tab never supplies a source,
// host or argument, and another tab may already have fixed the connection.
export function retryable(sources, report, now) {
  return sources.filter((source,i) => {
    const status = report.sources[i].status;
    return status === "offline" || status === "stale" ||
      (status === "waiting" && source.waitingSince != null && now - source.waitingSince >= STARTUP_MS);
  });
}

// Exercise the same parser and grouping as a running monitor. These four
// recorded startup frames come from synthetic logs. No terminal is launched.
export function demoReport(noCost = false) {
  const fixture = JSON.parse(readFileSync(new URL("./fixtures/live-insights.json",import.meta.url),"utf8"));
  const sources = parseSources(fixture.map(({host,sample})=>host+":"+sample.agent));
  const at = Date.parse(fixture[0].sample.observedAt);
  sources.forEach((source,i)=>accept(source,fixture[i].sample,{insights:true,noCost}));
  const report = snapshot(sources,at,{insights:true});
  report.demo = true;
  for (const item of [...report.sources,...report.devices]) item.status = "sample";
  return {at,report};
}

function line(report) {
  const fmt = n => n == null ? "—" : Math.round(n).toLocaleString("en-US");
  const tokens = n => fmt(n)+(n===1?" token":" tokens");
  const rate = item => fmt(item.tokensPerMinute) + " tok/min";
  function price(item) {
    if (item.cost == null) return "";
    const missing = uncertainTokens(item);
    const issues = [];
    if (missing) issues.push(tokens(missing)+" free or unpriced");
    if (item.unpricedRows) issues.push(fmt(item.unpricedRows)+" missing charge"+(item.unpricedRows===1?"":"s"));
    const cost = !item.cost && issues.length ? "—" : item.cost > 0 && item.cost < .01 ? "<$0.01" : "~$"+item.cost.toFixed(2);
    return "  "+cost+(issues.length ? "  ("+issues.join(", ")+")" : "");
  }
  const title = report.date + " UTC  " + (report.complete ? "live" : "partial") + "  "
    + tokens(report.totalTokens) + "  " + rate(report) + price(report);
  const details = report.sources.map(row =>
    [row.id.padEnd(24),row.status.padEnd(8),fmt(row.totalTokens).padStart(14),rate(row).padStart(19),price(row)].join(" "));
  const extra = report.insights;
  if (extra?.last60s) {
    details.push(`Last 60s  ${tokens(extra.last60s.totalTokens)}  ${extra.outputTokensPerSecond60s.toFixed(1)} output/s  ·  Last 5m  ${tokens(extra.last300s.totalTokens)}`);
  }
  if (extra?.modelsToday?.length || extra?.unattributedModelTokensToday || extra?.unattributedModelCostToday) {
    details.push("Models today · UTC",...extra.modelsToday.map(m=>m.model+"  "+fmt(m.totalTokens)+price(m)));
    if (extra.unattributedModelTokensToday || extra.unattributedModelCostToday)
      details.push("Unattributed  "+fmt(extra.unattributedModelTokensToday)+price({cost:extra.unattributedModelCostToday}));
  }
  return [title,...details].join("\n");
}

async function run(argv) {
  if (argv.includes("--help")) return console.log(USAGE);
  const flags = new Set(["--once","--no-cost","--json","--web","--insights","--demo"]);
  const names = argv.filter(arg=>!flags.has(arg));
  const demo = argv.includes("--demo");
  const web = argv.includes("--web") || (demo && !argv.includes("--json"));
  const options = {insights:demo || argv.includes("--insights"),noCost:argv.includes("--no-cost")};
  options.byDevice = web || options.insights;
  if (demo && (names.length || argv.includes("--once"))) throw Error("Use --demo alone or with --json or --no-cost.");
  const sources = demo ? [] : parseSources(names);
  const once = argv.includes("--once");
  const json = argv.includes("--json") || !process.stdout.isTTY;
  const example = demo ? demoReport(options.noCost) : null;
  let monitor;
  if (web) {
    if (once || argv.includes("--json")) throw Error("Use --web without --once or --json.");
    const {startMonitor} = await import("./monitor.mjs");
    monitor = await startMonitor(demo ? {} : {retry});
    console.error("Open " + monitor.url + " in a local browser. Keep this URL private. Ctrl-C stops the monitor.");
  }
  if (demo) {
    const {report,at} = example;
    if (!monitor) return console.log(JSON.stringify(report));
    monitor.publish(report,at);
    process.once("SIGINT",()=>monitor.close());
    process.once("SIGTERM",()=>monitor.close());
    return;
  }
  let timer, stopped = false;
  const stop = code => {
    if (stopped) return;
    stopped = true;
    clearTimeout(timer);
    clearTimeout(startup);
    monitor?.close();
    for (const item of sources) item.child?.kill();
    process.exitCode = code;
  };
  function publish() {
    if (stopped) return;
    const now = Date.now();
    const report = snapshot(sources,now,options);
    if (once && sources.some(source=>!source.last && !source.closed)) return;
    if (monitor) {
      report.retryable = retryable(sources,report,now).length;
      monitor.publish(report,now);
    }
    else if (json) console.log(JSON.stringify(report));
    else console.log((once ? "" : "\x1b[2J\x1b[H") + line(report));
    if (once || (!monitor && sources.every(source=>source.closed))) return stop(report.complete ? 0 : 1);
    // Only wake at a state boundary. Reading and retrying never use a polling loop.
    clearTimeout(timer);
    timer = setTimeout(publish, nextPublishAt(sources,report,now) - now);
  }
  const startup = setTimeout(() => {
    for (const item of sources) {
      if (!item.last && !item.closed) console.error(item.id + " is still waiting for its first snapshot");
    }
    if (once) {
      for (const item of sources) if (!item.last) item.closed = true;
      publish();
    }
  }, STARTUP_MS);
  process.once("SIGINT", ()=>stop(130));
  process.once("SIGTERM", ()=>stop(143));
  process.stdout.on("error", error => stop(error.code === "EPIPE" ? 0 : 1));
  function retry() {
    if (stopped) return;
    const now = Date.now();
    for (const source of retryable(sources,snapshot(sources,now),now)) start(source);
    publish();
  }
  function start(source) {
    const previous = source.child;
    // Keep today's totals until the replacement reader reports. Never reuse
    // its predecessor's rate, including if the remote clock was corrected.
    source.closed = false;
    source.waitingSince = Date.now();
    source.at = undefined;
    const [bin,...args] = invocation(source,options.noCost,process.env.TURBOTOKENS_BIN,options.insights);
    const child = source.child = spawn(bin,args,{stdio:["ignore","pipe","inherit"]});
    if (previous && previous.exitCode == null && previous.signalCode == null) previous.kill();
    const inactive = () => source.child !== child || source.closed || stopped;
    const end = reason => {
      if (inactive()) return;
      source.closed = true;
      console.error(source.id + " offline. " + reason);
      if (options.insights && !source.last)
        console.error("Check that this reader supports stream --insights. For v1.3.0, omit --insights.");
      publish();
    };
    child.on("error", e=>end(e.message));
    child.on("close", code=>end("Stream exited with " + code));
    const reader = createInterface({input:child.stdout,crlfDelay:Infinity});
    reader.on("line", raw => {
      if (inactive()) return;
      const {last,at,waitingSince} = source;
      try {
        const sample = JSON.parse(raw);
        if (accept(source,sample,options)) publish();
      } catch (error) {
        // A group can overflow even if each source is a valid safe integer.
        // Keep the previous reading so marking this source offline still works.
        Object.assign(source,{last,at,waitingSince});
        child.kill();
        end(error instanceof SyntaxError ? "Expected NDJSON." : error.message);
      }
    });
  }
  for (const source of sources) start(source);
  if (monitor) publish();
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try { await run(process.argv.slice(2)); }
  catch (error) { console.error(error.message); process.exitCode = 1; }
}
