import assert from "node:assert/strict";
import { generateKeyPairSync, sign } from "node:crypto";
import { appendFileSync, mkdtempSync, renameSync, rmSync, truncateSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { candles } from "./candles.mjs";
import { head, message, observations } from "./verify.mjs";
import { followFile } from "./follow.mjs";

function fixture(t, ts = Date.now()) {
  const dir = mkdtempSync(join(tmpdir(), "follow-"));
  const file = join(dir, "feed.ndjson");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const key = publicKey.export({ format: "der", type: "spki" }).subarray(-32).toString("hex");
  let previous;
  function line(state, output) {
    const frame = { pubkey: key, seq: previous ? previous.seq + 1 : 0, ts: ts++,
      prev: previous ? head(previous) : "0".repeat(64), state, output };
    frame.sig = sign(null, message(frame), privateKey).toString("hex");
    previous = frame;
    return JSON.stringify(frame) + "\n";
  }
  writeFileSync(file, line("open", 0));
  return { file, key, line };
}

test("watch from opening, hold split lines and drain coalesced appends in order", { timeout: 12_000 }, async t => {
  // Stay within one candle even when the test starts at a UTC boundary.
  const { file, key, line } = fixture(t, Math.floor(Date.now() / 15_000) * 15_000);
  const reader = candles(file, key, { follow: true });
  t.after(() => reader.return());
  const first = await reader.next();
  assert.equal(first.value.mode, "local");
  assert.equal(first.value.seq, 0);
  const tick = line("tick", 23);
  const next = reader.next();
  appendFileSync(file, tick.slice(0, 17));
  // Give the file notification a chance to arrive while JSON is incomplete.
  await new Promise(resolve => setTimeout(resolve, 50));
  appendFileSync(file, tick.slice(17) + line("tick", 35));
  assert.equal((await next).value.volume, 23);
  appendFileSync(file, line("tick", 43) + line("cancel", 43));
  assert.equal((await reader.next()).value.volume, 35);
  assert.equal((await reader.next()).value.volume, 43);
  assert.equal((await reader.next()).value.type, "void");
  assert.equal((await reader.next()).done, true);
});

test("a stale opening cannot pass as live and replay never waits for appends", async t => {
  const { file, key } = fixture(t, Date.now() - 31_000);
  await assert.rejects(observations(file, key, { follow: true }).next(), /Stale/);
  await assert.rejects(Array.fromAsync(observations(file, key)), /Incomplete/);
  await assert.rejects(observations("-", key, { follow: true }).next(), /recording file/);
});

test("a partial, stalled file can be aborted without another write", async t => {
  const { file } = fixture(t);
  const controller = new AbortController();
  const reader = followFile(file, controller.signal);
  await reader.next();
  const waiting = reader.next();
  controller.abort(Error("Expired."));
  await assert.rejects(waiting, /Expired/);
});

test("replacement and truncation cannot silently restart a recording", { timeout: 12_000 }, async t => {
  for (const replace of [true, false]) {
    const { file, key } = fixture(t);
    const reader = observations(file, key, { follow: true });
    await reader.next();
    if (replace) renameSync(file, file + ".old");
    else truncateSync(file);
    await assert.rejects(reader.next(), /moved|replaced|truncated|ENOENT/);
  }
});

test("a rename notification that leaves the same open file in place still drains writes", async t => {
  const { file, key, line } = fixture(t);
  const reader = observations(file, key, { follow: true });
  const opening = await reader.next();
  assert.equal(opening.value.seq, 0);
  // The watcher may see delayed or coalesced notifications. At read time the
  // path again identifies the original descriptor and its contents grew.
  renameSync(file, file + ".paused");
  renameSync(file + ".paused", file);
  appendFileSync(file, line("tick", 39) + line("cancel", 39));
  const rows = await Array.fromAsync(reader);
  assert.deepEqual(rows.map(row => row.output), [39, 39]);
  assert.equal(rows.at(-1).status, "void");
});
