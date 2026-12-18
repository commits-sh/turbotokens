// Optional local viewer for live.mjs. It follows reader updates, never polls
// a database, and only retains the latest aggregate for a newly opened tab.
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";

export async function startMonitor({retry} = {}) {
  // Only the standalone download contains sample data. A served page always
  // waits for its own feed, including when running with --no-cost.
  const page = readFileSync(new URL("./monitor.html",import.meta.url),"utf8")
    .replace(/(<script type="application\/json" id="sample-data">)[\s\S]*?<\/script>/,"$1</script>");
  return startLocalPage(page, {retry});
}

export async function startLocalPage(page, {retry} = {}) {
  const path = "/" + randomBytes(24).toString("hex") + "/";
  const viewers = new Set();
  const encode = (report, at) => "data: " + JSON.stringify({at,report}) + "\n\n";
  let address, latest;
  const server = createServer((req,res) => {
    res.setHeader("Cache-Control","no-store");
    res.setHeader("Referrer-Policy","no-referrer");
    res.setHeader("X-Content-Type-Options","nosniff");
    res.setHeader("Cross-Origin-Resource-Policy","same-origin");
    res.setHeader("Content-Security-Policy","default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src data:");
    // One explicit, same-origin action. Never accept commands, parameters or
    // host names from a browser. Without the optional handler this stays read-only.
    if (retry && req.method === "POST" && req.url === path + "retry" &&
        req.headers.host === address && req.headers.origin === "http://" + address &&
        req.headers["x-turbotokens-action"] === "retry" &&
        !req.headers["transfer-encoding"] && (req.headers["content-length"] ?? "0") === "0") {
      retry();
      res.writeHead(204).end();
      return;
    }
    if (req.method !== "GET" || req.headers.host !== address ||
        (req.headers.origin && req.headers.origin !== "http://" + address) ||
        (req.url !== path && req.url !== path + "events")) {
      res.writeHead(404).end();
      return;
    }
    if (req.url === path) {
      res.writeHead(200,{"Content-Type":"text/html; charset=utf-8"}).end(page);
      return;
    }
    res.writeHead(200,{"Content-Type":"text/event-stream; charset=utf-8"});
    res.flushHeaders();
    viewers.add(res);
    res.on("close",()=>viewers.delete(res));
    if (latest) res.write(latest());
    res.on("drain", () => {
      if (res.needsSnapshot) {
        res.needsSnapshot = false;
        res.write(latest());
      }
    });
  });
  server.listen(0,"127.0.0.1");
  await once(server,"listening");
  address = "127.0.0.1:" + server.address().port;

  return {
    url:"http://" + address + path,
    publish(report, at, snapshot) {
      const update = encode(report, at);
      // A reconnect or a slow tab gets one replacement snapshot. Healthy tabs
      // receive only the changed candle, even near the end of an hour.
      latest = snapshot ? () => encode(snapshot(), at) : () => update;
      for (const tab of viewers) {
        // A slow tab must not delay the collectors or queue an unbounded history.
        if (tab.writableNeedDrain) tab.needsSnapshot = true;
        else tab.write(update);
      }
    },
    close() {
      for (const tab of viewers) tab.end();
      server.close();
      server.closeAllConnections();
    }
  };
}
