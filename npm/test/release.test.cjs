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
  assert.equal(targets.length, 6);
  for (const target of targets) {
    const manifest = platformManifest(target);
    assert.equal(manifest.version, pkg.optionalDependencies[manifest.name]);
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

async function fixture(t) {
  const { pkg, targets, sha256 } = await packages;
  const { publishSet } = await publisher;
  const directory = mkdtempSync(join(tmpdir(), "turbotokens release "));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const versions = new Map();
  const writes = [];
  const names = [...targets.map(p => p.name), pkg.name];
  const files = new Map();
  let sums = "";
  for (const name of names) {
    const file = name.replace("@", "").replace("/", "-") + "-" + pkg.version + ".tgz";
    files.set(join(directory, file), name);
    writeFileSync(join(directory, file), name);
    sums += `${sha256(name)}  ${file}\n`;
  }
  const integrity = name => "sha512-" + createHash("sha512").update(name).digest("base64");
  const run = (visible = true) => publishSet(directory, sha256(sums),
    name => versions.get(name) ?? null, file => {
      const name = files.get(file);
      writes.push(name);
      if (visible) versions.set(name, integrity(name));
    });
  return { names, directory, versions, writes, run, integrity, files };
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
  await assert.rejects(run(false), /registry propagation/);
  assert.deepEqual(writes, [names[0]]);
});

test("a retry skips identical platforms and publishes the wrapper last", async t => {
  const { names, versions, integrity, writes, run } = await fixture(t);
  versions.set(names[1], integrity(names[1]));
  await run();
  assert.deepEqual(writes, names.filter(name => name !== names[1]));
  assert.equal(writes.at(-1), "turbotokens");
});
