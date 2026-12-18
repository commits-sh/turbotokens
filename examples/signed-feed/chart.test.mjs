import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";
import { startChart } from "./chart.mjs";
import { candles, sampleCandles } from "./candles.mjs";

async function connect(t, viewer) {
  const response = await fetch(viewer.url + "events");
  assert.equal(response.status, 200);
  const stream = response.body.pipeThrough(new TextDecoderStream()).getReader();
  t.after(() => stream.cancel());
  let pending = "";
  return async () => {
    while (!pending.includes("\n\n")) {
      const event = await stream.read();
      assert(!event.done);
      pending += event.value;
    }
    const [first, ...rest] = pending.split("\n\n");
    pending = rest.join("\n\n");
    return JSON.parse(first.slice(6)).report;
  };
}

test("only the pinned recording populates a reconnect, including its final candle", async t => {
  const viewer = await startChart();
  t.after(() => viewer.close());
  const url = new URL(viewer.url);
  assert.equal(url.hostname, "127.0.0.1");
  const response = await fetch(url);
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.match(response.headers.get("content-security-policy"), /connect-src 'self'/);
  assert.match(await response.text(), /Output rate/);
  assert.equal((await fetch(url + "retry", { method: "POST" })).status, 404);
  const key = readFileSync(new URL("./README.md", import.meta.url), "utf8")
    .match(/^key=([a-f0-9]{64})$/m)[1];
  const file = new URL("./demo.ndjson", import.meta.url);
  for await (const row of candles(file, key)) viewer.accept(row);
  const report = await (await connect(t, viewer))();
  assert.equal(report.row.type, "complete");
  assert.equal(report.row.mode, "replay");
  assert.equal(report.history.length, 240);
  assert.equal(report.history.reduce((n,b) => n + b.volume, 0), 10_052);
  assert.doesNotMatch(JSON.stringify(report), /pubkey|sig"|prev"|\.ndjson|sample/);
  assert.throws(() => viewer.accept(report.row));
});

test("connected tabs receive only changed bars, then discard everything on cancel", async t => {
  const viewer = await startChart();
  t.after(() => viewer.close());
  const next = await connect(t, viewer);
  const seq = 1, mode = "local", ts = Date.now();
  const row = { type:"update", mode, seq, ts, start:0, volume:12 };
  viewer.accept(row);
  assert.deepEqual(await next(), { row, closed:[] });
  const bar = { ...row, type:"bar" };
  viewer.accept(bar);
  const update = { ...row, seq:2, start:15_000, volume:3 };
  viewer.accept(update);
  assert.deepEqual(await next(), { row:update, closed:[bar] });
  const cancel = { type:"void", mode, seq:3, ts };
  viewer.accept(cancel);
  assert.deepEqual(await next(), { row:cancel, closed:[] });
  assert.deepEqual(await (await connect(t,viewer))(), { row:cancel, history:[] });
});

test("all three chart intervals preserve the same volume, extrema and endpoints", () => {
  const html = readFileSync(new URL("./chart.html", import.meta.url), "utf8");
  const fn = html.match(/function combine[\s\S]*?\n}/)[0];
  const combine = runInNewContext("(" + fn + ")");
  const demo = [...sampleCandles()];
  const rows = demo.filter(row => row.type === "bar");
  assert(demo.every(row => row.mode === "sample"));
  for (const seconds of [15,60,300]) {
    const bars = combine(rows, seconds * 1000);
    assert.equal(bars.length, 3600 / seconds);
    assert.equal(bars.reduce((n,b) => n + b.volume, 0), demo.at(-1).output);
    for (const bar of bars) {
      const source = rows.filter(r => r.start >= bar.start && r.start < bar.end);
      assert.equal(bar.high, Math.max(...source.map(b => b.high)));
      assert.equal(bar.low, Math.min(...source.map(b => b.low)));
      assert.equal(bar.open, source[0].open);
      assert.equal(bar.close, source.at(-1).close);
    }
  }
});
