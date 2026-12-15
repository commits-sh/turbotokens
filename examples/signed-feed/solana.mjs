import { createReadStream } from "node:fs";
import { createRequire } from "node:module";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { message, OutputRound } from "./verify.mjs";

const programAddress = "Ed25519SigVerify111111111111111111111111111";
const currentInstruction = 0xffff;
const keyOffset = 16; // Count, padding and seven little-endian u16s.
const signatureOffset = keyOffset + 32;
const messageOffset = signatureOffset + 64;

// The native precompile verifies one signature against these exact bytes.
// Feed key pinning and continuity belong to verifyFrame. A consuming market
// must also bind the expected key, signed message and round in its own rules.
export function ed25519Instruction(frame) {
  if (typeof frame?.pubkey !== "string" || !/^[a-f0-9]{64}$/.test(frame.pubkey) ||
      typeof frame.sig !== "string" || !/^[a-f0-9]{128}$/.test(frame.sig)) {
    throw Error("Expected a 32-byte key and a 64-byte signature in lowercase hex.");
  }
  const bytes = message(frame);
  const header = Buffer.alloc(keyOffset);
  header[0] = 1;
  const offsets = [
    signatureOffset, currentInstruction,
    keyOffset, currentInstruction,
    messageOffset, bytes.length, currentInstruction,
  ];
  offsets.forEach((value, i) => header.writeUInt16LE(value, 2 + i * 2));
  const data = Buffer.concat([header, Buffer.from(frame.pubkey, "hex"), Buffer.from(frame.sig, "hex"), bytes]);
  return { programAddress, data };
}

async function run([file, pinnedKey, ...extra]) {
  if (!file || !pinnedKey || extra.length) throw Error("Usage: node solana.mjs FILE.ndjson PINNED_PUBLIC_KEY_HEX");
  const round = new OutputRound(pinnedKey);
  let last = null;
  let count = 0;
  const lines = createInterface({ input: createReadStream(file), crlfDelay: Infinity });
  for await (const line of lines) {
    let frame;
    try { frame = JSON.parse(line); }
    catch { throw Error("Invalid frame JSON on line " + (count + 1)); }
    round.accept(frame);
    last = frame;
    count++;
  }
  if (!last || last.state !== "close") throw Error("A complete hour is required.");

  // Optional CLI dependencies only. No public network or persistent wallet.
  const require = createRequire(import.meta.url);
  const { LiteSVM, FailedTransactionMetadata } = require("litesvm");
  const kit = require("@solana/kit");
  const svm = new LiteSVM().withPrecompiles();
  const payer = await kit.generateKeyPairSigner();
  svm.airdrop(payer.address, kit.lamports(1_000_000n));

  async function execute(instruction) {
    const tx = await kit.pipe(
      kit.createTransactionMessage({ version: 0 }),
      t => kit.setTransactionMessageFeePayerSigner(payer, t),
      t => svm.setTransactionMessageLifetimeUsingLatestBlockhash(t),
      t => kit.appendTransactionMessageInstruction(instruction, t),
      kit.signTransactionMessageWithSigners,
    );
    return svm.sendTransaction(tx);
  }

  const instruction = ed25519Instruction(last);
  const result = await execute(instruction);
  if (result instanceof FailedTransactionMetadata) throw Error("Solana rejected the signed frame.");
  // Change only the feed signature, then re-sign the transaction with the payer.
  const damaged = ed25519Instruction(last);
  damaged.data[signatureOffset] ^= 1;
  const rejected = await execute(damaged);
  const error = rejected instanceof FailedTransactionMetadata && rejected.err();
  // Require the precompile's InvalidSignature, not an unrelated runtime failure.
  if (error?.index !== 0 || error.err().code !== 2) throw Error("Expected a signature rejection.");
  return {
    network: "local LiteSVM", verifiedFrames: count, solanaVerifiedSequence: last.seq,
    state: last.state, output: last.output, localOutcome: round.status, changedSignatureRejected: true,
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { console.log(JSON.stringify(await run(process.argv.slice(2)))); }
  catch (error) { console.error(error.message); process.exitCode = 1; }
}
