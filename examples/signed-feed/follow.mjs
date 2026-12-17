import { watch } from "node:fs";
import { open, stat } from "node:fs/promises";

// A single local recording is append-only. Subscribe before the initial read.
// A wake during a read or while the consumer is busy sets one dirty bit.
export async function* followFile(file, signal) {
  const handle = await open(file, "r");
  let watcher, wake, failure;
  let changed = true;
  function notify(error) {
    changed = true;
    failure ??= error;
    wake?.();
  }
  const abort = () => notify(signal.reason);
  try {
    const first = await handle.stat();
    if (!first.isFile()) throw Error("Expected a regular recording.");
    // macOS can deliver the original creation as a delayed rename after a
    // quick attach. Use the open descriptor's identity to detect replacement.
    watcher = watch(file, () => notify());
    watcher.on("error", notify);
    signal.addEventListener("abort", abort, { once: true });
    const buffer = Buffer.alloc(16 * 1024);
    let offset = 0;
    for (;;) {
      signal.throwIfAborted();
      if (!changed) await new Promise(resolve => { wake = resolve; });
      wake = undefined;
      if (failure) throw failure;
      changed = false;
      const current = await stat(file);
      if (current.ino !== first.ino || current.dev !== first.dev || current.size < offset)
        throw Error("Feed replaced or truncated.");
      while (offset < current.size) {
        if (failure) throw failure;
        const length = Math.min(current.size - offset, buffer.length);
        const { bytesRead } = await handle.read(buffer, 0, length, offset);
        if (!bytesRead) throw Error("Unexpected end of recording.");
        offset += bytesRead;
        yield buffer.subarray(0, bytesRead);
      }
    }
  } finally {
    signal.removeEventListener("abort", abort);
    watcher?.close();
    await handle.close();
  }
}
