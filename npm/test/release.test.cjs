"use strict";

const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const { mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { test } = require("node:test");

const packages = import("../../packaging/npm-packages.mjs");
const publisher = import("../../packaging/publish-npm.mjs");

test("all six targets have exact version pins and script-free platform manifests", async () => {
  const { checkWrapper, pkg, platformManifest, targets } = await packages;
  checkWrapper(pkg);
  const optionalDependencies = Object.fromEntries(targets.map(t => [t.name, pkg.version]));
  checkWrapper({ ...pkg, optionalDependencies });
  const wrapper = { ...pkg };
  delete wrapper.optionalDependencies;
  checkWrapper(wrapper);
  assert.throws(() => checkWrapper({ ...pkg, optionalDependencies: {} }));
  assert.equal(targets.length, 6);
  for (const target of targets) {
    const manifest = platformManifest(target);
    assert.equal(manifest.version, optionalDependencies[manifest.name]);
    assert.deepEqual(manifest.os, [target.os]);
    assert.deepEqual(manifest.cpu, [target.cpu]);
    assert.equal(manifest.libc, undefined); // Static Linux binaries also run on glibc.
    assert.equal(manifest.scripts, undefined);
    assert.equal(manifest.bin, undefined);
    assert.equal(manifest.preferUnplugged, true);
  }
  assert.throws(() => checkWrapper({ ...pkg, scripts: { ...pkg.scripts, postinstall: "exit 1" } }));
  assert.throws(() => checkWrapper({ ...pkg, optionalDependencies: {
    ...pkg.optionalDependencies, [targets[0].name]: "latest",
  } }));
});

test("rejects an untrusted release before extraction", async () => {
  const { extract, targets } = await packages;
  for (const target of targets) {
    assert.throws(() => extract(target, Buffer.from("bad archive")), /Wrong release digest/);
  }
});

async function fixture(t, scoped = true) {
  const { pkg, targets, sha256 } = await packages;
  const { publishSet } = await publisher;
  const directory = mkdtempSync(join(tmpdir(), "turbotokens release "));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const versions = new Map();
  const writes = [];
  const names = scoped ? [...targets.map(p => p.name), pkg.name] : [pkg.name];
  const manifest = { ...pkg };
  if (scoped) manifest.optionalDependencies = Object.fromEntries(targets.map(t => [t.name, pkg.version]));
  else delete manifest.optionalDependencies;
  const files = new Map();
  let sums = "";
  for (const name of names) {
    const file = name.replace("@", "").replace("/", "-") + "-" + pkg.version + ".tgz";
    files.set(join(directory, file), name);
    writeFileSync(join(directory, file), name);
    sums += `${sha256(name)}  ${file}\n`;
  }
  const integrity = name => "sha512-" + createHash("sha512").update(name).digest("base64");
  const downloads = [];
  let waits = 0;
  const run = ({ visible = true, visibleAfter = 0, afterWrite, tarball } = {}) => publishSet(directory, sha256(sums),
    file => {
      const name = files.get(file);
      writes.push(name);
      waits = 0;
      if (visible) versions.set(name, integrity(name));
      afterWrite?.(name);
    }, { manifest, pause: async ms => { assert.equal(ms, 15_000); waits++; }, request(url, options) {
      assert.equal(options.cache, "no-store");
      const path = decodeURIComponent(new URL(url).pathname.slice(1));
      if (path.endsWith(".tgz")) {
        const name = path.slice(0, -4);
        downloads.push(name);
        return tarball?.(name) ?? new Response(name);
      }
      const name = path.slice(0, path.lastIndexOf("/"));
      if (!versions.has(name) || (writes.includes(name) && waits < visibleAfter)) return new Response("", { status: 404 });
      return Response.json({ name, version: pkg.version, dist: {
        integrity: versions.get(name), tarball: `https://registry.npmjs.org/${name}.tgz`,
      } });
    } });
  return { names, directory, versions, writes, run, integrity, files, downloads };
}

test("rechecks every reviewed byte before publishing", async t => {
  const { files, writes, run } = await fixture(t);
  writeFileSync([...files.keys()].pop(), "changed after review");
  await assert.rejects(run(), /differs from review/);
  assert.deepEqual(writes, []);
});

test("rejects conflicting immutable versions before the first write", async t => {
  const { versions, names, writes, run } = await fixture(t);
  versions.set(names[5], "different");
  await assert.rejects(run(), /Different tarball/);
  versions.clear();
  versions.set(names[6], "1.6.0 already exists");
  await assert.rejects(run(), /already published/);
  assert.deepEqual(writes, []);
});

test("an invisible platform blocks the wrapper", async t => {
  const { names, writes, run } = await fixture(t);
  await assert.rejects(run({ visible: false }), /registry propagation/);
  assert.deepEqual(writes, [names[0]]);
});

test("waits for npm to show an accepted version, for ten minutes at most", async t => {
  const slow = await fixture(t, false);
  await slow.run({ visibleAfter: 12 });
  assert.deepEqual(slow.writes, ["turbotokens"]);
  const stuck = await fixture(t, false);
  await assert.rejects(stuck.run({ visibleAfter: 41 }), /registry propagation/);
  assert.deepEqual(stuck.writes, ["turbotokens"]);
});

test("a retry skips identical platforms and publishes the wrapper last", async t => {
  const { names, versions, integrity, writes, run } = await fixture(t);
  versions.set(names[1], integrity(names[1]));
  await run();
  assert.deepEqual(writes, names.filter(name => name !== names[1]));
  assert.equal(writes.at(-1), "turbotokens");
});

test("wrapper-only mode touches no scoped package", async t => {
  const { writes, downloads, run } = await fixture(t, false);
  await run();
  assert.deepEqual(writes, ["turbotokens"]);
  assert.deepEqual(downloads, []);
  await assert.rejects(run(), /already published/);
});

for (let i = 0; i < 6; i++) {
  for (const failure of ["404", "corrupt", "disappeared", "interrupted"]) {
    test(`platform ${i + 1}: ${failure} blocks wrapper until a verified retry`, async t => {
      const { names, versions, writes, run, downloads } = await fixture(t);
      const broken = names[i];
      const options = {
        afterWrite(name) {
          if (failure === "interrupted" && name === broken) throw new Error("interrupted");
          if (failure === "disappeared" && name === names[5]) versions.delete(broken);
        },
        tarball(name) {
          if (name !== broken) return;
          if (failure === "404") return new Response("", { status: 404 });
          if (failure === "corrupt") return new Response("damaged");
        },
      };
      await assert.rejects(run(options), /HTTP 404|Wrong registry tarball|Missing or changed|registry propagation|interrupted/);
      if (failure === "404" || failure === "corrupt") {
        await assert.rejects(run(options), /HTTP 404|Wrong registry tarball/);
      }
      assert.ok(!writes.includes("turbotokens"));
      downloads.length = 0;
      await run();
      assert.deepEqual(downloads.sort(), names.slice(0, 6).sort());
      assert.equal(writes.at(-1), "turbotokens");
    });
  }
}

test("a native release rerun never uploads over existing assets", { skip: process.platform === "win32" }, t => {
  const fs = require("node:fs");
  const workflow = fs.readFileSync(join(__dirname, "../../.github/workflows/release.yml"), "utf8");
  const script = workflow.slice(workflow.lastIndexOf("        run: |") + "        run: |".length);
  const directory = mkdtempSync(join(tmpdir(), "native release "));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const { spawnSync } = require("node:child_process");
  for (const existing of [true, false]) {
    const mock = `gh() { echo "$1 $2" >> calls; if [[ "$2" == view ]]; then return ${existing ? 0 : 1}; fi; }`;
    writeFileSync(join(directory, "calls"), "");
    const result = spawnSync("bash", ["-c", mock + "\n" + script], {
      cwd: directory, env: { GITHUB_REF_NAME: "vtest" },
    });
    assert.equal(result.status, existing ? 1 : 0, String(result.stderr));
    assert.equal(fs.readFileSync(join(directory, "calls"), "utf8"),
      existing ? "release view\n" : "release view\nrelease create\n");
  }
});
