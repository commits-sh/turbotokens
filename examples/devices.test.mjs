import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { options, render } from "./devices.mjs";

const cli = fileURLToPath(new URL("./devices.mjs",import.meta.url));
const range = {since:"2026-12-10",until:"2026-12-12"};
const read = html => JSON.parse(html.match(/id="report-data">([\s\S]*?)<\/script>/)[1]);
const daily = JSON.parse(readFileSync(new URL("../demo/fixtures/daily.json",import.meta.url),"utf8"));
const device = (name, report=structuredClone(daily)) => ({name:name+".json",report});

test("one UTC range across a leap day, including for far-away machines", () => {
  const args = ["local","machine_2","--last","3","--no-cost","--out","private file.html"];
  assert.deepEqual(options(args,Date.parse("2024-03-01T00:05:00Z")), {
    since:"2024-02-28",until:"2024-03-01",machines:["local","machine_2"],
    noCost:true,out:"private file.html",
  });
  assert.deepEqual(options(["local","localbuild","local-dev"]).machines,["local","localbuild","local-dev"]);
  for (const name of ["--control","a@server","a:b","LOCAL.","localhost","Localhost.","127.0.0.1","foo;bar","a b","x\nwho"])
    assert.throws(()=>options(["local",name]));
  for (const days of ["0","365.2","-1","NaN","1e6","9999999999999"])
    assert.throws(()=>options(["--last",days,"local"]));
  assert.throws(()=>options(["box","Box"]));
  assert.throws(()=>options(["--out","-","local"]));
  assert.throws(()=>options([]));
});

test("real daily fixture, aggregate-only rows, no sample data or executable model names", async () => {
  const first = device("studio");
  const model = 'm</script><script>bad()</script>$&';
  first.report.daily[0].agents[0].modelBreakdowns[0].modelName = model;
  first.report.daily[0].extra = {folder:"/private/do-not-copy"};
  first.report.daily[0].agents[0].session = "private-session";
  const html = await render([first],range);
  assert.doesNotMatch(html,/private-session|do-not-copy|<script>bad|id="sample-data"/);
  const data = read(html);
  assert.ok(data.rows.some(r=>r.model===model));
  assert.ok(data.rows.every(r=>r.device==="studio"));
  assert.equal(data.rows.reduce((n,r)=>n+r.tokens,0),4_712_835);
  assert.equal(data.until,range.until);
  assert.equal(data.timezone,"UTC");
  const counts = read(await render([first],{...range,noCost:true}));
  assert.ok(counts.rows.every(row=>row.cost === null));
});

test("unavailable histories, duplicate devices, partial counts and out-of-window days fail closed", async () => {
  await assert.rejects(render([device("one"),device("mirror")],range),/identical usage/);
  await assert.rejects(render([device("none",{daily:[]})],range),/no days/);
  await assert.rejects(render([device("one")],{...range,until:"2026-12-11"}),/outside/);
  const bad = device("one");
  bad.report.totals.totalTokens++;
  await assert.rejects(render([bad],range),/report total/);
  const mismatch = device("two");
  mismatch.report.daily[0].totalTokens++;
  mismatch.report.totals.totalTokens++;
  await assert.rejects(render([mismatch],range),/daily total/);
});

test("a missing agent count cannot inflate the declared total in either mode", async () => {
  const bad = device("box");
  const day = bad.report.daily[0];
  const agent = day.agents[0];
  day.totalTokens -= agent.totalTokens;
  bad.report.totals.totalTokens -= agent.totalTokens;
  delete agent.totalTokens;
  for (const noCost of [true,false])
    await assert.rejects(render([bad],{...range,noCost}),/token count/);
  for (const field of ["inputTokens","outputTokens","cacheCreationTokens","cacheReadTokens"]) {
    const one = device("box");
    one.report.daily[0][field]++;
    await assert.rejects(render([one],range),/daily total/);
    one.report.daily[0][field]--;
    one.report.totals[field]++;
    await assert.rejects(render([one],range),/report total/);
  }
});

test("cost totals reconcile at both levels and allow floating point noise", async () => {
  const one = device("box");
  one.report.totals.totalCost += 1e-10;
  one.report.daily[0].totalCost += 1e-10;
  await render([one],range);
  one.report.totals.totalCost = 0;
  await assert.rejects(render([one],range),/cost.*report total/);
  one.report.daily[0].totalCost = 0;
  await assert.rejects(render([one],range),/cost.*daily total/);
  const counts = read(await render([one],{...range,noCost:true}));
  assert.ok(counts.rows.every(row=>row.cost===null));
  delete one.report.totals.totalCost;
  delete one.report.daily[0].totalCost;
  await render([one],range);
});

test("the same daily counts are a duplicate even with different detail and order", async () => {
  const copy = device("mirror");
  for (const day of copy.report.daily.reverse()) {
    for (const agent of day.agents.reverse()) delete agent.modelBreakdowns;
  }
  await assert.rejects(render([device("one"),copy],range),/identical usage/);
});

const binary = process.env.TURBOTOKENS_BIN && resolve(process.env.TURBOTOKENS_BIN);
test("two native histories, existing output, and an unreachable host", {
  skip:!binary || process.platform === "win32", timeout:45_000,
}, t=>{
  const home = mkdtempSync(join(tmpdir(),"tt-devices-"));
  t.after(()=>rmSync(home,{recursive:true,force:true}));
  const env = {HOME:home,USERPROFILE:home,PATH:home,TZ:"UTC",TURBOTOKENS_BIN:binary};
  const launch = args=>spawnSync(process.execPath,[cli,...args],{env,cwd:home,encoding:"utf8",timeout:15000});
  const stamp = new Date().toISOString();
  for (const [dir, tokens] of [[".",9],["other",81]]) {
    const project = join(home,dir,".claude/projects/demo");
    mkdirSync(project,{recursive:true});
    writeFileSync(join(project,"a.jsonl"),JSON.stringify({
      timestamp:stamp,sessionId:"personal-id",requestId:"request",message:{
        id:"message",model:"claude-opus-5-5",usage:{input_tokens:tokens,output_tokens:1},
      },
    })+"\n");
  }
  // No real SSH client on this PATH. Permit only the documented invocation.
  writeFileSync(join(home,"ssh"),`#!/bin/sh
case "$*" in
  "-n -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 box turbotokens daily --by-agent --offline --json --timezone UTC --since "*' --until '*) ;;
  *) echo "private-error" >&2; exit 31 ;;
esac
shift 10
export HOME="$HOME/other" USERPROFILE="$HOME/other"
exec "$TURBOTOKENS_BIN" "$@"
`,{mode:0o700});
  const filename = join(home,"combined report.html");
  const args = ["--out",filename,"local","box"];
  const result = launch(args);
  assert.equal(result.status,0,result.stderr);
  const html = readFileSync(filename,"utf8");
  assert.equal(statSync(filename).mode & 0o777,0o600);
  assert.doesNotMatch(html,/personal-id|\.claude\/projects/);
  assert.deepEqual(read(html).rows.map(r=>[r.device,r.tokens]),[["local",10],["box",82]]);
  assert.notEqual(launch([...args,"--no-cost"]).status,0);
  assert.equal(readFileSync(filename,"utf8"),html);
  const failed = launch(["local","missing"]);
  assert.equal(failed.status,1);
  assert.match(failed.stderr,/missing could not be read/);
  assert.doesNotMatch(failed.stderr,/private-error/);
  assert.equal(existsSync(join(home,"turbotokens.html")),false);
});

test("scanner warnings keep known subtotals without exposing diagnostics or guessing a rate", {
  skip:process.platform === "win32",
}, t=>{
  const home = mkdtempSync(join(tmpdir(),"tt-devices-warning-"));
  t.after(()=>rmSync(home,{recursive:true,force:true}));
  const runner = join(home,"reader");
  const stamp = new Date().toISOString().slice(0,10);
  const counts = {inputTokens:7,outputTokens:3,cacheReadTokens:0,cacheCreationTokens:0,totalTokens:10,totalCost:0.1};
  const totals = {...counts,inputTokens:14,outputTokens:6,totalTokens:20,totalCost:0.2};
  const agents = ["openrouter","codex"].map(agent=>({agent,...counts}));
  const report = {daily:[{period:stamp,...totals,agents}],totals};
  writeFileSync(runner,`#!${process.execPath}
console.error(process.env.WARNING);
console.log(JSON.stringify(${JSON.stringify(report)}));
`,{mode:0o700});
  function collect(warning,noCost=false) {
    const filename = join(home,"result.html");
    const result = spawnSync(process.execPath,[cli,"local","--out",filename,...(noCost?["--no-cost"]:[])],{
      cwd:home,env:{HOME:home,PATH:home,WARNING:warning,TURBOTOKENS_BIN:runner},encoding:"utf8",timeout:10000,
    });
    assert.equal(result.status,0,result.stderr);
    const html = readFileSync(filename,"utf8");
    rmSync(filename);
    assert.doesNotMatch(html+result.stderr+result.stdout,/private-fixture/);
    return read(html).rows;
  }
  const warning = "Partial cost for openrouter. 1 record has no recorded charge. /private-fixture";
  const rows = collect(warning);
  assert.equal(rows[0].partial,true);
  assert.equal(rows[0].cost,0.1);
  assert.ok(!rows[1].partial);
  for (const prefix of ["WARN  Missing embedded pricing for ","WARN  Missing pricing for "]) {
    assert.ok(collect(prefix+"private-fixture").every(row=>row.partial));
  }
  assert.ok(collect("diagnostic "+warning).every(row=>!row.partial));
  assert.ok(collect(warning,true).every(row=>row.cost==null && !row.partial));
});

test("token-only reports omit fee labels and cannot reveal the cost ranking", async () => {
  const first = device("laptop");
  const agent = first.report.daily[0].agents[0];
  const model = agent.modelBreakdowns[0];
  agent.modelBreakdowns.push({modelName:"hidden-fee",inputTokens:0,outputTokens:0,cost:0.01});
  model.cost -= 0.01;
  const counts = async () => read(await render([first],{...range,noCost:true})).rows;
  const before = await counts();
  assert.ok(before.every(row => row.model !== "hidden-fee" && row.cost == null));
  for (const day of first.report.daily) for (const item of day.agents) item.modelBreakdowns.reverse();
  assert.deepEqual(await counts(),before);
});

test("a missing fee-only day or agent cannot disguise the same token history", async () => {
  const fee = {agent:"openrouter",inputTokens:0,outputTokens:0,totalTokens:0,totalCost:0.05};
  const older = device("older");
  for (const separate of [true,false]) {
    const next = device("next");
    if (separate) {
      next.report.daily.push({period:"2026-12-09",totalTokens:0,totalCost:fee.totalCost,agents:[fee]});
    } else {
      next.report.daily[0].agents.push(fee);
      next.report.daily[0].totalCost += fee.totalCost;
    }
    next.report.totals.totalCost += fee.totalCost;
    const options = {...range,since:"2026-12-09"};
    for (const files of [[older,next],[next,older]]) {
      for (const noCost of [false,true])
        await assert.rejects(render(files,{...options,noCost}),/identical usage/);
    }
    const rows = read(await render([next],options)).rows;
    assert.equal(rows.find(row=>row.agent==="openrouter").cost,0.05);
  }
});
