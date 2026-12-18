import assert from "node:assert/strict";
import { generateKeyPairSync, sign } from "node:crypto";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { candles } from "./candles.mjs";
import { head, message, windowMs } from "./verify.mjs";

const { privateKey, publicKey } = generateKeyPairSync("ed25519");
const key = publicKey.export({ format: "der", type: "spki" }).subarray(-32).toString("hex");
const start = 1_800_000_000_000;

function recording(t, offset = 0) {
  const directory = mkdtempSync(join(tmpdir(), "candles-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const file = join(directory, "test.ndjson");
  const frames = [];
  function append(ms, increment = 0, state = "tick") {
    const last = frames.at(-1);
    const frame = { seq: frames.length, pubkey: key, ts: start + ms,
      output: (last?.output ?? 0) + increment, prev: last ? head(last) : "0".repeat(64), state };
    frame.sig = sign(null, message(frame), privateKey).toString("hex");
    frames.push(frame);
  }
  append(offset, 0, "open");
  function finish(late = 0) {
    const end = offset + windowMs;
    while (start + end + late - frames.at(-1).ts > 30_000) append(Math.min(end - 1, frames.at(-1).ts - start + 20_000));
    append(end + late, 0, "close");
  }
  function read(pin = key) {
    writeFileSync(file, frames.map(item => JSON.stringify(item)).join("\n") + "\n");
    return Array.fromAsync(candles(file, pin));
  }
  return { append, finish, frames, read };
}

const bars = rows => rows.filter(row => row.type === "bar");
const values = ({ open, high, low, close, volume }) => [open, high, low, close, volume];

test("a one-millisecond peak survives and a boundary jump belongs only to the new bar", async t => {
  const r = recording(t);
  r.append(13_899, 5);
  r.append(14_898, 7);
  r.append(15_000, 4);
  r.append(15_898, 9);
  r.append(16_000, 2);
  r.finish();
  const rows = await r.read();
  const closed = bars(rows);
  assert.equal(closed.length, 240);
  assert.deepEqual(values(closed[0]), [0, 12, 0, 7, 12]);
  assert.deepEqual(values(closed[1]), [11, 13, 0, 0, 15]);
  // Exactly as seven expire, nine arrive. There is no intermediate dip or peak.
  assert.deepEqual(values(rows.find(row => row.ts === start + 15_898)), [11, 13, 11, 13, 13]);
  assert.equal(closed.reduce((sum, row) => sum + row.volume, 0), 27);
  assert.equal(rows.at(-1).type, "complete");
});

test("a heartbeat can cross two boundaries, including simultaneous expiry at the open", async t => {
  const r = recording(t);
  r.append(14_000, 12);
  r.append(44_000);
  r.append(44_500, 4);
  r.finish();
  const closed = bars(await r.read());
  assert.deepEqual(values(closed[0]), [0, 12, 0, 12, 12]);
  assert.deepEqual(values(closed[1]), [0, 0, 0, 0, 0]);
  assert.deepEqual(values(closed[2]), [0, 4, 0, 4, 4]);
  assert.deepEqual(values(closed[3]), [4, 4, 0, 0, 0]);
});

test("partial edges cover exactly an hour even with a late closing frame", async t => {
  const r = recording(t, 14_999);
  r.append(15_000, 3);
  r.finish(12_345);
  const rows = await r.read();
  const closed = bars(rows);
  assert.equal(closed.length, 241);
  assert.equal(closed.filter(row => row.partial).length, 2);
  assert.equal(closed[0].start, start);
  assert.equal(closed[0].from, start + 14_999);
  assert.equal(closed.at(-1).end, start + windowMs + 14_999);
  assert.equal(closed.reduce((ms, row) => ms + row.end - row.from, 0), windowMs);
  assert.equal(rows.at(-1).through, closed.at(-1).end);
});

test("a cancelled, missing, corrupt or stale observation never fills a gap", async t => {
  const r = recording(t);
  r.append(5_000, 3);
  await assert.rejects(r.read(), /Incomplete/);
  await assert.rejects(r.read("00".repeat(32)), /Unexpected/);
  r.append(35_001, 8);
  await assert.rejects(r.read(), /Stale/);
  r.frames.pop();
  r.append(35_001, 0, "cancel");
  const rows = await r.read();
  assert.equal(rows.at(-1).type, "void");
  assert.equal(bars(rows).length, 0);
  r.frames[1].output++;
  await assert.rejects(r.read(), /signature/);
});

test("trailing records invalidate a closing frame before the final bar or complete event", async t => {
  const r = recording(t);
  r.finish();
  r.frames.push(r.frames.at(-1));
  await assert.rejects(r.read(), /continuity/);
});
