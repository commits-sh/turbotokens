import assert from "node:assert/strict";
import { generateKeyPairSync, sign } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { head, message, OutputRound, verifyFrame } from "./verify.mjs";

const { privateKey, publicKey } = generateKeyPairSync("ed25519");
const pubkey = publicKey.export({ format: "der", type: "spki" }).subarray(-32).toString("hex");
const start = 1_800_000_000_000;
function frame(prev, changes) {
  const body = {
    pubkey, seq: prev ? prev.seq + 1 : 0, ts: prev ? prev.ts + 30_000 : start,
    output: prev?.output ?? 0, prev: prev ? head(prev) : "0".repeat(64),
    state: prev ? "tick" : "open", ...changes,
  };
  return { ...body, sig: sign(null, message(body), privateKey).toString("hex") };
}
function hour(output) {
  const frames = [frame()];
  for (let i = 1; i < 120; i++) frames.push(frame(frames.at(-1), { output }));
  frames.push(frame(frames.at(-1), { state: "close" }));
  return frames;
}

test("the local threshold is inclusive and requires the entire hour", () => {
  for (const [value, status] of [[0, "no"], [9_999, "no"], [10_000, "yes"]]) {
    const round = new OutputRound(pubkey);
    const frames = hour(value);
    for (const item of frames.slice(0, -1)) assert.equal(round.accept(item).status, "pending");
    assert.equal(round.accept(frames.at(-1)).status, status);
  }
});

test("wrong key, extra fields, tampering, omitted readings and rollback cannot verify", () => {
  const a = frame(), b = frame(a, { output: 24 }), c = frame(b);
  assert.throws(() => verifyFrame(a, "ff".repeat(32)));
  assert.throws(() => verifyFrame({ ...a, path: "/private" }, pubkey));
  assert.throws(() => verifyFrame({ ...b, output: 25 }, pubkey, a));
  assert.throws(() => verifyFrame(c, pubkey, a));
  assert.throws(() => verifyFrame(frame(b, { output: 23 }), pubkey, b));
  assert.throws(() => verifyFrame(frame(b, { ts: b.ts }), pubkey, b));
  assert.throws(() => verifyFrame(frame(b, { prev: a.prev }), pubkey, b));
  assert.throws(() => verifyFrame(frame(b, { ts: b.ts + 30_001 }), pubkey, b));
  assert.throws(() => verifyFrame(frame(b, { state: "close", output: 55 }), pubkey, b));
});

test("cancel, early close, late tick, stale or future data cannot declare an outcome", () => {
  const first = frame();
  for (const now of [start + 30_001, start - 5_001]) {
    const round = new OutputRound(pubkey);
    assert.throws(() => round.accept(first, now));
    assert.equal(round.status, "void");
    assert.throws(() => round.accept(first, start));
  }
  const stopped = new OutputRound(pubkey);
  stopped.accept(first);
  assert.equal(stopped.accept(frame(first, { state: "cancel" })).status, "void");
  const early = new OutputRound(pubkey);
  early.accept(first);
  assert.throws(() => early.accept(frame(first, { state: "close" })));
  const late = new OutputRound(pubkey);
  const history = hour(11_222).slice(0, -1);
  for (const item of history) late.accept(item);
  assert.throws(() => late.accept(frame(history.at(-1))));
});

test("a truncated recording or a second closing record never prints a result", t => {
  const dir = mkdtempSync(join(tmpdir(), "feed-check-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const file = join(dir, "feed.ndjson");
  const complete = hour(11_000);
  for (const rows of [complete.slice(0, -1), [...complete, complete.at(-1)]]) {
    writeFileSync(file, rows.map(row => JSON.stringify(row)).join("\n"));
    for (const name of ["verify", "solana"]) {
      const cli = fileURLToPath(new URL("./" + name + ".mjs", import.meta.url));
      const result = spawnSync(process.execPath, [cli, file, pubkey], { encoding: "utf8", timeout: 5000 });
      assert.equal(result.status, 1);
      assert.doesNotMatch(result.stdout, /"(yes|no)"/);
    }
  }
});
