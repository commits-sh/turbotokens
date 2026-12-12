import assert from "node:assert/strict";
import { get } from "node:http";
import test from "node:test";
import { startMonitor } from "./monitor.mjs";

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
