import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const html = readFileSync(new URL("./dashboard.html", import.meta.url), "utf8");
const block = id => html.split('id="' + id + '">')[1].split("</script>")[0];
const context = vm.createContext({});
vm.runInContext(block("analytics"), context);
const { parseReport, sampleRows, combine, dayIndex, summarize, groupBy, coverage, series, previousPeriod, periodChanges, changesCsv, csv } = context;
const sample = sampleRows(JSON.parse(block("sample-data")));
const model = {modelName:"demo", inputTokens:45, outputTokens:5, cacheReadTokens:20, cacheCreationTokens:15, cost:1.25};
const agent = {...model, agent:"claude", totalTokens:85, totalCost:1.25, modelBreakdowns:[model]};
const report = (changes = {}) => ({ daily:[{period:"2026-12-01", agents:[{...agent, ...changes}]}] });
const read = changes => parseReport(report(changes),"laptop");

// Independent check of the illustrative rates in demo/README.md. The synthetic
// requests all use the standard short-context tier and 5-minute Claude writes.
// This is a dated fixture, not a second price source for the product.
test("the README, banner and chart reconcile at the quoted December 12 rates", () => {
  const readFile = path => readFileSync(new URL("../" + path,import.meta.url),"utf8");
  const readme = readFile("README.md");
  const daily = JSON.parse(readFile("demo/fixtures/daily.json")).daily;
  const day = daily.at(-1);
  const rates = {
    "claude-opus-5-5":[4, 5, 0.20, 20],
    "claude-fable-5-2":[8, 10, 0.20, 40],
    "gpt-6.3-astra":[8, 10, 0.40, 40],
    "gpt-6.2-sol":[2, 2.5, 0.10, 10],
    "gemini-4-carbon":[4, 0, 0.20, 20],
  };
  function checkCost(name, counts, cost) {
    assert.ok(Object.hasOwn(rates,name),"Check the price source for " + name);
    const expected = rates[name].reduce((sum, rate, i) => sum + rate * counts[i], 0) / 1e6;
    assert.ok(Math.abs(expected - cost) < 1e-9,name + " has a stale example cost");
  }
  for (const row of sample)
    checkCost(row.model,[row.input,row.write,row.read,row.output],row.cost);
  for (const entry of daily) {
    for (const m of entry.modelBreakdowns)
      checkCost(m.modelName,[m.inputTokens,m.cacheCreationTokens,m.cacheReadTokens,m.outputTokens],m.cost);
    assert.equal(entry.agents.reduce((sum, a) => sum + a.totalTokens,0),entry.totalTokens);
    assert.ok(Math.abs(entry.modelBreakdowns.reduce((sum,m)=>sum + m.cost,0) - entry.totalCost) < 1e-9);
  }
  const formatted = day.totalTokens.toLocaleString("en-US");
  for (const asset of ["hero","hero-mobile","hero-still","hero-mobile-still"])
    assert.ok(readFile("assets/" + asset + ".svg").includes(formatted));
  assert.ok(readme.includes(formatted));
  const codex = summarize(sample.filter(row=>row.agent === "codex"));
  const total = summarize(sample);
  for (const key of ["tokens","cost"])
    assert.ok(readme.includes((100 * codex[key]/total[key]).toFixed(1) + "%"),"Update the README " + key + " share");
});

test("the sample reconciles across dates, devices, agents and models", () => {
  const total = summarize(sample);
  assert.ok(total.tokens > 0 && total.cost > 0 && !total.partial);
  assert.equal(total.active, 30);
  assert.equal(groupBy(sample, "device").length, 2);
  assert.equal(groupBy(sample, "agent").length, 3);
  for (const key of ["day","device","agent","model"]) {
    const groups = groupBy(sample,key);
    assert.equal(groups.reduce((s,r)=>s+r.tokens,0),total.tokens);
    assert.ok(Math.abs(groups.reduce((s,r)=>s+r.cost,0)-total.cost) < 1e-8);
  }
});

test("daily counts separate uncached input, writes, reads, output and extras", () => {
  const summary = summarize(read());
  assert.equal(summary.tokens, 85);
  assert.equal(summary.cache, 20/80);
  assert.equal(summary.ratio, 16);
  assert.equal(summary.perK, 250);
  const residual = read({totalTokens:105});
  assert.equal(residual[1].model, "Unattributed");
  assert.equal(residual[1].extra, 20);
  assert.equal(summarize(residual).tokens, 105);
  const own = read({totalTokens:105,modelBreakdowns:[{...model,extraTokens:20}]});
  assert.equal(own[0].extra, 20);
  assert.equal(own.length, 1);
});

test("incomplete or contradictory model totals never inflate parent usage", () => {
  const remainder = read({inputTokens:55,totalTokens:95,totalCost:1.75});
  assert.equal(remainder[1].cost,.5);
  assert.equal(summarize(remainder).cost,1.75);
  for (const changes of [{modelBreakdowns:[]},{modelBreakdowns:[model,model]}, {totalCost:.001}]) {
    const rows = read(changes);
    assert.equal(rows.length,1);
    assert.equal(rows[0].model,"Unattributed");
    assert.equal(rows[0].tokens,85);
  }
});

test("omitted, unknown, and zero prices cannot imply free usage", () => {
  for (const amount of [undefined,0]) {
    const summary = summarize(read({totalCost:amount,modelBreakdowns:[{...model,cost:amount}]}));
    assert.equal(summary.cost,null);
    assert.equal(summary.perK,null);
    assert.ok(summary.partial);
    assert.equal(summary.unpriced,85);
  }
  const partial = summarize(read({modelBreakdowns:[{...model,missingPricing:true}]}));
  assert.equal(partial.cost,1.25);
  assert.equal(partial.perK,null);
  const noOutput = summarize(read({outputTokens:0,totalTokens:80,modelBreakdowns:[]}));
  assert.equal(noOutput.perK,null);
  assert.equal(noOutput.ratio,null);
  assert.equal(summarize([]).cache,null);
});

test("UTC ranges include empty days and compare equal windows across a leap day", () => {
  const a = dayIndex("20240228");
  const b = dayIndex("2024-03-01");
  assert.equal(b-a,2);
  const rows = [{...read()[0],day:a},{...read()[0],day:b}];
  const bins = series(rows,a,b);
  assert.equal(bins.length,3);
  assert.equal(bins[1].tokens,0);
  assert.equal(previousPeriod(rows,b,b,a).tokens,0);
  assert.equal(previousPeriod(rows,b-1,b,a),null);
  assert.equal(coverage(rows,{since:"20240227",until:"20240302"}).end,b+1);
  const sparse = series(rows,dayIndex("2000-01-01"),b);
  assert.ok(sparse.length<=55);
  assert.equal(sparse.reduce((s,r)=>s+r.tokens,0),170);
  assert.equal(coverage([]),null);
});

test("the sample uses more tokens but costs less in the last week, and every grouping reconciles", () => {
  const {start,end} = coverage(sample);
  const earlier = previousPeriod(sample,end-6,end,start);
  const current = sample.filter(row=>row.day >= end-6);
  assert.equal(summarize(current).tokens-earlier.tokens,844674);
  assert.equal((earlier.cost-summarize(current).cost).toFixed(2),"3.74");
  for (const key of ["agent","model","device"]) {
    const changes = periodChanges(earlier.rows,current,key);
    assert.equal(changes.reduce((sum,row)=>sum+row.tokenChange,0),844674);
    assert.ok(Math.abs(changes.reduce((sum,row)=>sum+row.costChange,0)+3.740154)<1e-8);
  }
  const [largestDrop] = periodChanges(earlier.rows,current,"model").sort((a,b)=>a.costChange-b.costChange);
  assert.equal(largestDrop.name,"gpt-6.3-astra");
  assert.equal(largestDrop.costChange.toFixed(2),"-5.83");
});

test("period changes keep departed and new sources and suppress incomplete costs", () => {
  const base = read()[0];
  const old = [{...base,model:"gone"},{...base,model:"unknown",cost:null},base];
  const current = [{...base,model:"new"},{...base,model:"unknown"},base,{...base,cost:0}];
  const changes = new Map(periodChanges(old,current,"model").map(row=>[row.name,row]));
  assert.equal(changes.get("gone").tokenChange,-85);
  assert.equal(changes.get("gone").costChange,-1.25);
  assert.equal(changes.get("new").tokenChange,85);
  assert.equal(changes.get("new").costChange,1.25);
  assert.equal(changes.get("unknown").costChange,null);
  assert.equal(changes.get("demo").costChange,null);
  assert.equal(changes.get("demo").tokenChange,85);
  assert.equal(periodChanges([],[],"agent").length,0);
});

test("comparison CSV has both date windows and guards formula-like labels", () => {
  const base = {...read()[0],device:"=1+1"};
  const earlier = {start:base.day-1,end:base.day-1};
  const now = {start:base.day,end:base.day};
  const groups = periodChanges([base],[],"device");
  const out = changesCsv(groups,"device",earlier,now,true);
  assert.match(out,/"2026-11-30","2026-11-30","2026-12-01","2026-12-01","'=1\+1",85,0,-85,1\.25,0,-1\.25\r\n$/);
  assert.doesNotMatch(changesCsv(groups,"device",earlier,now,false),/usd|1\.25/);
});

test("rejects malformed imports, unsafe numbers and double-counted reports", () => {
  for (const value of [null, {daily:[{period:"2026-01-01"}]}, {daily:[...report().daily,...report().daily]}])
    assert.throws(()=>parseReport(value,"mac"));
  for (const inputTokens of [-1,0.1,"45",Infinity,Number.MAX_SAFE_INTEGER+1])
    assert.throws(()=>read({inputTokens}));
  assert.throws(()=>dayIndex("2026-02-29"));
  assert.throws(()=>read({totalCost:-3}));
  const one = {name:"one.json",report:report()};
  assert.throws(()=>combine([one,one]),/different file/);
  assert.throws(()=>combine([one,{name:"two.json",report:report({totalCost:1.25})}]),/identical usage/);
  const merged = combine([one,{name:"two.json",report:report({agent:"codex"})}]);
  assert.equal(summarize(merged).tokens,170);
});

test("CSV treats device and model names as text, even for formula-like input", () => {
  const rows = read({modelBreakdowns:[{...model,modelName:'=1+"hi"'}]});
  rows[0].device = " +42";
  const output = csv(rows);
  assert.ok(output.includes('"\'=1+""hi"""'));
  assert.ok(output.includes('"\' +42"'));
  assert.ok(output.startsWith("date,device,agent,model,"));
  assert.ok(output.endsWith(",85,1.25,\"estimate\"\r\n"));
});

test("the downloadable page has no external dependencies", () => {
  assert.ok(html.includes("connect-src 'none'"));
  assert.doesNotMatch(html,/<script[^>]+src=|<link[^>]+href="https?:|<iframe|fetch\(|XMLHttpRequest|innerHTML/);
  assert.equal(JSON.parse(block("report-data")),null);
});

test("an explicit zero charge is usable, while zero without coverage stays ambiguous", () => {
  const free = read({agent:"openrouter",totalCost:0,modelBreakdowns:[{...model,cost:0,missingPricing:false}]});
  const summary = summarize(free);
  assert.equal(summary.cost,0);
  assert.equal(summary.partial,false);
  assert.equal(summary.perK,0);
  assert.match(csv(free),/recorded zero/);
  const absent = read({agent:"openrouter",totalCost:undefined,modelBreakdowns:[{...model,cost:0,missingPricing:false}]});
  assert.equal(summarize(absent).cost,null);
  assert.equal(summarize(absent).partial,true);
});

test("an unpriced fee can make a paid subtotal incomplete even with no extra tokens", () => {
  const fee = {modelName:"fee", inputTokens:0, outputTokens:0, cost:0, missingPricing:true};
  const mixed = read({agent:"openrouter",modelBreakdowns:[model,fee]});
  const summary = summarize(mixed);
  assert.equal(summary.tokens,85);
  assert.equal(summary.cost,1.25);
  assert.equal(summary.partial,true);
  assert.equal(summary.perK,null);
  assert.equal(periodChanges([],mixed,"agent")[0].costChange,null);
  const fallback = read({modelBreakdowns:[model,{...fee,inputTokens:100}]});
  assert.equal(summarize(fallback).partial,true);
});

test("mixed reader versions cannot count a mirrored history twice", () => {
  const fee = {agent:"openrouter",inputTokens:0,outputTokens:0,totalTokens:0,totalCost:0.05};
  const one = {name:"first.json", report:report()};
  const copy = {name:"second.json", report:report({modelBreakdowns:[]})};
  copy.report.daily.push({period:"2026-12-02",agents:[fee]});
  assert.throws(()=>combine([one,copy]),/identical usage/);
  copy.report.daily.pop();
  copy.report.daily[0].agents.push(fee);
  assert.throws(()=>combine([copy,one]),/identical usage/);
  // An extra reasoning token has no named category, but changes the history.
  copy.report.daily[0].agents[0].totalTokens++;
  assert.equal(summarize(combine([copy,one])).tokens,171);
});

test("standalone fee histories distinguish different charges and reject copies", () => {
  const charge = (name,amount) => ({name,report:{daily:[{period:"2026-12-01",agents:[
    {agent:"openrouter",inputTokens:0,outputTokens:0,totalTokens:0,totalCost:amount},
  ]}]}});
  const first = charge("one.json",0.05);
  assert.throws(()=>combine([first,charge("mirror.json",0.05)]),/identical usage/);
  const summary = summarize(combine([first,charge("two.json",0.07)]));
  assert.equal(summary.tokens,0);
  assert.ok(Math.abs(summary.cost-0.12)<1e-9);
});
