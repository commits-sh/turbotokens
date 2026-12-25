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
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  fs.mkdirSync(path.join(directory, "bin"));
  const launcher = path.join(directory, "bin", "turbotokens.js");
  fs.copyFileSync(path.join(__dirname, "../bin/turbotokens.js"), launcher);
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

test("a missing optional dependency gives recovery advice and ignores legacy vendor files", (t) => {
  const { directory, launcher } = fixture(t, false);
  fs.mkdirSync(path.join(directory, "vendor"));
  fs.copyFileSync(runtime, path.join(directory, "vendor", process.platform === "win32" ? "turbotokens.exe" : "turbotokens"));
  const result = run(launcher, ["--version"]);
  assert.equal(result.status, 1);
  assert.ok(result.stderr.includes(`${name}@${pkg.version}`));
  assert.match(result.stderr, /optional dependencies/);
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
