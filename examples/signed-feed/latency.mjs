// Run a finite, synthetic test against the same verifier as candles --follow.
// Nothing reads the user's agent logs or signs with the user's recording key.
import assert from "node:assert/strict";
import { generateKeyPairSync, sign } from "node:crypto";
import { appendFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { candles } from "./candles.mjs";
import { head, message } from "./verify.mjs";

const dir = mkdtempSync(join(tmpdir(), "output-latency-"));
const file = join(dir, "feed.ndjson");
const { publicKey, privateKey } = generateKeyPairSync("ed25519");
const key = publicKey.export({ format: "der", type: "spki" }).subarray(-32).toString("hex");

let last;
function line(state, output) {
  const frame = { pubkey: key, seq: last ? last.seq + 1 : 0,
    ts: Math.max(Date.now(), (last?.ts ?? 0) + 1), output,
    prev: last ? head(last) : "0".repeat(64), state };
  frame.sig = sign(null, message(frame), privateKey).toString("hex");
  last = frame;
  return JSON.stringify(frame) + "\n";
}

const reader = candles(file, key, { follow: true });
const elapsed = [];
let volume = 0;
async function update() {
  for (;;) {
    const { value } = await reader.next();
    if (value.type !== "bar") return value;
    volume += value.volume;
  }
}

try {
  writeFileSync(file, line("open", 0), { mode: 0o600 });
  assert.equal((await update()).seq, 0);
  // One append per acknowledgement. Only verified updates count as samples.
  for (let seq = 1; seq <= 200; seq++) {
    const pending = update();
    appendFileSync(file, line("tick", seq));
    const start = performance.now();
    const row = await pending;
    elapsed.push(performance.now() - start);
    assert.equal(row.seq, seq);
    assert.equal(volume + row.volume, seq);
  }
  appendFileSync(file, line("cancel", 200));
  assert.equal((await update()).type, "void");
  elapsed.sort((a, b) => a - b);
  const percentile = p => Number(elapsed[Math.ceil(p * elapsed.length) - 1].toFixed(3));
  console.log(JSON.stringify({
    metric: "signed append to verified candle update (ms)", samples: elapsed.length,
    p50: percentile(0.5), p95: percentile(0.95), p99: percentile(0.99), max: percentile(1),
  }));
} finally {
  await reader.return();
  rmSync(dir, { recursive: true, force: true });
}
