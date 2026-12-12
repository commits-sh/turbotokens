import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const html = readFileSync(new URL("./dashboard.html", import.meta.url), "utf8");
const block = id => html.split('id="' + id + '">')[1].split("</script>")[0];
const context = vm.createContext({});
vm.runInContext(block("analytics"), context);
const { parseReport, sampleRows, combine, dayIndex, summarize, groupBy, coverage, series, previousPeriod, csv } = context;
const sample = sampleRows(JSON.parse(block("sample-data")));
const model = {modelName:"demo", inputTokens:45, outputTokens:5, cacheReadTokens:20, cacheCreationTokens:15, cost:1.25};
const agent = {...model, agent:"claude", totalTokens:85, totalCost:1.25, modelBreakdowns:[model]};
const report = (changes = {}) => ({ daily:[{period:"2026-12-01", agents:[{...agent, ...changes}]}] });
const read = changes => parseReport(report(changes),"laptop");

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
