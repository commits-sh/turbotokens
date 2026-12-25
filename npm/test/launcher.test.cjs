"use strict";

const assert = require("node:assert/strict");
const { once } = require("node:events");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");
const runtime = process.env.TURBOTOKENS_TEST_NODE || process.execPath;

const pkg = require("../package.json");
const arch = execFileSync(runtime, ["-p", "process.arch"], { encoding: "utf8" }).trim();
// A translated runtime (e.g. Rosetta) can take longer to start than native Node.
const timeout = arch === process.arch ? 15000 : 60000;
const target = `${process.platform}-${arch}`;
const name = `@commits-sh/turbotokens-${target}`;

function fixture(t, installBinary = true) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "turbotokens launcher "));
  // Windows can hold a program for a moment after it exits.
  t.after(() => fs.rmSync(directory, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }));
  fs.mkdirSync(path.join(directory, "bin"));
  const launcher = path.join(directory, "bin", "turbotokens.js");
  fs.copyFileSync(path.join(__dirname, "../bin/turbotokens.js"), launcher);
  fs.copyFileSync(path.join(__dirname, "../bin/download.js"), path.join(directory, "bin/download.js"));
  fs.copyFileSync(path.join(__dirname, "../checksums.json"), path.join(directory, "checksums.json"));
  fs.writeFileSync(path.join(directory, "package.json"), JSON.stringify(pkg));
  const platform = path.join(directory, "node_modules", name);
  const binary = path.join(platform, process.platform === "win32" ? "turbotokens.exe" : "turbotokens");
  const manifest = path.join(platform, "package.json");
  const pins = path.join(directory, "binary-checksums.json");
  function pin(file) {
    const digest = createHash("sha256").update(fs.readFileSync(file)).digest("hex");
    fs.writeFileSync(pins, JSON.stringify({ [target]: digest }));
  }
  // Use Node as a controllable native child without requiring a Rust build.
  pin(runtime);
  if (installBinary) {
    fs.mkdirSync(platform, { recursive: true });
    fs.writeFileSync(manifest, JSON.stringify({ name, version: pkg.version }));
    try {
      fs.linkSync(runtime, binary);
    } catch {
      fs.copyFileSync(runtime, binary);
    }
  }
  return { directory, launcher, binary, manifest, pins, pin };
}

function run(launcher, args, options = {}) {
  return spawnSync(runtime, [launcher, ...args], {
    encoding: "utf8", timeout, ...options,
    env: { ...process.env, HOME: path.dirname(launcher), USERPROFILE: path.dirname(launcher), ...options.env },
  });
}

test("forwards arguments and standard streams without a shell", (t) => {
  const { launcher } = fixture(t);
  const args = ["a b", "'quotes'", '"double quotes"', "$HOME", "$(echo unsafe)", "日本語"];
  const code = 'process.stdout.write(JSON.stringify(process.argv.slice(1))); process.stderr.write(require("fs").readFileSync(0));';
  const result = run(launcher, ["-e", code, "--", ...args], { input: "input through stdin\n" });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(JSON.parse(result.stdout), args);
  assert.equal(result.stderr, "input through stdin\n");
});

test("preserves a nonzero native exit status", (t) => {
  const { launcher } = fixture(t);
  const result = run(launcher, ["-e", "process.exit(23)"]);
  assert.equal(result.status, 23);
  assert.equal(result.stderr, "");
});

test("disabled downloads ignore legacy vendor files and leave an empty cache alone", (t) => {
  const { directory, launcher } = fixture(t, false);
  fs.mkdirSync(path.join(directory, "vendor"));
  fs.copyFileSync(runtime, path.join(directory, "vendor", process.platform === "win32" ? "turbotokens.exe" : "turbotokens"));
  const result = run(launcher, ["--version"], { env: { TURBOTOKENS_NO_DOWNLOAD: "1" } });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /TURBOTOKENS_NO_DOWNLOAD=1/);
  assert.equal(result.stderr.trim().split("\n").length, 1);
  assert.equal(fs.existsSync(path.join(directory, "bin", ".turbotokens-npm")), false);
  assert.ok(result.stderr.includes(`releases/tag/v${pkg.version}`));
  assert.doesNotMatch(result.stderr, /allow-scripts/);
});

test("unsupported platforms point to the source build", (t) => {
  const { launcher, pins } = fixture(t, false);
  fs.writeFileSync(pins, "{}");
  const result = run(launcher, ["--version"]);
  assert.equal(result.status, 1);
  assert.ok(result.stderr.includes(`no prebuilt binary for ${target}`));
  assert.match(result.stderr, /build from source/);
});

test("rejects another package or version before launching", (t) => {
  const { launcher, manifest } = fixture(t);
  for (const data of [{ name, version: "0.0.0" }, { name: "other", version: pkg.version }]) {
    fs.writeFileSync(manifest, JSON.stringify(data));
    const result = run(launcher, ["--version"]);
    assert.equal(result.status, 1);
    assert.ok(result.stderr.includes(`expected ${name}@${pkg.version}`));
    assert.equal(result.stdout, "");
  }
});

test("checks the native bytes again after a successful invocation", (t) => {
  const { launcher, pins } = fixture(t);
  assert.equal(run(launcher, ["--version"]).status, 0);
  fs.writeFileSync(pins, JSON.stringify({ [target]: "0".repeat(64) }));
  const result = run(launcher, ["--version"]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /checksum mismatch/);
  assert.equal(result.stdout, "");
});

test("reports a native binary that cannot be executed", { skip: process.platform === "win32" }, (t) => {
  const { launcher, binary, pin } = fixture(t);
  fs.unlinkSync(binary);
  fs.writeFileSync(binary, "not executable", { mode: 0o644 });
  pin(binary);
  const result = run(launcher, ["--version"]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /EACCES/);
});

test("preserves a signal from the native child", { skip: process.platform === "win32" }, (t) => {
  const { launcher } = fixture(t);
  const result = run(launcher, ["-e", 'process.kill(process.pid, "SIGTERM")']);
  assert.equal(result.signal, "SIGTERM");
  assert.equal(result.status, null);
});

for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"]) {
  test(`forwards ${signal} sent only to the launcher and waits for cleanup`, {
    skip: process.platform === "win32", timeout: timeout * 2,
  }, async (t) => {
    const { directory, launcher } = fixture(t);
    const cleanupFile = path.join(directory, "cleaned-up");
    const code = `
      const fs = require("fs");
      const [cleanupFile, signal] = process.argv.slice(1);
      process.on(signal, () => {
        setTimeout(() => {
          fs.writeFileSync(cleanupFile, signal);
          process.exit(0);
        }, 25);
      });
      process.stdout.write(String(process.pid));
      setTimeout(() => process.exit(1), ${timeout * 2});
    `;
    const wrapper = spawn(runtime, [launcher, "-e", code, cleanupFile, signal], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    let childPid;
    let finished = false;
    t.after(() => {
      if (finished || !wrapper.pid) return;
      wrapper.kill("SIGKILL");
      if (childPid > 0) {
        try { process.kill(childPid, "SIGKILL"); } catch (error) {
          if (error.code !== "ESRCH") throw error;
        }
      }
    });
    const exited = once(wrapper, "exit");
    const [ready] = await once(wrapper.stdout, "data");
    childPid = Number(ready.toString());
    assert(childPid > 0);
    wrapper.kill(signal);
    assert.deepEqual(await exited, [0, null]);
    assert.equal(fs.readFileSync(cleanupFile, "utf8"), signal);
    assert.throws(() => process.kill(childPid, 0), { code: "ESRCH" });
    finished = true;
  });
}

// Substitute just the HTTPS transport in a child, never the cache or verifier.
function downloadFixture(t) {
  const { directory, launcher, pin } = fixture(t, false);
  const mock = path.join(directory, "https.cjs");
  const archive = path.join(directory, "release");
  fs.writeFileSync(mock, `
    const {PassThrough} = require("stream");
    require("https").get = (url, callback) => {
      const request = new PassThrough();
      process.nextTick(() => {
        if (process.env.FAIL === "network") return request.destroy(Object.assign(new Error(), {code:"ENOTFOUND"}));
        const response = new PassThrough();
        response.statusCode = Number(process.env.FAIL || 200);
        response.headers = {location: "http://example.invalid"};
        // A closed response also reports an interruption, as Node does.
        response.on("close", () => response.emit("aborted"));
        callback(response);
        response.end(require("fs").readFileSync(require("path").join(__dirname, "release")));
        request.destroy();
      });
      return request;
    };
  `);
  fs.writeFileSync(archive, "unverified archive");
  const args = ["-r", mock, launcher];
  const env = { ...process.env, HOME: directory, USERPROFILE: directory, TURBOTOKENS_NO_DOWNLOAD: "0" };
  const invoke = (extra = {}) => spawnSync(runtime, args, { encoding: "utf8", timeout, env: { ...env, ...extra } });
  const root = path.join(directory, ".turbotokens-npm");
  const cache = path.join(root, pkg.version, target, "turbotokens");
  function prepare() {
    const file = path.join(directory, "turbotokens");
    fs.writeFileSync(file, '#!/bin/sh\necho \'{"ok":true}\'\n');
    pin(file);
    execFileSync("tar", ["-czf", archive, "-C", directory, "turbotokens"]);
    const digest = createHash("sha256").update(fs.readFileSync(archive)).digest("hex");
    const asset = `turbotokens-${process.platform === "darwin" ? "macos" : "linux"}-${arch}.tar.gz`;
    fs.writeFileSync(path.join(directory, "checksums.json"), JSON.stringify({ [asset]: digest }));
  }
  return { args, env, invoke, prepare, root, cache, pin, archive };
}

for (const [failure, reason] of [
  ["network", /cannot reach GitHub.*ENOTFOUND/], ["403", /blocked.*403/],
  ["302", /unsafe download redirect/], ["200", /checksum mismatch for turbotokens-/],
]) {
  test(`download failure ${failure} keeps stdout clean and gives one-line recovery`, t => {
    const { invoke } = downloadFixture(t);
    const result = invoke({ FAIL: failure });
    assert.equal(result.status, 1);
    assert.equal(result.stdout, "");
    const lines = result.stderr.trim().split(/\r?\n/);
    assert.equal(lines.length, 2, result.stderr);
    assert.match(lines[0], /downloading/);
    assert.match(lines[1], reason);
    assert.ok(lines[1].endsWith(`/releases/tag/v${pkg.version}`));
  });
}

const unix = { skip: process.platform === "win32" };
test("a valid archive with the wrong executable cannot populate the cache", unix, t => {
  const { invoke, prepare, cache, pin, archive } = downloadFixture(t);
  prepare();
  pin(archive);
  const result = invoke();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /checksum mismatch for turbotokens\./);
  assert.equal(fs.existsSync(cache), false);
});

test("two cold starts publish one private executable and recheck it offline", unix, async t => {
  const { args, env, invoke, prepare, cache } = downloadFixture(t);
  prepare();
  const exec = require("node:util").promisify(require("node:child_process").execFile);
  const results = await Promise.all([1, 2].map(() => exec(runtime, args, { timeout, env })));
  for (const result of results) assert.deepEqual(JSON.parse(result.stdout), { ok: true });
  assert.ok(results.some(r => r.stderr.includes("downloading")));
  assert.equal(fs.statSync(cache).mode & 0o777, 0o700);
  const parent = path.dirname(path.dirname(cache));
  assert.deepEqual(fs.readdirSync(parent), [target]);
  const offline = invoke({ TURBOTOKENS_NO_DOWNLOAD: "1" });
  assert.equal(offline.stderr, "");
  assert.equal(offline.stdout, results[0].stdout);
  fs.writeFileSync(cache, "changed");
  const tampered = invoke();
  assert.equal(tampered.status, 1);
  assert.match(tampered.stderr, /checksum mismatch/);
  assert.doesNotMatch(tampered.stderr, /downloading/);
});

test("rejects symlinks and writable shared cache directories", unix, t => {
  const { invoke, root } = downloadFixture(t);
  fs.symlinkSync(path.dirname(root), root);
  assert.match(invoke().stderr, /unsafe cache entry/);
  fs.unlinkSync(root);
  fs.mkdirSync(root);
  fs.chmodSync(root, 0o777);
  assert.match(invoke().stderr, /unsafe cache entry/);
});

test("a cache restored from a backup or inside a shared-group home still runs", unix, t => {
  const { invoke, prepare, root, cache } = downloadFixture(t);
  prepare();
  assert.equal(invoke().status, 0);
  for (const [folder, program] of [[0o755, 0o755], [0o2700, 0o700], [0o2755, 0o744]]) {
    for (let entry = path.dirname(cache); entry.startsWith(root); entry = path.dirname(entry)) fs.chmodSync(entry, folder);
    fs.chmodSync(cache, program);
    const result = invoke({ TURBOTOKENS_NO_DOWNLOAD: "1" });
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(JSON.parse(result.stdout), { ok: true });
  }
  for (const [entry, mode] of [[cache, 0o775], [cache, 0o777]]) {
    fs.chmodSync(entry, mode);
    assert.match(invoke().stderr, /unsafe cache entry .*, remove it and retry/);
  }
});

test("a release file over the limit fails once and says so", t => {
  const { invoke, archive } = downloadFixture(t);
  fs.writeFileSync(archive, "");
  fs.truncateSync(archive, 65 * 1024 * 1024);
  const result = invoke();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /release archive too large/);
  assert.doesNotMatch(result.stderr, /interrupted/);
});

test("never runs another program to unpack, and works without one on PATH", unix, t => {
  const { invoke, prepare } = downloadFixture(t);
  prepare();
  const planted = path.join(path.dirname(runtime), "none");
  const shadow = fs.mkdtempSync(path.join(os.tmpdir(), "turbotokens shadow "));
  t.after(() => fs.rmSync(shadow, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }));
  for (const tool of ["tar", "gzip", "unzip"]) {
    fs.writeFileSync(path.join(shadow, tool), `#!/bin/sh\ntouch "${shadow}/ran"\nexit 1\n`, { mode: 0o755 });
  }
  const result = invoke({ PATH: [shadow, planted].join(path.delimiter), TAR_OPTIONS: "--checkpoint=1" });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(JSON.parse(result.stdout), { ok: true });
  assert.equal(fs.existsSync(path.join(shadow, "ran")), false);
});

test("an empty home never puts the cache in the current project", unix, t => {
  const { args, env, prepare, root } = downloadFixture(t);
  prepare();
  const cwd = path.dirname(root);
  const result = spawnSync(runtime, args, { encoding: "utf8", timeout, cwd, env: { ...env, HOME: "" } });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /cannot find your home directory/);
  assert.equal(fs.existsSync(root), false);
});

test("retries a busy server and gives up after three attempts", t => {
  const { invoke } = downloadFixture(t);
  for (const status of ["503", "429"]) {
    const started = Date.now();
    const result = invoke({ FAIL: status });
    assert.equal(result.status, 1);
    assert.match(result.stderr, new RegExp(`unavailable \\(HTTP ${status}\\)`));
    assert.ok(Date.now() - started >= 1500);
  }
});

test("names the proxy setting when a download fails behind a proxy", t => {
  const { invoke } = downloadFixture(t);
  const proxy = "http://proxy.invalid:8080";
  assert.match(invoke({ FAIL: "network", HTTPS_PROXY: proxy }).stderr, /Behind a proxy, set NODE_USE_ENV_PROXY=1/);
  const quiet = { HTTPS_PROXY: "", https_proxy: "", npm_config_https_proxy: "", npm_config_proxy: "" };
  assert.match(invoke({ ...quiet, FAIL: "network", npm_config_proxy: proxy }).stderr, /Behind a proxy, set HTTPS_PROXY and NODE_USE_ENV_PROXY=1/);
  assert.doesNotMatch(invoke({ ...quiet, FAIL: "network" }).stderr, /proxy/);
});

test("a closed pipe is reported as a signal, not as success", unix, t => {
  const { launcher, binary, pin } = fixture(t);
  fs.unlinkSync(binary);
  fs.writeFileSync(binary, "#!/bin/sh\nkill -PIPE $$\n", { mode: 0o755 });
  pin(binary);
  assert.equal(run(launcher, []).status, 141);
});

test("reads only a plain file with the exact name from an archive", t => {
  const { member } = require("../bin/download.js");
  const zlib = require("node:zlib");
  if (process.platform === "win32") {
    assert.throws(() => member(Buffer.from("not a zip archive at all"), "turbotokens.exe"), /not found/);
    return;
  }
  const entry = (name, type, body) => {
    const head = Buffer.alloc(512);
    head.write(name, 0); head.write(body.length.toString(8).padStart(11, "0"), 124); head.write(type, 156);
    return Buffer.concat([head, Buffer.from(body), Buffer.alloc((512 - body.length % 512) % 512)]);
  };
  const pack = (...entries) => zlib.gzipSync(Buffer.concat([...entries, Buffer.alloc(1024)]));
  const good = entry("turbotokens", "0", "real");
  assert.equal(String(member(pack(entry("LICENSE", "0", "x".repeat(700)), entry("turbotokens", "2", ""), good), "turbotokens")), "real");
  assert.equal(String(member(pack(entry("./turbotokens", "0", "real")), "turbotokens")), "real");
  for (const bad of [pack(entry("../turbotokens", "0", "x")), pack(entry("bin/turbotokens", "0", "x")), pack(entry("turbotokens", "1", "")), pack()]) {
    assert.throws(() => member(bad, "turbotokens"), /not found/);
  }
  assert.throws(() => member(Buffer.from("plain text"), "turbotokens"));
});
