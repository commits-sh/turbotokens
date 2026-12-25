import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { pkg, releaseTargets, sha256, tarballName } from './npm-packages.mjs';

const registry = 'https://registry.npmjs.org';
const options = () => ({ cache: 'no-store', redirect: 'error', signal: AbortSignal.timeout(30_000) });

async function lookup(name, request) {
  const response = await request(`${registry}/${name.replace('/', '%2f')}/${pkg.version}`, options());
  if (response.status === 404) return null;
  assert.ok(response.ok, `Registry lookup for ${name} returned HTTP ${response.status}`);
  const metadata = await response.json();
  assert.equal(metadata.name, name);
  assert.equal(metadata.version, pkg.version);
  assert.ok(metadata.dist.integrity);
  return metadata.dist;
}

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

export async function publishSet(directory, expected, publish, { manifest = pkg, request = fetch, pause = sleep } = {}) {
  const packages = [...releaseTargets(manifest), pkg].map(({ name }) => {
    const file = tarballName(name);
    const path = join(directory, file);
    const bytes = readFileSync(path);
    const digest = sha256(bytes);
    return { name, path, digest, line: `${digest}  ${file}\n`,
      integrity: 'sha512-' + createHash('sha512').update(bytes).digest('base64') };
  });
  assert.equal(sha256(packages.map(p => p.line).join('')), expected, 'Package set differs from review');

  // Preflight all immutable versions before the first write.
  for (const item of packages) {
    const existing = await lookup(item.name, request);
    if (existing === null) continue;
    assert.notEqual(item.name, pkg.name, 'Wrapper version is already published');
    assert.equal(existing.integrity, item.integrity, `Different tarball already published for ${item.name}`);
    item.published = true;
  }
  const wrapper = packages.pop();
  async function upload(item) {
    assert.equal(sha256(readFileSync(item.path)), item.digest, `Changed tarball for ${item.name}`);
    await publish(item.path);
    // npm accepts a version minutes before anyone can read it. Give it ten.
    let dist = await lookup(item.name, request);
    for (let tries = 40; !dist && tries > 0; tries--) {
      await pause(15_000);
      dist = await lookup(item.name, request);
    }
    assert.equal(dist?.integrity, item.integrity,
      `Check registry propagation for ${item.name}`);
  }
  for (const item of packages) {
    if (!item.published) await upload(item);
  }

  // Re-read even the platforms reused on a retry. Metadata can outlive a
  // missing or damaged tarball, or change while the last platform uploads.
  const checks = await Promise.allSettled(packages.map(async item => {
    const dist = await lookup(item.name, request);
    assert.equal(dist?.integrity, item.integrity, `Missing or changed platform ${item.name}`);
    assert.equal(new URL(dist.tarball).origin, registry);
    const response = await request(dist.tarball, options());
    assert.equal(response.status, 200, `Cannot download ${item.name}: HTTP ${response.status}`);
    assert.equal(sha256(Buffer.from(await response.arrayBuffer())), item.digest,
      `Wrong registry tarball for ${item.name}`);
  }));
  const failed = checks.find(check => check.status === 'rejected');
  if (failed) throw failed.reason;
  await upload(wrapper);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  assert.equal(process.env.GITHUB_REPOSITORY, 'commits-sh/turbotokens');
  assert.equal(process.env.GITHUB_REF, 'refs/heads/main');
  assert.equal(process.env.GITHUB_EVENT_NAME, 'workflow_dispatch');
  await publishSet(process.argv[2], process.env.EXPECTED_SHA256, path => {
    execFileSync('npm', ['publish', path, '--ignore-scripts', `--registry=${registry}`,
      '--access', 'public', '--provenance'], { stdio: 'inherit' });
  });
}
