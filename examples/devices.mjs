#!/usr/bin/env node
// Collect one bounded daily report per machine. Only aggregates leave each host.
import { execFile } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { parseArgs, promisify } from "node:util";
import { pathToFileURL } from "node:url";
import vm from "node:vm";

const run = promisify(execFile);
const LIMIT = 32 * 1024 * 1024;
const DAY = 86_400_000;
const USAGE = `Usage: node examples/devices.mjs [--last 30] [--out turbotokens.html] [--no-cost] local [SSH_ALIAS ...]

Use distinct histories and a trusted SSH alias for each remote machine.
All machines need turbotokens on PATH. The report includes device aliases and model names.
Example: node examples/devices.mjs --last 14 --out usage.html local buildbox`;

export function options(args, now = Date.now()) {
  const {values, positionals} = parseArgs({args, allowPositionals:true, options:{
    last:{type:"string", default:"30"}, out:{type:"string", default:"turbotokens.html"},
    "no-cost":{type:"boolean"}, help:{type:"boolean"},
  }});
  if (values.help) return;
  if (!positionals.length || !values.out || values.out === "-") throw Error(USAGE);
  const days = Number(values.last);
  const start = new Date(now - (days - 1) * DAY);
  if (!/^[1-9]\d*$/.test(values.last) || !Number.isSafeInteger(days) || !(start.getUTCFullYear() >= 1))
    throw Error("Choose a positive whole number of UTC days with --last.");
  const names = new Set();
  for (const name of positionals) {
    if (name !== "local" && (!/^[a-zA-Z0-9][a-zA-Z0-9._-]*$/.test(name)
      || /^(?:local(?:host)?\.?$|127(?:\.|$))/i.test(name)))
      throw Error("Use local for this machine or a trusted SSH alias for another machine.");
    if (names.has(name.toLowerCase())) throw Error("Use each machine only once.");
    names.add(name.toLowerCase());
  }
  return {machines:positionals, out:values.out, noCost:!!values["no-cost"],
    since:start.toISOString().slice(0,10), until:new Date(now).toISOString().slice(0,10)};
}

async function collect(name, {since, until, noCost}, signal) {
  // Only the fixed command and ISO dates cross the remote shell boundary.
  const args = ["daily","--by-agent","--offline","--json","--timezone","UTC","--since",since,"--until",until];
  if (noCost) args.push("--no-cost");
  const command = name === "local"
    ? [process.env.TURBOTOKENS_BIN || "turbotokens", args]
    : ["ssh", ["-n","-T","-o","BatchMode=yes","-o","StrictHostKeyChecking=yes","-o","ConnectTimeout=10",
        name, "turbotokens", ...args]];
  try {
    const {stdout,stderr} = await run(...command, {signal, timeout:60_000, maxBuffer:LIMIT, windowsHide:true});
    const report = JSON.parse(stdout);
    // Daily JSON predates coverage flags. Keep only the affected source,
    // never diagnostic text. A price-table warning has no agent scope.
    const partial = new Set();
    if (!noCost) for (const line of stderr.split("\n")) {
      if (line.startsWith("Partial cost for ")) {
        partial.add(/^Partial cost for (openrouter|grokbot)\./i.exec(line)?.[1].toLowerCase() ?? "*");
      } else if (/^WARN  Missing (?:embedded )?pricing for /.test(line)) {
        partial.add("*");
      }
    }
    // Older readers can warn about a provider but omit its zero-token rows.
    for (const agent of partial) {
      if (agent !== "*" && !report.daily?.some(day => day.agents?.some(row => row.agent === agent))) {
        partial.add("*");
      }
    }
    return {name:name+".json", report, partial, size:Buffer.byteLength(stdout)};
  } catch (error) {
    // Child stderr and malformed output can include paths or private records.
    const reason = error.code === "ERR_CHILD_PROCESS_STDIO_MAXBUFFER" ? "Report exceeds 32 MiB."
      : error.killed ? "Reader timed out." : error instanceof SyntaxError ? "Expected daily JSON."
      : "Check turbotokens on PATH and your SSH access.";
    throw Error(`${name} could not be read. ${reason}`);
  }
}

// Daily JSON from a reader must balance before the dashboard is allowed to
// distribute usage across models. Missing costs can still mean unpriced usage.
function checkHistory(chart, device, report, first, last, noCost) {
  if (!Array.isArray(report?.daily) || !report.daily.length)
    throw Error(`${device} returned no days. Check the date range and reader.`);
  const fields = ["inputTokens","outputTokens","cacheCreationTokens","cacheReadTokens","totalTokens"];
  const totals = () => ({inputTokens:0, outputTokens:0, cacheCreationTokens:0,
    cacheReadTokens:0, totalTokens:0, totalCost:0});
  function check(declared, actual, level) {
    for (const key of fields) {
      if (key !== "totalTokens" && declared?.[key] == null) continue;
      if (declared?.[key] !== actual[key])
        throw Error(`${device} ${key} does not match the ${level} total.`);
    }
    if (noCost || declared.totalCost == null) return;
    const amount = chart.cost(declared.totalCost);
    if (Math.abs(amount - actual.totalCost) > 1e-7 + 1e-12 * amount)
      throw Error(`${device} cost does not match the ${level} total.`);
  }
  const signature = [], total = totals();
  for (const row of report.daily) {
    const day = chart.dayIndex(row?.period);
    if (day < first || day > last) throw Error(`${device} returned days outside the requested UTC range.`);
    if (!Array.isArray(row.agents) || !row.agents.length)
      throw Error(`${device} returned a day without an agent breakdown.`);
    const daily = totals();
    for (const agent of row.agents) {
      // Require a declared count even if the categories happen to sum to zero.
      chart.count(agent?.totalTokens);
      const counts = fields.map(key => chart.count(agent[key] ?? 0));
      for (const [i,key] of fields.entries()) {
        daily[key] = chart.count(daily[key] + counts[i]);
        total[key] = chart.count(total[key] + counts[i]);
      }
      if (!noCost) daily.totalCost += chart.cost(agent.totalCost) ?? 0;
      signature.push(JSON.stringify([day,chart.label(agent.agent),...counts]));
    }
    check(row,daily,"daily");
    total.totalCost += daily.totalCost;
  }
  check(report.totals,total,"report");
  // Two copies can have different price tables, row orders or model detail.
  return signature.sort().join("\n");
}

export async function render(files, {since, until, noCost}) {
  const template = await readFile(new URL("./dashboard.html", import.meta.url), "utf8");
  // Share the chart's day, model, cost and duplicate-history checks. Only the
  // checked-in analytics code is executed. Reports are passed in as data.
  const analytics = template.match(/<script id="analytics">([\s\S]*?)<\/script>/)?.[1];
  const placeholder = /<script type="application\/json" id="report-data">null<\/script>\s*<script type="application\/json" id="sample-data">[\s\S]*?<\/script>/;
  const boot = 'load(parseReport(report,"This device"),false,report)';
  if (!analytics || !placeholder.test(template) || !template.includes(boot))
    throw Error("Use dashboard.html from the same checkout as devices.mjs.");
  const chart = vm.createContext({}, {codeGeneration:{strings:false,wasm:false}});
  vm.runInContext(analytics, chart, {filename:"dashboard.html"});
  const first = chart.dayIndex(since), last = chart.dayIndex(until);
  const histories = new Set();
  for (const {name,report} of files) {
    const device = name.replace(/\.json$/i,"");
    const signature = checkHistory(chart,device,report,first,last,noCost);
    if (histories.has(signature))
      throw Error("Two readers returned identical usage. Choose each history only once.");
    histories.add(signature);
  }
  let rows = chart.combine(files);
  if (noCost) {
    rows = rows.filter(row => row.tokens > 0);
    rows.sort((a,b) => a.day - b.day || a.device.localeCompare(b.device)
      || a.agent.localeCompare(b.agent) || a.model.localeCompare(b.model));
  }
  const warnings = new Map(files.map(file => [file.name.replace(/\.json$/i,""), file.partial]));
  for (const row of rows) {
    if (noCost) {
      row.cost = null;
      delete row.partial;
      delete row.recordedZero;
    } else {
      const partial = warnings.get(row.device);
      if (partial?.has("*") || partial?.has(row.agent.toLowerCase())) row.partial = true;
    }
  }
  chart.summarize(rows);
  const data = JSON.stringify({rows, since, until, timezone:"UTC"})
    .replaceAll("<","\\u003c").replaceAll(">","\\u003e").replaceAll("&","\\u0026");
  return template.replace(boot,"load(report.rows,false,report)")
    .replace(placeholder, () => `<script type="application/json" id="report-data">${data}</script>`);
}

async function main(args) {
  const config = options(args);
  if (!config) return console.log(USAGE);
  const files = [];
  let bytes = 0;
  // Keep the number of simultaneous readers bounded even for a long host list.
  const readers = new AbortController();
  try {
    for (let i=0; i<config.machines.length; i+=4) {
      const hosts = config.machines.slice(i,i+4);
      const batch = await Promise.all(hosts.map(name=>collect(name,config,readers.signal)));
      for (const file of batch) {
        bytes += file.size;
        if (bytes > LIMIT) throw Error("Combined daily JSON exceeds 32 MiB. Choose a shorter range.");
        files.push(file);
      }
    }
  } finally {
    readers.abort();
  }
  const html = await render(files,config);
  await writeFile(config.out,html,{flag:"wx", mode:0o600});
  console.error(`Open ${config.out} locally. ${files.length} device${files.length === 1 ? "" : "s"}, ${config.since} through ${config.until} UTC.`);
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  try { await main(process.argv.slice(2)); }
  catch (error) {
    console.error(error.code === "EEXIST" ? "Output exists. Choose a new --out file." : error.message);
    process.exitCode = 1;
  }
}
