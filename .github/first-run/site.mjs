// A stand-in for the site: the downloads, a pair code that gets approved after a few polls, and an upload log.
import { createServer } from "node:http"; import { readFile, appendFile } from "node:fs/promises"; import path from "node:path";
const dir = path.join(import.meta.dirname, "candidate"), log = process.env.LOG, approve = Number(process.env.APPROVE_AFTER ?? 3); let polls = 0;
createServer(async (req, res) => {
  const url = new URL(req.url, "http://x"), json = body => { res.writeHead(200, { "content-type": "application/json" }); res.end(JSON.stringify(body)); };
  if (url.pathname.startsWith("/downloads/")) { try { res.end(await readFile(path.join(dir, path.basename(url.pathname)))); } catch { res.writeHead(404).end(); } return; }
  if (url.pathname === "/api/connect/pair") {
    if (url.searchParams.get("protocol")) { polls = 0; return json({ code: "TEST-CODE", deviceSecret: "cms_test", verifyUrl: `http://${req.headers.host}/connect?code=TEST-CODE` }); }
    return json(approve > 0 && ++polls >= approve ? { status: "approved", token: "cmk_test", login: "octocat" } : { status: "pending" });
  }
  if (url.pathname === "/api/ingest") { let body = ""; for await (const part of req) body += part; await appendFile(log, body + "\n"); return json({ ok: true, handle: "octocat", accepted: { total: JSON.parse(body).tokens?.total }, nextUploadSec: 15 }); }
  res.writeHead(404).end();
}).listen(Number(process.env.PORT), "127.0.0.1");
