import { once } from "node:events";
import { pathToFileURL } from "node:url";
import { observations, windowMs } from "./verify.mjs";

const width = 15_000;
const second = 1_000;

// A jump enters the trailing rate at its signed timestamp and leaves exactly
// one second later. Process simultaneous changes together, even on a boundary.
// At most one nonzero jump per millisecond survives verification.
class Series {
  #bar;
  #until;
  #output = 0;
  #rate = 0;
  #expires = new Map();

  *advance({ seq, ts, output, status, mode }) {
    if (status === "void") {
      yield { type: "void", mode, seq, ts };
      return;
    }
    this.#until ??= ts + windowMs;
    const closing = status !== "pending";
    const through = closing ? this.#until : ts;
    const delta = output - this.#output;
    this.#output = output;

    for (;;) {
      const expiry = this.#expires.keys().next().value ?? Infinity;
      const at = Math.min(through, expiry, this.#bar?.end ?? Infinity);
      if (this.#bar?.end === at) {
        yield { type: "bar", mode, seq, ...this.#bar };
        this.#bar = undefined;
      }
      if (closing && at === through) {
        yield { type: "complete", mode, seq, ts, through, output };
        return;
      }
      if (expiry === at) {
        this.#rate -= this.#expires.get(at);
        this.#expires.delete(at);
      }
      const added = at === ts ? delta : 0;
      if (added) {
        this.#rate += added;
        if (this.#until - at > second) this.#expires.set(at + second, added);
      }
      const rate = this.#rate;
      if (!this.#bar) {
        const start = at - at % width;
        const end = Math.min(start + width, this.#until);
        this.#bar = { start, from: at, end, partial: end - at !== width,
          open: rate, high: rate, low: rate, close: rate, volume: 0 };
      }
      const bar = this.#bar;
      bar.volume += added;
      bar.high = Math.max(bar.high, rate);
      bar.low = Math.min(bar.low, rate);
      bar.close = rate;
      if (at === through) {
        yield { type: "update", mode, seq, ts, ...bar };
        return;
      }
    }
  }
}

export async function* candles(file, key, options) {
  const series = new Series();
  for await (const observation of observations(file, key, options)) yield* series.advance(observation);
}

async function main(args) {
  const follow = args[0] === "--follow";
  const [file, key, ...extra] = follow ? args.slice(1) : args;
  if (!file || !key || extra.length) throw Error("Usage: node candles.mjs [--follow] FILE_OR_- PINNED_KEY_HEX");
  for await (const row of candles(file, key, { follow })) {
    if (!process.stdout.write(JSON.stringify(row) + "\n")) await once(process.stdout, "drain");
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { await main(process.argv.slice(2)); }
  catch (error) { console.error("Discard pending candles.", error.message); process.exitCode = 1; }
}

// An explicitly unsigned, deterministic hour to explore the chart offline.
// Keep sample generation separate from the verified file and pipe inputs.
export function* sampleCandles() {
  const series = new Series();
  const start = 1_800_000_000_000;
  let output = 0, seed = 87;
  for (let seq = 0; seq <= 3600; seq++) {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    const noise = seed / 4294967296;
    const load = 37 + 18 * Math.sin(seq / 140) + 16 * Math.sin(seq / 47);
    const complete = seq === 3600;
    if (seq && !complete) output += Math.max(0, Math.round(load + (noise - 0.5) * 26));
    yield* series.advance({ seq, ts: start + seq * 1000, mode: "sample", output,
      status: complete ? "complete" : "pending" });
  }
}
