// Run from the repository root with the Node version in npm-publish.yml.
// No dependencies, lifecycle scripts, credentials or registry writes.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const [version, destination, expected] = process.argv.slice(2);
assert.match(version, /^\d+\.\d+\.\d+$/, 'Use a release version without the v');
assert.ok(destination, 'Pass an existing directory outside npm/');
if (expected !== undefined || process.env.GITHUB_ACTIONS) {
  assert.match(expected, /^[a-f0-9]{64}$/, 'Supply the reviewed tarball SHA-256');
}

const pkg = JSON.parse(readFileSync('npm/package.json', 'utf8'));
assert.equal(pkg.name, 'turbotokens');
assert.equal(pkg.version, version);
assert.equal(pkg.author.name, 'Commits');
assert.equal(pkg.repository.url, 'git+https://github.com/commits-sh/turbotokens.git');
const cargo = readFileSync('rust/Cargo.toml', 'utf8');
assert.equal(cargo.match(/^\[workspace\.package\]\s+version\s*=\s*"([^"]+)"/m)?.[1], version);

const url = `https://github.com/commits-sh/turbotokens/releases/download/v${version}/SHA256SUMS`;
const response = await fetch(url, { signal: AbortSignal.timeout(60_000) });
assert.ok(response.ok, `Release checksums returned HTTP ${response.status}`);
const checksums = (await response.text()).trim().split(/\r?\n/);
const pins = JSON.parse(readFileSync('npm/checksums.json', 'utf8'));
const files = ['linux', 'macos', 'windows'].flatMap(os =>
  ['arm64', 'x64'].map(arch => `turbotokens-${os}-${arch}.${os === 'windows' ? 'zip' : 'tar.gz'}`)
);
assert.deepEqual(Object.keys(pins).sort(), files);
for (const name of files) {
  assert.match(pins[name], /^[a-f0-9]{64}$/);
  assert.ok(checksums.includes(`${pins[name]}  ${name}`), `Wrong release digest for ${name}`);
}

const packed = JSON.parse(execFileSync('npm', [
  'pack', './npm', '--ignore-scripts', '--json', '--pack-destination', destination,
], { encoding: 'utf8' }));
const tarball = Array.isArray(packed) ? packed[0] : packed;
assert.equal(tarball.filename, `turbotokens-${version}.tgz`);
assert.deepEqual(tarball.files.map(f => f.path).sort(), [
  'LICENSE', 'README.md', 'bin/turbotokens.js', 'checksums.json', 'install.js', 'package.json',
]);
const bytes = readFileSync(join(destination, tarball.filename));
const digest = createHash('sha256').update(bytes).digest('hex');
if (expected !== undefined) assert.equal(digest, expected, 'Tarball differs from review');
console.log(`${digest}  ${tarball.filename}`);
