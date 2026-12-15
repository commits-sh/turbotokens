import assert from "node:assert/strict";
import { generateKeyPairSync, sign, verify } from "node:crypto";
import test from "node:test";
import { ed25519Instruction } from "./solana.mjs";
import { message } from "./verify.mjs";

const { privateKey, publicKey } = generateKeyPairSync("ed25519");
const frame = {
  pubkey: publicKey.export({ format: "der", type: "spki" }).subarray(-32).toString("hex"),
  seq: 0, ts: 1_800_000_000_000, output: 0, prev: "00".repeat(32), state: "open",
};
frame.sig = sign(null, message(frame), privateKey).toString("hex");

test("the Solana instruction embeds the exact Mac message and one Ed25519 signature", () => {
  const { programAddress, data } = ed25519Instruction(frame);
  assert.equal(programAddress, "Ed25519SigVerify111111111111111111111111111");
  const buf = Buffer.from(data);
  const bytes = message(frame);
  assert.equal(buf.length, 112 + bytes.length);
  assert.equal(buf[0], 1);
  assert.equal(buf[1], 0);
  const fields = Array.from({ length: 7 }, (_, i) => buf.readUInt16LE(2 + i * 2));
  assert.deepEqual(fields, [48, 65535, 16, 65535, 112, bytes.length, 65535]);
  assert.equal(buf.subarray(16, 48).toString("hex"), frame.pubkey);
  assert.equal(buf.subarray(48, 112).toString("hex"), frame.sig);
  assert.deepEqual(buf.subarray(112), bytes);
  assert.ok(verify(null, buf.subarray(112), publicKey, buf.subarray(48, 112)));
  buf[112] ^= 1;
  assert.equal(verify(null, buf.subarray(112), publicKey, buf.subarray(48, 112)), false);
});

test("reject truncated, overlong and noncanonical hex before encoding", () => {
  for (const name of ["pubkey", "sig"]) {
    const value = frame[name];
    for (const invalid of [null, value.slice(1), value + "0", "F" + value.slice(1), "z" + value.slice(1)]) {
      assert.throws(() => ed25519Instruction({ ...frame, [name]: invalid }), /hex/);
    }
  }
});
