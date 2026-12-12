"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");

const runtime = process.env.TURBOTOKENS_TEST_NODE || process.execPath;

// No network, no real archive. Send an invalid payload after any transient
// failures to verify that the real installer still enforces its pinned digest.
function install(t, sequence) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "turbotokens install "));
  t.after(() => fs.rmSync(dir, {recursive:true,force:true}));
  for (const file of ["package.json","checksums.json","install.js"])
    fs.copyFileSync(path.join(__dirname,"..",file),path.join(dir,file));
  const mock = path.join(dir,"mock.cjs");
  fs.writeFileSync(mock,`
    const {EventEmitter} = require("events");
    const {Readable} = require("stream");
    const sequence = ${JSON.stringify(sequence)};
    require("https").get = (url, callback) => {
      console.log("GET", String(url));
      const req = new EventEmitter();
      req.destroy = error => req.emit("error",error);
      const step = sequence.shift();
      req.setTimeout = (timeout, onTimeout) => {
        if (step === "timeout") process.nextTick(onTimeout);
      };
      if (step !== "timeout") process.nextTick(() => {
        if (typeof step === "string")
          return req.emit("error",Object.assign(new Error(step),{code:step}));
        const response = Readable.from(["corrupt"]);
        response.statusCode = step || 404;
        response.headers = step === 302 ? {location:"http://example.org/invalid"} : {};
        callback(response);
      });
      return req;
    };
    global.setTimeout = callback => process.nextTick(callback);
  `);
  const result = spawnSync(runtime, ["--require",mock,"install.js"], {cwd:dir,encoding:"utf8",timeout:10000});
  assert.equal(result.status,1,result.stderr);
  assert.equal(fs.existsSync(path.join(dir,"vendor")),false);
  const requests = result.stdout.split("\n").filter(s=>s.startsWith("GET "));
  assert.ok(requests.every(r=>r === requests[0]));
  return {requests:requests.length,error:result.stderr};
}

test("a timeout or a temporary server failure retries the release and verifies its checksum", t => {
  const result = install(t, ["timeout",503,200]);
  assert.equal(result.requests,3);
  assert.match(result.error,/checksum mismatch/);
});

test("the downloader gives up after three failed attempts", t => {
  const result = install(t, ["ECONNRESET","ETIMEDOUT","ECONNRESET",200]);
  assert.equal(result.requests,3);
  assert.match(result.error,/ECONNRESET/);
});

test("permanent errors, unsafe redirects and bad checksums stop on the first response", t => {
  for (const [step,error] of [[404,/HTTP 404/],[302,/HTTPS/],[200,/checksum mismatch/]]) {
    const result = install(t, [step,503]);
    assert.equal(result.requests,1);
    assert.match(result.error,error);
  }
});
