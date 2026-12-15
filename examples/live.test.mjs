import test from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { accept, invocation, nextPublishAt, parseSources, retryable, snapshot } from "./live.mjs";

const now = Date.parse("2026-12-01T21:00:00.000Z");
function sample(agent, output, ms = now) {
  const observedAt = new Date(ms).toISOString();
  return {
    agent, type:"totals", date:observedAt.slice(0,10), observedAt, inputTokens:10, outputTokens:output,
    cacheCreationTokens:5, cacheReadTokens:100, totalTokens:115+output, cost:0.1, tokensPerMinute:7
  };
}

test("snapshots replace, allow corrections and ignore delayed older messages", () => {
  const sources = parseSources(["claude","lab:codex"]);
  const [a,b] = sources;
  const first = sample("claude",7);
  assert.equal(snapshot(sources,now).totalTokens,null);
  accept(a,first);
  accept(a,first);
  assert.equal(snapshot(sources,now).totalTokens,122);
  assert.equal(snapshot(sources,now).complete,false);
  accept(b,sample("codex",20));
  let report = snapshot(sources,now);
  assert.equal(report.complete,true);
  assert.equal(report.totalTokens,257);
  assert.equal(report.tokensPerMinute,14);
  assert.equal(report.cost,.2);
  accept(a,sample("claude",3,now+50));
  assert.equal(accept(a,first),false);
  report = snapshot(sources,now+100);
  assert.equal(report.totalTokens,253);
  assert.equal(report.inputTokens + report.outputTokens + report.cacheReadTokens + report.cacheCreationTokens,253);
});

test("zero cost warnings follow corrections and never exceed the source total", () => {
  const sources = parseSources(["claude","codex"]);
  accept(sources[0],{...sample("claude",1),zeroCostTokens:45});
  accept(sources[1],{...sample("codex",2),zeroCostTokens:117,cost:0});
  assert.equal(snapshot(sources,now).zeroCostTokens,162);
  assert.throws(()=>accept(sources[1],{...sample("codex",2),zeroCostTokens:118}),/Invalid totals/);
  for (const zeroCostTokens of [undefined,116]) {
    const invalid = {...sample("codex",2),cost:0,zeroCostTokens};
    assert.throws(()=>accept(sources[1],invalid),/Invalid totals/);
    assert.equal(snapshot(sources,now).zeroCostTokens,162);
  }
  accept(sources[1],sample("codex",2,now+1));
  assert.equal(snapshot(sources,now+1).zeroCostTokens,45);
  accept(sources[0],sample("claude",1,now+2));
  assert.equal(snapshot(sources,now+2).zeroCostTokens,undefined);
});

test("totals wake for startup, reader expiry and UTC midnight without repeated timeouts", () => {
  const sources = parseSources(["claude","codex"]);
  const next = time=>nextPublishAt(sources,snapshot(sources,time),time);
  sources[0].waitingSince = now;
  accept(sources[1],sample("codex",2));
  assert.equal(next(now),now+30_000);
  assert.equal(next(now+30_000),now+90_000);
  assert.equal(next(now+90_000),Date.parse("2026-12-02T00:00:00Z"));
});

test("a reader ahead of this clock enters and leaves the freshness window once", () => {
  const sources = parseSources(["codex"]);
  accept(sources[0],sample("codex",2,now+90_800));
  const next = time=>nextPublishAt(sources,snapshot(sources,time),time);
  assert.equal(snapshot(sources,now+800).sources[0].status,"stale");
  assert.equal(next(now),now+801);
  assert.equal(snapshot(sources,now+801).sources[0].status,"live");
  assert.equal(next(now+801),now+180_800);
  assert.equal(next(now+180_800),Date.parse("2026-12-02T00:00:00Z"));
});

test("disconnects, stale observations, idle heartbeats and midnight do not invent fresh usage", () => {
  const sources = parseSources(["gemini","desk:grok"]);
  const [a,b] = sources;
  accept(a,sample("gemini",1));
  accept(b,sample("grok",2));
  b.closed = true;
  let report = snapshot(sources,now+10);
  assert.deepEqual(report.sources.map(row=>row.status),["live","offline"]);
  assert.equal(report.tokensPerMinute,7);
  assert.equal(report.totalTokens,233);
  report = snapshot(sources,now+90_000);
  assert.equal(report.tokensPerMinute,null);
  assert.equal(report.sources[0].status,"stale");
  const heartbeat = sample("gemini",1,now+95_000);
  delete heartbeat.cost;
  accept(a,heartbeat);
  report = snapshot(sources,now+96_000);
  assert.equal(report.cost,undefined);
  assert.equal(report.totalTokens,233);
  const tomorrow = now + 86400000;
  assert.equal(snapshot(sources,tomorrow).totalTokens,null);
  accept(a,sample("gemini",6,tomorrow));
  assert.equal(snapshot(sources,tomorrow).totalTokens,121);
  assert.equal(snapshot(sources,tomorrow).complete,false);
});

test("retry only addresses missing readers, holds counts and drops the previous rate", () => {
  const sources = parseSources(["claude","local-dev:codex","remote:gemini","desk:grok"]);
  const [healthy,old,offline,pending] = sources;
  accept(healthy,sample("claude",7));
  accept(old,sample("codex",10,now-90_000));
  accept(offline,sample("gemini",20));
  offline.closed = true;
  pending.waitingSince = now-29_999;
  const first = snapshot(sources,now);
  assert.deepEqual(retryable(sources,first,now),[old,offline]);
  assert.deepEqual(retryable(sources,snapshot(sources,now+1),now+1),[old,offline,pending]);
  old.waitingSince = offline.waitingSince = pending.waitingSince = now;
  offline.closed = false;
  const restarted = snapshot(sources,now+2);
  assert.equal(restarted.totalTokens,first.totalTokens);
  assert.equal(restarted.tokensPerMinute,7);
  assert.deepEqual(restarted.sources.map(r=>r.status),["live","waiting","waiting","waiting"]);
  assert.deepEqual(retryable(sources,restarted,now+2),[]);
  accept(offline,sample("gemini",30,now+3));
  assert.equal(snapshot(sources,now+3).totalTokens,first.totalTokens+10);
  assert.equal(snapshot(sources,now+3).tokensPerMinute,14);
});

test("only known agent and SSH names can reach the launcher", () => {
  for (const key of ["bad host:claude","--control:codex","local:codex","localhost.:claude","127.2.3.4:codex",
    "user@host:codex","foo;bar:gemini","unknown"])
    assert.throws(()=>parseSources([key]));
  assert.throws(()=>parseSources(["dev:claude","DEV:claude"]));
  const [source] = parseSources(["build:claude"]);
  const cmd = invocation(source,true,"/private/path");
  assert.ok(cmd.includes("BatchMode=yes") && cmd.includes("StrictHostKeyChecking=yes"));
  assert.ok(!cmd.includes("/private/path"));
  assert.deepEqual(cmd.slice(-8),["stream","--totals","--offline","--agent","claude","--timezone","UTC","--no-cost"]);
  for (const value of [sample("codex",1),sample("claude",-1),{...sample("claude",5),totalTokens:1},null])
    assert.throws(()=>accept(source,value));
});

const executable = process.env.TURBOTOKENS_BIN && resolve(process.env.TURBOTOKENS_BIN);
const cli = fileURLToPath(new URL("./live.mjs", import.meta.url));
const native = { skip: !executable, timeout: 20_000 };

function setup(t) {
  const home = mkdtempSync(join(tmpdir(),"tt-live-"));
  t.after(()=>rmSync(home,{recursive:true,force:true}));
  const env = {HOME:home,USERPROFILE:home,PATH:home,TZ:"UTC",TURBOTOKENS_BIN:executable};
  const write = (folder, output) => {
    const dir = join(folder,".claude","projects","demo");
    mkdirSync(dir,{recursive:true});
    appendFileSync(join(dir,"a.jsonl"),JSON.stringify({
      timestamp:new Date().toISOString(), sessionId:"private-session", requestId:"private-request",version:"2.0.0",
      message:{id:"private-message",model:"claude-opus-5-5",usage:{
        input_tokens:10,output_tokens:output,cache_creation_input_tokens:5,cache_read_input_tokens:100
      }}
    })+"\n");
  };
  return {home,env,write};
}

function codexSession(home, id, events, parent, stamp = new Date().toISOString()) {
  const folder = join(home,".codex","sessions");
  mkdirSync(folder,{recursive:true});
  const rows = [
    {type:"session_meta",timestamp:stamp,payload:{id,forked_from_id:parent}},
    ...events.flatMap(({model,tier,input,cached,output,timestamp=stamp}) => [
      {type:"turn_context",timestamp,payload:{model}},
      {type:"event_msg",timestamp,payload:{type:"thread_settings_applied",thread_settings:{service_tier:tier}}},
      {type:"event_msg",timestamp,payload:{type:"token_count",info:{last_token_usage:{
        input_tokens:input,cached_input_tokens:cached,output_tokens:output,total_tokens:input+output
      }}}}
    ])
  ];
  const file = join(folder,id+".jsonl");
  writeFileSync(file,rows.map(row=>JSON.stringify(row)).join("\n")+"\n");
  return file;
}

function compareCodex({home,env},tokens,cost) {
  const run = (bin,args) => {
    const result = spawnSync(bin,args,{cwd:home,env,encoding:"utf8",timeout:10000});
    assert.equal(result.status,0,result.stderr);
    return JSON.parse(result.stdout);
  };
  const daily = run(executable,["codex","daily","--offline","--timezone","UTC","--json"]).totals;
  const live = run(process.execPath,[cli,"--once","--json","codex"]);
  assert.equal(daily.totalTokens,tokens);
  assert.equal(live.totalTokens,tokens);
  assert.ok(Math.abs(daily.costUSD-cost)<1e-8,JSON.stringify(daily));
  assert.ok(Math.abs(live.cost-cost)<1e-8,JSON.stringify(live));
}

test("Codex stream uses the recorded tier and full context size including cached input", native, t => {
  const fixture = setup(t);
  const model = "gpt-6.3-astra";
  codexSession(fixture.home,"current",[
    {model,tier:"priority",input:100000,cached:20000,output:10000},
    {model:"openai/"+model,tier:"default",input:272000,cached:100000,output:4000},
    {model,tier:"default",input:272001,cached:100000,output:4000}
  ]);
  compareCodex(fixture,662001,2.096 + 1.576 + 3.072016);
});

const codexTurn = {model:"gpt-6.3-astra",tier:"default",input:100000,cached:20000,output:10000};
const newTurn = {...codexTurn,input:500,cached:0,output:100};

test("a timestamp-shifted Codex fork and a second copy of its parent contribute only unique usage", native, t => {
  const fixture = setup(t);
  const time = sec => new Date().toISOString().slice(0,11)+"00:00:"+sec+".000Z";
  codexSession(fixture.home,"parent",[codexTurn],undefined,time("01"));
  codexSession(fixture.home,"copy",[codexTurn],undefined,time("01"));
  // The child's name sorts before its parent. Only the last 600 tokens are new.
  codexSession(fixture.home,"child",[codexTurn,{...newTurn,timestamp:time("25")}],"parent",time("06"));
  compareCodex(fixture,110600,1.048 + .008);
});

test("creating an archive and moving a Codex log does not replay history into the rate", native, async t => {
  const {home,env} = setup(t);
  const parent = codexSession(home,"parent",[codexTurn]);
  const child = spawn(executable,["stream","--totals","--offline","--agent","codex","--timezone","UTC"],{env,cwd:home});
  const lines = createInterface({input:child.stdout});
  t.after(()=>{lines.close();child.kill()});
  const next = async () => JSON.parse((await once(lines,"line"))[0]);
  assert.equal((await next()).totalTokens,110000);
  const update = next();
  const archive = join(home,".codex","archived_sessions");
  mkdirSync(archive);
  renameSync(parent,join(archive,"parent.jsonl"));
  codexSession(home,"child",[codexTurn,newTurn],"parent");
  const total = await update;
  assert.equal(total.totalTokens,110600);
  assert.equal(total.tokensPerMinute,600);
});

test("a second Codex log can supply a missing tier without doubling cost or tokens", native, t => {
  const fixture = setup(t);
  const stamp = new Date().toISOString();
  codexSession(fixture.home,"a",[{...codexTurn,tier:undefined}],undefined,stamp);
  codexSession(fixture.home,"b",[{...codexTurn,tier:"priority"}],undefined,stamp);
  compareCodex(fixture,110000,2.096);
});

test("daily, cached and live totals agree on microsecond records, including unknown prices", native, t => {
  const {home,env} = setup(t);
  const dir = join(home,".claude","projects","demo");
  mkdirSync(dir,{recursive:true});
  const stamp = new Date().toISOString().replace("Z","123+00:00");
  for (const model of ["claude-opus-5-5","unpriced-example-2040"]) {
    appendFileSync(join(dir,"a.jsonl"),JSON.stringify({
      timestamp:stamp, sessionId:"s", requestId:model, version:"2.0.0",
      message:{id:model,model,usage:{
        input_tokens:290000, output_tokens:67000, cache_read_input_tokens:103000, cache_creation_input_tokens:55000
      }}
    })+"\n");
  }
  const run = (bin,args) => {
    const result = spawnSync(bin,args,{cwd:home,env,encoding:"utf8",timeout:10000});
    assert.equal(result.status,0,result.stderr);
    return JSON.parse(result.stdout);
  };
  const args = ["claude","daily","--timezone","UTC","--offline","--json"];
  const daily = run(executable,args);
  assert.equal(daily.totals.totalTokens,1030000);
  assert.deepEqual(run(executable,args),daily);
  const live = run(process.execPath,[cli,"--once","--json","claude"]);
  assert.equal(live.totalTokens,daily.totals.totalTokens);
  assert.equal(live.cost,daily.totals.totalCost);
  assert.equal(live.zeroCostTokens,515000);
});

test("Claude discovers the first session directory after a zero snapshot", native, async t => {
  const {home,env,write} = setup(t);
  const child = spawn(executable,["stream","--totals","--offline","--agent","claude","--timezone","UTC"],{env,cwd:home});
  const lines = createInterface({input:child.stdout});
  t.after(()=>{lines.close();child.kill()});
  const next = async () => JSON.parse((await once(lines,"line"))[0]);
  assert.equal((await next()).totalTokens,0);
  const update = next();
  write(home,7);
  assert.equal((await update).totalTokens,122);
});

test("the native producer emits one initial total and only the net growth of an updated response", native, async t => {
  const {home,env,write} = setup(t);
  write(home,7);
  const child = spawn(executable,["stream","--totals","--offline","--agent","claude","--timezone","UTC"],{env,cwd:home});
  const lines = createInterface({input:child.stdout});
  t.after(()=>{lines.close();child.kill()});
  const next = async () => JSON.parse((await once(lines,"line"))[0]);
  const seed = await next();
  assert.equal(seed.totalTokens,122);
  assert.equal(seed.tokensPerMinute,0);
  assert.equal(seed.type,"totals");
  assert.ok(!JSON.stringify(seed).includes("private-"));
  const update = next();
  write(home,17);
  const result = await update;
  assert.equal(result.totalTokens,132);
  assert.equal(result.tokensPerMinute,10);
  assert.ok(result.cost > seed.cost);
  const distinct = next();
  write(home,17);
  write(home,23);
  assert.equal((await distinct).totalTokens,138);
});

test("all five agents support a cost-free initial snapshot", native, t => {
  const {home,env} = setup(t);
  const child = spawnSync(process.execPath, [cli,"--no-cost","--once","claude","codex","gemini","grok","antigravity"],
    {env,cwd:home,encoding:"utf8",timeout:15000});
  assert.equal(child.status,0,child.stderr);
  const report = JSON.parse(child.stdout);
  assert.equal(report.sources.length,5);
  assert.equal(report.complete,true);
  assert.equal(report.totalTokens,0);
  assert.ok(!child.stdout.includes('"cost"'));
});

test("two isolated native readers combine through an SSH stand-in without a network", {
  ...native,skip:!executable || process.platform==="win32"
}, t => {
  const {home,env,write} = setup(t);
  write(home,7);
  write(join(home,"other"),21);
  // PATH contains only this temporary directory. No real SSH executable
  // or login is available to this test.
  writeFileSync(join(home,"ssh"),`#!/bin/sh
while [ "$#" -gt 0 ] && [ "$1" != "test-device" ]; do shift; done
[ "$1" = "test-device" ] && [ "$2" = "turbotokens" ] || exit 42
shift 2
export HOME="$HOME/other" USERPROFILE="$HOME/other"
exec "$TURBOTOKENS_BIN" "$@"
`,{mode:0o700});
  const child = spawnSync(process.execPath,[cli,"--once","--json","claude","test-device:claude"],
    {env,cwd:home,encoding:"utf8",timeout:15000});
  assert.equal(child.status,0,child.stderr);
  const report = JSON.parse(child.stdout);
  assert.equal(report.complete,true);
  assert.equal(report.totalTokens,258);
  assert.equal(report.sources.length,2);
  assert.ok(!child.stdout.includes("private-"));
  assert.ok(!child.stdout.includes("model") && !child.stdout.includes("devices"));

  const help = spawnSync(executable,["stream","--help"],{env,cwd:home,encoding:"utf8",timeout:5000});
  assert.equal(help.status,0,help.stderr);
  const extra = spawnSync(process.execPath,[cli,"--once","--json","--insights","claude","test-device:claude"],
    {env,cwd:home,encoding:"utf8",timeout:10000});
  if (!help.stdout.includes("--insights")) {
    assert.equal(extra.status,1);
    assert.match(extra.stderr,/omit --insights/);
    assert.equal(JSON.parse(extra.stdout).complete,false);
    return;
  }
  assert.equal(extra.status,0,extra.stderr);
  const detailed = JSON.parse(extra.stdout);
  assert.deepEqual(detailed.devices.map(d=>[d.id,d.totalTokens]),[["local",122],["test-device",136]]);
  assert.equal(detailed.insights.last60s.totalTokens,258);
  assert.equal(detailed.insights.modelsToday[0].totalTokens,258);
  assert.equal(detailed.insights.modelsToday[0].model,"claude-opus-5-5");
  assert.ok(!extra.stdout.includes("private-"));
});

test("the chart survives a total outage and retries only failed readers without double counting", {
  ...native,skip:!executable || process.platform==="win32",
}, async t=>{
  const {home,env,write} = setup(t);
  write(join(home,"box"),21);
  // The first connection returns a reading and then drops. The second
  // launches the real reader against a different synthetic count.
  writeFileSync(join(home,"ssh"),`#!/bin/sh
while [ "$#" -gt 0 ] && [ "$1" != "box" ]; do shift; done
[ "$1" = "box" ] && [ "$2" = "turbotokens" ] || exit 42
shift 2
echo started >> "$HOME/attempts"
if [ ! -f "$HOME/ready" ]; then
  echo '${JSON.stringify(sample("claude",7,Date.now()))}'
  exit 1
fi
export HOME="$HOME/box" USERPROFILE="$HOME/box"
exec "$TURBOTOKENS_BIN" "$@"
`,{mode:0o700});
  const child = spawn(process.execPath,[cli,"--web","--no-cost","box:claude"],{env,cwd:home});
  const exit = once(child,"exit");
  const lines = createInterface({input:child.stderr});
  const controller = new AbortController();
  try {
    const [line] = await once(lines,"line");
    const url = new URL(line.split(" ")[1]);
    const response = await fetch(url+"events",{signal:controller.signal});
    const stream = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let buf = "";
    async function next(status) {
      for (;;) {
        while (!buf.includes("\n\n")) {
          const chunk = await stream.read();
          assert(!chunk.done);
          buf += chunk.value;
        }
        const [first,...rest] = buf.split("\n\n");
        buf = rest.join("\n\n");
        const {report} = JSON.parse(first.slice(6));
        assert.ok(!first.includes('"cost"'));
        if (report.sources[0].status === status) return report;
      }
    }
    const retry = async ()=>assert.equal((await fetch(url+"retry",{
      method:"POST",headers:{Origin:url.origin,"X-TurboTokens-Action":"retry"},
    })).status,204);
    const down = await next("offline");
    assert.equal(down.totalTokens,122);
    assert.equal(down.tokensPerMinute,null);
    assert.equal(down.retryable,1);
    writeFileSync(join(home,"ready"),"yes");
    await retry();
    const waiting = await next("waiting");
    assert.equal(waiting.totalTokens,122);
    assert.equal(waiting.tokensPerMinute,null);
    assert.equal(waiting.retryable,0);
    const up = await next("live");
    assert.equal(up.totalTokens,136);
    assert.equal(up.tokensPerMinute,0);
    assert.equal(up.complete,true);
    await retry();
    assert.equal((await next("live")).totalTokens,136);
    assert.equal(readFileSync(join(home,"attempts"),"utf8"),"started\nstarted\n");
  } finally {
    controller.abort();
    lines.close();
    child.kill();
    await exit;
  }
});

test("T3 is a view of the same provider logs on a given device", () => {
  assert.throws(() => parseSources(["claude", "t3code"]), /one view per host/);
  assert.throws(() => parseSources(["laptop:t3code", "Laptop:codex"]), /one view per host/);
  assert.equal(parseSources(["studio:t3code", "laptop:codex", "openrouter"]).length, 3);
});
