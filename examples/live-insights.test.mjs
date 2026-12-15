import assert from "node:assert/strict";
import {spawnSync} from "node:child_process";
import {mkdtempSync, readFileSync, rmSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import test from "node:test";
import {fileURLToPath} from "node:url";
import {accept, demoReport, invocation, nextPublishAt, parseSources, snapshot} from "./live.mjs";

const cli = fileURLToPath(new URL("./live.mjs", import.meta.url));
const fixture = JSON.parse(readFileSync(new URL("./fixtures/live-insights.json",import.meta.url),"utf8"));
const now = Date.parse(fixture[0].sample.observedAt);
const options = {insights:true};
const close = (a,b)=>assert.ok(Math.abs(a-b)<1e-10,`${a} != ${b}`);
function sources() {
  const all = parseSources(["laptop:claude","LAPTOP:codex","workstation:claude","workstation:codex"]);
  all.forEach((source,i)=>accept(source,fixture[i].sample,options));
  return all;
}

test("the sample counts each reader once and prices the model totals independently", ()=>{
  const {at,report:r} = demoReport();
  assert.equal(at,now);
  assert.ok(r.demo && r.complete);
  assert.ok([...r.devices,...r.sources].every(s=>s.status==="sample"));
  assert.equal(r.totalTokens,4495704);
  assert.equal(r.tokensPerMinute,0); // first observation, no arrivals yet
  assert.deepEqual(r.devices.map(d=>[d.id,d.sourceCount,d.totalTokens,d.insights.last60s.totalTokens]),
    [["laptop",2,3024902,146450],["workstation",2,1470802,259121]]);
  close(r.devices[0].cost,2.3193192);
  close(r.devices[1].cost,6.462926);
  const x = r.insights;
  assert.equal(x.activeSources,4);
  assert.equal(x.reportingSources,4);
  assert.deepEqual(x.tokensByMinute,[207107,96560,576975,378017,405571]);
  assert.equal(x.last300s.totalTokens,1664230);
  assert.equal(x.last60s.totalTokens,405571);
  close(x.tokensPerSecond60s,405571/60);
  close(x.outputTokensPerSecond60s,10031/60);
  close(x.cacheReadShareToday,3652387/(624821+81666+3652387));
  close(x.last60s.cacheReadShare,283010/(107010+5520+283010));
  close(x.last300s.cacheReadShare,1297127/(294407+27535+1297127));
  assert.equal(x.unattributedModelTokensToday,0);
  assert.deepEqual(x.modelsToday.map(m=>[m.model,m.totalTokens]),[
    ["claude-opus-5-5",2887498],["gpt-6.3-astra",950022],["gpt-6.2-sol",658184],
  ]);
  // USD per million tokens in this fixture. No online prices or API calls.
  const rates = [[4,5,.20,20],[8,0,.40,40],[2,0,.10,10]];
  let total = 0;
  for (const [i,m] of x.modelsToday.entries()) {
    const [input,write,read,output] = rates[i];
    const cost = (m.inputTokens*input+m.cacheCreationTokens*write+m.cacheReadTokens*read+m.outputTokens*output)/1e6;
    close(m.cost,cost);
    total += cost;
  }
  close(total,r.cost);
  close(r.cost,8.7822452);
});

test("demo runs without a reader or SSH, never combines sample and real inputs, and can omit all costs", t=>{
  const home = mkdtempSync(join(tmpdir(),"tt-sample-"));
  t.after(()=>rmSync(home,{recursive:true,force:true}));
  const run = (...args)=>spawnSync(process.execPath,[cli,"--demo","--json",...args],{
    cwd:home,env:{HOME:home,USERPROFILE:home,PATH:home,TURBOTOKENS_BIN:join(home,"missing")},
    encoding:"utf8",timeout:5000,
  });
  const all = run(), redacted = run("--no-cost");
  for (const child of [all,redacted]) assert.equal(child.status,0,child.stderr);
  assert.deepEqual(JSON.parse(all.stdout),demoReport().report);
  assert.doesNotMatch(redacted.stdout,/cost/i);
  assert.deepEqual(JSON.parse(redacted.stdout),JSON.parse(all.stdout,(key,value)=>key==="cost"?undefined:value));
  assert.match(run("box:codex").stderr,/Use --demo alone/);
});

test("device names group case-insensitively and stale agents retain only today's data", ()=>{
  const all = sources();
  all[0].closed = true;
  all[2].waitingSince = now;
  const report = snapshot(all,now+20000,options);
  assert.equal(report.complete,false);
  assert.deepEqual(report.devices.map(d=>[d.id,d.status]),[["laptop","partial"],["workstation","partial"]]);
  assert.equal(report.totalTokens,4495704);
  assert.equal(report.insights.modelsToday[0].totalTokens,2887498);
  assert.equal(report.insights.reportingSources,2);
  assert.equal(report.insights.activeSources,1);
  assert.equal(report.insights.last60s.totalTokens,fixture[3].sample.insights.last60s.totalTokens);
  assert.equal(report.devices[0].insights.last60s.totalTokens,0);
  assert.equal(report.sources[0].insights.last60s,undefined);
  const stale = snapshot(all,now+90000,options);
  assert.equal(stale.insights.last300s,undefined);
  assert.equal(stale.insights.activeSources,0);
  assert.equal(stale.insights.reportingSources,0);
  assert.equal(stale.totalTokens,4495704);
  assert.equal(stale.insights.modelsToday.length,3);
  const midnight = snapshot(all,Date.parse("2026-12-13T00:00:00Z"),options);
  assert.equal(midnight.totalTokens,null);
  assert.equal(midnight.insights.modelsToday,undefined);
  assert.ok(midnight.devices.every(d=>d.totalTokens===null && !d.insights.last60s));
});

test("a quiet reader stops counting as active before its observation expires", ()=>{
  const all = sources();
  const sample = structuredClone(fixture[1].sample);
  sample.insights.lastActivityInWindowAt = new Date(now-89_100).toISOString();
  accept(all[1],sample,options);
  const next = time=>nextPublishAt(all,snapshot(all,time,options),time);
  assert.equal(next(now),now+901);
  assert.equal(next(now+900),now+901);
  const before = snapshot(all,now+900,options);
  const after = snapshot(all,now+901,options);
  assert.equal(before.insights.activeSources,4);
  assert.equal(after.insights.activeSources,3);
  assert.equal(after.insights.reportingSources,4);
  assert.deepEqual(after.devices.map(d=>d.insights.activeSources),[1,2]);
  assert.equal(after.totalTokens,before.totalTokens);
  assert.equal(next(now+901),now+65_001);
});

test("only live observations with activity schedule a change, including a clock slightly ahead", ()=>{
  const [reader,idle] = sources();
  const all = [reader,idle];
  const next = time=>nextPublishAt(all,snapshot(all,time,options),time);
  const future = structuredClone(fixture[0].sample);
  future.insights.lastActivityInWindowAt = new Date(now-500).toISOString();
  accept(reader,future,options);
  const empty = structuredClone(fixture[1].sample);
  empty.insights.lastActivityInWindowAt = null;
  empty.insights.tokensByMinute.fill(0);
  empty.insights.last300s = empty.insights.last60s;
  accept(idle,empty,options);
  assert.equal(snapshot(all,now-1000,options).insights.activeSources,0);
  assert.equal(next(now-1000),now-500);
  assert.equal(snapshot(all,now-500,options).insights.activeSources,1);
  assert.equal(next(now-500),now+89_501);
  reader.closed = true;
  assert.equal(next(now),now+90_000);
});

test("recent windows can span UTC midnight and expose the actual endpoints of each reader", ()=>{
  const [a,b] = sources();
  const at = Date.parse("2026-12-13T00:00:01Z");
  const emptyDay = (source,ms)=>{
    const {insights} = structuredClone(source.last);
    const ago = now-Date.parse(insights.lastActivityInWindowAt);
    insights.lastActivityInWindowAt = new Date(ms-ago).toISOString();
    insights.modelsToday = [];
    return {type:"totals",agent:source.agent,date:"2026-12-13",observedAt:new Date(ms).toISOString(),
      inputTokens:0,cacheCreationTokens:0,cacheReadTokens:0,outputTokens:0,totalTokens:0,cost:0,tokensPerMinute:0,
      insights:{...insights,unattributedModelTokensToday:0}};
  };
  accept(a,emptyDay(a,at),options);
  accept(b,emptyDay(b,at+14000),options);
  assert.equal(accept(a,fixture[0].sample,options),false);
  const report = snapshot([a,b],at+14000,options);
  assert.equal(report.totalTokens,0);
  assert.equal(report.insights.cacheReadShareToday,null);
  assert.equal(report.insights.last60s.totalTokens,146450);
  assert.equal(report.insights.oldestObservation,"2026-12-13T00:00:01.000Z");
  assert.equal(report.insights.newestObservation,"2026-12-13T00:00:15.000Z");
});

test("a correction replaces model and cost totals, warnings and rates come from counts", ()=>{
  const all = sources();
  const correction = structuredClone(fixture[2].sample);
  correction.insights.modelsToday[0].model = "provider/other";
  correction.insights.tokensPerSecond60s = correction.insights.cacheReadShareToday = 100000;
  correction.zeroCostTokens = correction.insights.modelsToday[0].zeroCostTokens = 12;
  accept(all[0],correction,options);
  accept(all[0],correction,options);
  const r = snapshot(all,now,options);
  assert.equal(r.totalTokens,4495704-2366718+520780);
  assert.equal(r.zeroCostTokens,12);
  assert.equal(r.devices[0].zeroCostTokens,12);
  assert.equal(r.insights.modelsToday.find(m=>m.model==="provider/other").zeroCostTokens,12);
  assert.ok(r.sources[0].insights.cacheReadShareToday<=1);
  close(r.sources[0].insights.tokensPerSecond60s,correction.insights.last60s.totalTokens/60);
  accept(all[0],correction,{insights:true,noCost:true});
  assert.doesNotMatch(JSON.stringify(snapshot([all[0]],now,options)),/cost/i);
});

test("private fields and path-like labels stay out of each layer, while their tokens remain counted", ()=>{
  const [source] = sources();
  for (const label of ["/private/model"," ~/private","C:\\private","file:///private","private@example.org",
    "a/../private","private\nmodel","private\u202ename","private"+"🤖".repeat(64)]) {
    const row = structuredClone(fixture[0].sample);
    row.sessionId = row.insights.prompt = row.insights.last60s.path = "private-marker";
    row.insights.modelsToday[0].model = label;
    accept(source,row,options);
    const r = snapshot([source],now,options);
    assert.doesNotMatch(JSON.stringify(r),/private/);
    assert.equal(r.insights.modelsToday.length,0);
    assert.equal(r.insights.unattributedModelTokensToday,row.totalTokens);
    assert.equal(r.devices[0].totalTokens,row.totalTokens);
  }
});

test("inconsistent nested counts and prices cannot replace a good reading", ()=>{
  const [source] = sources();
  const before = structuredClone(source.last);
  for (const change of [
    x=>x.tokensByMinute.pop(), x=>x.tokensByMinute[4]++, x=>x.last300s.inputTokens++,
    x=>x.last60s.cost=1000, x=>delete x.last300s.cost, x=>x.lastActivityInWindowAt=null,
    x=>x.lastActivityInWindowAt=new Date(now-300000).toISOString(),
    x=>x.lastActivityInWindowAt=new Date(now+1).toISOString(),
    x=>x.modelsToday[0].cost=100, x=>x.modelsToday[0].zeroCostTokens=3000,
    x=>x.modelsToday.push(x.modelsToday[0]), x=>x.unattributedModelTokensToday++,
  ]) {
    const row = structuredClone(fixture[0].sample);
    change(row.insights);
    assert.throws(()=>accept(source,row,options),/inconsistent|Invalid totals/);
    assert.deepEqual(source.last,before);
  }
  const row = {...fixture[0].sample,insights:undefined};
  assert.throws(()=>accept(source,row,options),/stream --insights/);
});

test("zero estimates must cover every token, unless billing was redacted", ()=>{
  const [source] = sources();
  const before = structuredClone(source.last);
  for (const part of [r=>r.insights.modelsToday[0],r=>r.insights.last60s,r=>r.insights.last300s]) {
    const sample = structuredClone(fixture[0].sample);
    part(sample).cost = 0;
    assert.throws(()=>accept(source,sample,options),/Invalid totals/);
    assert.deepEqual(source.last,before);
  }
  const sample = {...fixture[0].sample,cost:0};
  sample.insights = structuredClone(sample.insights);
  sample.insights.last60s.cost = 0;
  assert.ok(accept(source,sample,{...options,noCost:true}));
  assert.doesNotMatch(JSON.stringify(snapshot([source],now,options)),/cost|charge|unpriced/i);
});

test("unmatched spend remains visible even when every token has a model", ()=>{
  const [source] = sources();
  const sample = structuredClone(fixture[0].sample);
  sample.insights.modelsToday[0].cost = .01;
  accept(source,sample,options);
  const report = snapshot([source],now,options);
  for (const row of [report,...report.sources,...report.devices]) {
    assert.equal(row.insights.unattributedModelTokensToday,0);
    close(row.insights.unattributedModelCostToday,sample.cost-.01);
  }
  accept(source,sample,{...options,noCost:true});
  assert.doesNotMatch(JSON.stringify(snapshot([source],now,options)),/cost/i);
});

test("confirmed zero charges and missing receipts survive grouping, correction and redaction", ()=>{
  const pair = parseSources(["laptop:openrouter","worker:openrouter"]);
  function receipt(charge) {
    const sample = structuredClone(fixture[0].sample);
    sample.agent = "openrouter";
    const info = sample.insights;
    for (const part of [sample,info.last60s,info.last300s,...info.modelsToday]) {
      part.cost = 0;
      part.zeroCostTokens = part.totalTokens;
      if (charge === "free") part.zeroChargeTokens = part.totalTokens;
      else part.unpricedRows = 1;
    }
    return sample;
  }
  const free = receipt("free"), missing = receipt("missing");
  accept(pair[0],free,options);
  accept(pair[1],missing,options);
  const mixed = snapshot(pair,now,options);
  for (const part of [mixed,...mixed.insights.modelsToday,mixed.insights.last60s,mixed.insights.last300s]) {
    assert.equal(part.unpricedRows,1);
    assert.equal(part.zeroCostTokens,part.totalTokens);
    assert.equal(part.zeroChargeTokens,part.totalTokens/2);
  }
  assert.equal(mixed.devices[0].zeroChargeTokens,free.totalTokens);
  assert.equal(mixed.devices[1].unpricedRows,1);
  accept(pair[1],free,options);
  const fixed = snapshot(pair,now,options);
  assert.equal(fixed.totalTokens,mixed.totalTokens);
  assert.equal(fixed.unpricedRows,undefined);
  assert.equal(fixed.zeroChargeTokens,fixed.totalTokens);
  pair.forEach((s,i)=>accept(s,i?free:missing,{...options,noCost:true}));
  assert.doesNotMatch(JSON.stringify(snapshot(pair,now,options)),/cost|charge|unpriced/i);
});

test("a model or minute cannot claim more billing coverage than its parent", ()=>{
  const [source] = sources();
  const before = structuredClone(source.last);
  for (const change of [
    r=>r.zeroChargeTokens=11, r=>r.unpricedRows=-1, r=>r.unpricedRows=1.5,
    r=>r.insights.last60s.unpricedRows=1,
    r=>Object.assign(r.insights.modelsToday[0],{zeroChargeTokens:9,zeroCostTokens:9}),
    r=>delete r.insights.modelsToday[0].zeroChargeTokens,
    r=>r.insights.modelsToday[0].zeroCostTokens--,
  ]) {
    const row = {...structuredClone(fixture[0].sample),zeroCostTokens:10,zeroChargeTokens:5};
    Object.assign(row.insights.modelsToday[0],{zeroCostTokens:10,zeroChargeTokens:5});
    change(row);
    assert.throws(()=>accept(source,row,options),/inconsistent|Invalid totals/);
    assert.deepEqual(source.last,before);
  }
});

test("unattributed models and earlier minutes must have room for the remaining zero-cost tokens", ()=>{
  const [source] = parseSources(["openrouter"]);
  const counts = (n,zeroCostTokens,zeroChargeTokens,unpricedRows)=>({
    inputTokens:n,outputTokens:0,cacheCreationTokens:0,cacheReadTokens:0,totalTokens:n,
    cost:1,zeroCostTokens,zeroChargeTokens,unpricedRows,
  });
  // Ten tokens incurred a charge. The other tokens can be free or unpriced.
  const sample = {
    type:"totals",agent:"openrouter",date:fixture[0].sample.date,observedAt:fixture[0].sample.observedAt,
    tokensPerMinute:0,...counts(30,20,8,4),
    insights:{
      modelsToday:[{model:"demo/model",...counts(24,14,6,3)}],unattributedModelTokensToday:6,
      last60s:counts(13,3,2,1),last300s:counts(20,10,4,2),
      tokensByMinute:[0,0,0,7,13],lastActivityInWindowAt:new Date(now-1000).toISOString(),
    },
  };
  for (const model of ["demo/model","/private/model"]) {
    sample.insights.modelsToday[0].model = model;
    assert.ok(accept(source,sample,options));
    const before = structuredClone(source.last);
    assert.equal(snapshot([source],now,options).insights.unattributedModelTokensToday,
      model.startsWith("/") ? 30 : 6);
    for (const part of [info=>info.modelsToday[0],info=>info.last60s]) {
      const bad = structuredClone(sample);
      part(bad.insights).zeroCostTokens--;
      assert.throws(()=>accept(source,bad,options),/inconsistent/);
      assert.deepEqual(source.last,before);
    }
  }
});

test("a redacted reader cannot expose models reported only because of a charge", ()=>{
  const [source] = parseSources(["openrouter"]);
  const sample = structuredClone(fixture[0].sample);
  sample.agent = "openrouter";
  const empty = {inputTokens:0,cacheReadTokens:0,cacheCreationTokens:0,outputTokens:0,totalTokens:0};
  sample.insights.modelsToday.push(
    {...empty,model:"demo/charged-only",cost:0.002},
    {...empty,model:"demo/unpriced-only",cost:0,unpricedRows:1},
  );
  sample.cost += .002;
  sample.unpricedRows = 1;
  accept(source,sample,options);
  assert.equal(snapshot([source],now,options).insights.modelsToday.length,3);
  // An older producer may omit the money but retain the zero-token label.
  for (const reading of [sample,JSON.parse(JSON.stringify(sample,(key,value)=>
    key==="cost" || key==="unpricedRows" ? undefined : value))]) {
    accept(source,reading,{...options,noCost:true});
    const report = snapshot([source],now,options);
    assert.equal(report.insights.modelsToday.length,1);
    assert.doesNotMatch(JSON.stringify(report),/demo\/|cost|charge|unpriced/i);
  }
});

test("totals mode does not request or forward model names, device objects or other details", ()=>{
  const [local,remote] = parseSources(["claude","box:codex"]);
  const sample = fixture[0].sample;
  accept(local,sample);
  const row = snapshot([local],now);
  assert.doesNotMatch(JSON.stringify(row),/insights|model|devices|claude-opus/i);
  assert.equal(row.totalTokens,sample.totalTokens);
  assert.equal(snapshot([local],now,{byDevice:true}).devices[0].totalTokens,sample.totalTokens);
  assert.ok(invocation(local,false).includes("--totals"));
  assert.ok(!invocation(remote,false).includes("--insights"));
  assert.deepEqual(invocation(remote,true,"not-sent",true).slice(-9),
    ["turbotokens","stream","--insights","--offline","--agent","codex","--timezone","UTC","--no-cost"]);
});
