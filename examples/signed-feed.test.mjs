// Include the standalone verifier in the ordinary examples test suite.
import "./signed-feed/verify.test.mjs";
import "./signed-feed/solana.test.mjs";
import "./signed-feed/candles.test.mjs";
import "./signed-feed/follow.test.mjs";
import "./signed-feed/chart.test.mjs";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { OutputRound } from "./signed-feed/verify.mjs";

test("the independently signed Mac example matches the documented key and outcome", () => {
  const read = name => readFileSync(new URL("./signed-feed/" + name, import.meta.url), "utf8");
  const key = read("README.md").match(/^key=([a-f0-9]{64})$/m)[1];
  const round = new OutputRound(key);
  const updates = read("demo.ndjson").trim().split("\n").map(line => round.accept(JSON.parse(line)));
  assert.equal(updates.length, 361);
  assert.equal(updates.at(-1).output, 10_052);
  assert.equal(round.status, "yes");
});

test("the signed Mac recording yields 240 bars without losing or multiplying volume", async () => {
  const { candles } = await import("./signed-feed/candles.mjs");
  const file = new URL("./signed-feed/demo.ndjson", import.meta.url);
  const key = readFileSync(new URL("./signed-feed/README.md", import.meta.url), "utf8")
    .match(/^key=([a-f0-9]{64})$/m)[1];
  const rows = await Array.fromAsync(candles(file, key));
  const closed = rows.filter(row => row.type === "bar");
  assert.equal(closed.length, 240);
  assert.equal(closed.reduce((sum, bar) => sum + bar.volume, 0), 10_052);
  assert.equal(rows.at(-1).type, "complete");
  assert.equal(rows.at(-1).output, 10_052);
});
