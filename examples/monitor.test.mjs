import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { get } from "node:http";
import test from "node:test";
import vm from "node:vm";
import { startMonitor } from "./monitor.mjs";
import { demoReport } from "./live.mjs";

test("the standalone monitor contains the same sample as the CLI", ()=>{
  const html = readFileSync(new URL("./monitor.html",import.meta.url),"utf8");
  const sample = html.match(/id="sample-data">([\s\S]*?)<\/script>/)[1];
  assert.deepEqual(JSON.parse(sample),demoReport().report);
});

test("a recorded zero, an absent charge and an older reader display different price coverage", ()=>{
  const html = readFileSync(new URL("./monitor.html",import.meta.url),"utf8");
  const script = html.match(/<script>([\s\S]*?)<\/script>/)[1];
  const page = vm.createContext({
    location:{protocol:"http:",hostname:"127.0.0.1"},
    document:{getElementById:()=>({}),hidden:true,addEventListener(){}},
    window:{addEventListener(){}}, EventSource:class {},
  });
  vm.runInContext(script,page);
  const render = item=>{
    page.item = item;
    return vm.runInContext("({value:usd(item),warning:costNotice(item)})",page);
  };
  const old = {totalTokens:10,cost:0,zeroCostTokens:10};
  const free = {...old,zeroChargeTokens:10};
  assert.equal(render(free).value,"$0.00");
  assert.equal(render(free).warning,"");
  assert.equal(render(old).value,"—");
  assert.match(render(old).warning,/10 tokens/);
  assert.match(render({...old,zeroCostTokens:1}).warning,/1 token with/);
  assert.equal(render({...free,cost:.02}).value,"$0.02");
  const failed = {totalTokens:0,cost:0,unpricedRows:1};
  assert.equal(render(failed).value,"—");
  assert.match(render(failed).warning,/1 missing charge\b/);
  assert.equal(render({...failed,cost:.002}).value,"<$0.01*");
  assert.equal(render({totalTokens:10}).warning,"");
});

test("either side can notice an expired observation first without closing the event stream", ()=>{
  const html = readFileSync(new URL("./monitor.html",import.meta.url),"utf8");
  const script = html.match(/<script>([\s\S]*?)<\/script>/)[1];
  for (const clientFirst of [false,true]) {
    let feed, timer, closed = 0, now = 50_000;
    const page = vm.createContext({
      location:{protocol:"http:",hostname:"127.0.0.1"},
      document:{getElementById:()=>({}),hidden:true,addEventListener(){}},
      window:{addEventListener(){}},
      EventSource:class { constructor(){feed=this} close(){closed++} },
      setTimeout(fn,ms){timer={fn,ms};return timer},
      clearTimeout(id){if (id===timer) timer=null},
    });
    // Use the real page handlers with a deterministic clock and no layout.
    vm.runInContext(script,page);
    page.clockNow = ()=>now;
    vm.runInContext("Date.now = clockNow; initialize = ()=>{}; draw = drawRetry;",page);
    function send(status) {
      const report = {date:"1970-01-01",sources:[{status,observedAt:new Date(0).toISOString()}],
        retryable:status==="stale" ? 1 : 0};
      feed.onmessage({data:JSON.stringify({at:now,report})});
    }
    send("live");
    assert.equal(timer.ms,40_000);
    now = 90_000;
    if (clientFirst) {
      timer.fn();
      assert.equal(vm.runInContext("disconnected",page),true);
    }
    now++;
    send("stale");
    assert.equal(closed,0);
    assert.equal(timer,null);
    assert.equal(vm.runInContext("disconnected",page),false);
    assert.equal(vm.runInContext("drawRetry(); retry.textContent",page),"Retry 1 source");
    feed.onerror();
    assert.equal(closed,1);
    assert.equal(vm.runInContext("retry.textContent",page),"Reconnect to monitor");
  }
});

test("the monitor serves only its private loopback page and read-only stream", async t=>{
  const viewer = await startMonitor();
  t.after(()=>viewer.close());
  const url = new URL(viewer.url);
  assert.equal(url.hostname,"127.0.0.1");
  const page = await fetch(url);
  assert.equal(page.status,200);
  assert.equal(page.headers.get("cache-control"),"no-store");
  assert.equal(page.headers.get("referrer-policy"),"no-referrer");
  assert.match(page.headers.get("content-security-policy"),/frame-ancestors 'none'/);
  const html = await page.text();
  assert.match(html,/id="sample-data"><\/script>/);
  assert.doesNotMatch(html,/gpt-6\.3-astra|claude-opus|workstation/);
  assert.match(html,/new EventSource\("events"\)/);
  assert(!html.includes(url.pathname));
  assert.equal((await fetch(url.origin)).status,404);
  assert.equal((await fetch(url + "events",{method:"POST"})).status,404);
  assert.equal((await fetch(url + "retry",{method:"POST",headers:{
    Origin:url.origin,"X-TurboTokens-Action":"retry",
  }})).status,404);
  assert.equal((await fetch(url + "events",{headers:{Origin:"https://example.org"}})).status,404);
  const status = await new Promise((resolve,reject)=>{
    get(url,{headers:{Host:"example.org"}},res=>{
      res.resume();
      resolve(res.statusCode);
    }).on("error",reject);
  });
  assert.equal(status,404);
});

test("retry needs the private path, the same origin and an empty, intentional request", async t=>{
  const calls = [];
  const viewer = await startMonitor({retry:(...args)=>calls.push(args)});
  t.after(()=>viewer.close());
  const url = new URL(viewer.url);
  const method = "POST";
  const headers = {Origin:url.origin,"X-TurboTokens-Action":"retry"};
  for (const [path,options] of [
    ["retry",{}], ["retry",{method}], ["retry",{method,headers:{Origin:url.origin}}],
    ["retry",{method,headers:{"X-TurboTokens-Action":"retry"}}],
    ["retry",{method,headers:{...headers,Origin:"https://example.com"}}],
    ["retry?host=other",{method,headers}], ["retry",{method,headers,body:"other"}],
    ["/retry",{method,headers}], ["retry/",{method,headers}], ["events",{method,headers}],
  ]) assert.equal((await fetch(new URL(path,url),options)).status,404);
  assert.equal(calls.length,0);
  assert.equal((await fetch(url + "retry",{method,headers})).status,204);
  assert.deepEqual(calls,[[]]);
});

test("browser clients get the latest snapshot, then each replacement over one connection", {timeout:10000}, async t=>{
  const viewer = await startMonitor();
  t.after(()=>viewer.close());
  const send = i => viewer.publish({totalTokens:i},i);
  send(100);
  send(120);
  const page = await fetch(viewer.url + "events");
  assert.equal(page.status,200);
  assert.match(page.headers.get("content-type"),/^text\/event-stream/);
  const stream = page.body.pipeThrough(new TextDecoderStream()).getReader();
  let bytes = "";
  async function next() {
    while (!bytes.includes("\n\n")) {
      const chunk = await stream.read();
      assert(!chunk.done);
      bytes += chunk.value;
    }
    const [line,...rest] = bytes.split("\n\n");
    bytes = rest.join("\n\n");
    assert.ok(line.startsWith("data: "));
    return JSON.parse(line.slice(6));
  }
  assert.deepEqual(await next(),{at:120,report:{totalTokens:120}});
  send(80);
  assert.deepEqual(await next(),{at:80,report:{totalTokens:80}});
  await stream.cancel();
});
