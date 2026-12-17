import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { startLocalPage } from "../monitor.mjs";
import { candles, sampleCandles } from "./candles.mjs";

export async function startChart() {
  const page = readFileSync(new URL("./chart.html", import.meta.url), "utf8");
  const monitor = await startLocalPage(page);
  const history = new Map();
  let terminal = false;
  let closed = [];
  return {
    url: monitor.url,
    close: monitor.close,
    accept(row) {
      if (terminal) throw Error("Chart already closed.");
      if (row.type === "update" || row.type === "bar") {
        history.set(row.start, row);
        // Send every bar crossed by one observation together. No intermediate
        // state can be mistaken for a stale reading between UTC boundaries.
        if (row.type === "bar") {
          closed.push(row);
          return;
        }
      } else {
        terminal = true;
        if (row.type !== "complete") history.clear();
      }
      if (row.type === "void") closed = [];
      monitor.publish({ row, closed }, Date.now(), () => ({ row, history: [...history.values()] }));
      closed = [];
    },
  };
}

async function main(args) {
  const sample = args.length === 1 && args[0] === "--demo";
  const follow = args[0] === "--follow";
  const [file, key, ...extra] = follow ? args.slice(1) : args;
  if (!sample && (!file || !key || extra.length))
    throw Error("Usage: node chart.mjs --demo | [--follow] FILE_OR_- PINNED_KEY_HEX");

  const viewer = await startChart();
  const live = follow || file === "-";
  const announce = () => console.log("Local chart", viewer.url, "\nStop with Control-C.");
  if (live) announce();
  try {
    for await (const row of sample ? sampleCandles() : candles(file, key, { follow })) {
      viewer.accept(row);
      if (row.type === "void") throw Error("Cancelled recording.");
    }
    if (!live) announce();
  } catch (error) {
    viewer.close();
    throw error;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { await main(process.argv.slice(2)); }
  catch (error) { console.error("Chart stopped.", error.message); process.exitCode = 1; }
}
