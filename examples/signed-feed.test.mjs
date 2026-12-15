// Include the standalone verifier in the ordinary examples test suite.
import "./signed-feed/verify.test.mjs";
import "./signed-feed/solana.test.mjs";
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
