import { createHash, createPublicKey, verify } from "node:crypto";
import { createReadStream } from "node:fs";
import { followFile } from "./follow.mjs";
import { pathToFileURL } from "node:url";

const hex = (s, n) => typeof s === "string" && s.length === n * 2 && /^[0-9a-f]+$/.test(s);
const count = n => Number.isSafeInteger(n) && n >= 0 && !Object.is(n, -0);
export const windowMs = 3_600_000;
const maxGap = 30_000;

export function message({ pubkey, seq, ts, output, prev, state }) {
  if (!hex(pubkey, 32) || !hex(prev, 32) || !count(seq) || !count(ts) || !count(output) ||
      !["open", "tick", "close", "cancel"].includes(state)) throw Error("Invalid feed fields.");
  return Buffer.from(["commits.sh/claude-codex-output/v1", pubkey, seq, ts, output, prev, state].join("|"));
}

export const head = frame => createHash("sha256").update(message(frame)).digest("hex");

export function verifyFrame(frame, key, previous = null) {
  if (!frame || frame.pubkey !== key || !hex(key, 32)) throw Error("Unexpected feed key.");
  if (Object.keys(frame).sort().join(",") !== "output,prev,pubkey,seq,sig,state,ts" || !hex(frame.sig, 64))
    throw Error("Invalid frame.");
  const publicKey = createPublicKey({ key: Buffer.from("302a300506032b6570032100" + key, "hex"),
    type: "spki", format: "der" });
  if (!verify(null, message(frame), publicKey, Buffer.from(frame.sig, "hex"))) throw Error("Invalid signature.");
  if (!previous) {
    if (frame.state !== "open" || frame.seq || frame.output || frame.prev !== "0".repeat(64))
      throw Error("Missing opening frame.");
  } else {
    if (previous.pubkey !== key || ["close", "cancel"].includes(previous.state) || frame.state === "open" ||
        previous.seq + 1 !== frame.seq || head(previous) !== frame.prev || frame.ts <= previous.ts ||
        frame.output < previous.output) throw Error("Broken stream continuity.");
    if (frame.state !== "cancel" && frame.ts - previous.ts > maxGap) throw Error("Stale feed.");
    if (frame.state !== "tick" && frame.output !== previous.output) throw Error("Invalid final count.");
  }
  return Object.freeze({ ...frame });
}

// A local, no-stakes replay rule. A public market would additionally need a
// trusted clock, pinned opening, independent data checks and availability rules.
export class OutputRound {
  #key;
  #last;
  #start;
  #invalid = false;
  constructor(key) { this.#key = key; }
  accept(frame, receivedAt) {
    if (this.#invalid) throw Error("Round void.");
    this.#invalid = true; // Never resume after a rejected frame.
    const next = verifyFrame(frame, this.#key, this.#last);
    if (receivedAt !== undefined && (!count(receivedAt) || receivedAt - next.ts > maxGap || next.ts - receivedAt > 5_000))
      throw Error("Stale or future observation.");
    this.#start ??= next.ts;
    if (!count(this.#start + windowMs)) throw Error("Invalid recording window.");
    if (next.state !== "cancel" && (next.state === "close") !== (next.ts - this.#start >= windowMs))
      throw Error("Wrong close time.");
    this.#last = next;
    this.#invalid = false;
    return { seq: next.seq, ts: next.ts, output: next.output, status: this.status };
  }
  get status() {
    if (this.#invalid || this.#last?.state === "cancel") return "void";
    if (this.#last?.state !== "close") return "pending";
    return this.#last.output >= 10_000 ? "yes" : "no";
  }
}

// Mac writes newline-terminated UTF-8 JSON. No partial line can be a live
// observation. The seven fields fit comfortably in 4 KiB even at maximum count.
async function* lines(input, live) {
  let pending = "";
  for await (const chunk of input) {
    const pieces = chunk.toString("utf8").split("\n");
    pieces[0] = pending + pieces[0];
    pending = pieces.pop();
    if (pending.length > 4096 || pieces.some(line => line.length > 4096)) throw Error("Oversized frame.");
    yield* pieces;
  }
  if (pending && !live) yield pending;
}

export async function* observations(file, key, { follow = false } = {}) {
  if (!file || !hex(key, 32)) throw Error("Expected a file or - and a pinned public key.");
  if (follow && file === "-") throw Error("Follow requires a recording file.");
  const live = follow || file === "-";
  const controller = new AbortController();
  const input = follow ? followFile(file, controller.signal) : live ? process.stdin : createReadStream(file);
  const round = new OutputRound(key);
  let terminal, deadline;
  function armDeadline(delay) {
    clearTimeout(deadline);
    deadline = setTimeout(() => {
      const error = Error("Feed stopped responding.");
      if (follow) controller.abort(error);
      else input.destroy(error);
    }, delay);
  }
  if (live) armDeadline(maxGap);
  try {
    for await (const line of lines(input, live)) {
      let frame;
      try { frame = JSON.parse(line); }
      catch { throw Error("Invalid frame JSON."); }
      const update = round.accept(frame, live ? Date.now() : undefined);
      const record = { mode: live ? "local" : "replay", ...update };
      if (update.status !== "pending") {
        // In a file, trailing data makes a premature outcome invalid.
        terminal = record;
        if (live) break;
      } else {
        if (live) armDeadline(Math.min(maxGap, update.ts + maxGap - Date.now()));
        yield record;
      }
    }
    if (!terminal) throw Error("Incomplete round. No outcome.");
    yield terminal;
  } finally {
    clearTimeout(deadline);
    if (file === "-") input.pause();
  }
}

async function main(args) {
  const follow = args[0] === "--follow";
  const [file, key, ...extra] = follow ? args.slice(1) : args;
  if (!file || !hex(key, 32) || extra.length) throw Error("Usage: node verify.mjs [--follow] FILE_OR_- PINNED_KEY_HEX");
  for await (const update of observations(file, key, { follow })) console.log(JSON.stringify(update));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { await main(process.argv.slice(2)); }
  catch (error) { console.error("No valid outcome.", error.message); process.exitCode = 1; }
}
