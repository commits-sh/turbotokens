// From the repository root, using the Node version in npm-publish.yml.
// No lifecycle scripts, credentials or registry writes.
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { archives, checkWrapper, download, extract, releaseTargets, packPlatform, packWrapper, pkg, sha256, targets } from './npm-packages.mjs';

const [version, destination, expected] = process.argv.slice(2);
assert.ok(destination, 'Pass an empty directory outside npm/');
if (expected !== undefined || process.env.GITHUB_ACTIONS) {
  assert.match(expected, /^[a-f0-9]{64}$/, 'Supply the reviewed SHA256SUMS digest');
}
checkWrapper(pkg);
assert.equal(pkg.version, version);
const cargo = readFileSync('rust/Cargo.toml', 'utf8');
assert.equal(cargo.match(/^\[workspace\.package\]\s+version\s*=\s*"([^"]+)"/m)?.[1], version);

const sums = (await download('SHA256SUMS')).toString().trim().split(/\r?\n/);
assert.deepEqual(sums.sort(), targets.map(t => `${archives[t.asset]}  ${t.asset}`).sort());
const packages = [];
for (const target of targets) {
  if (releaseTargets().length) packages.push(await packPlatform(destination, target));
  else extract(target, await download(target.asset), destination);
}
packages.push(packWrapper(destination));

const list = packages.map(p => `${sha256(p.bytes)}  ${p.filename}\n`).join('');
writeFileSync(join(destination, 'SHA256SUMS'), list);
const digest = sha256(list);
if (expected !== undefined) assert.equal(digest, expected, 'Package set differs from review');
console.log(`${list}\n${digest}  SHA256SUMS`);
