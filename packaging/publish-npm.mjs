import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { pkg, sha256, tarballName, targets } from './npm-packages.mjs';

const registry = 'https://registry.npmjs.org';

async function lookup(name) {
  const response = await fetch(`${registry}/${name.replace('/', '%2f')}/${pkg.version}`,
    { cache: 'no-store', signal: AbortSignal.timeout(30_000) });
  if (response.status === 404) return null;
  assert.ok(response.ok, `Registry lookup for ${name} returned HTTP ${response.status}`);
  const metadata = await response.json();
  assert.equal(metadata.name, name);
  assert.equal(metadata.version, pkg.version);
  assert.ok(metadata.dist.integrity);
  return metadata.dist.integrity;
}

export async function publishSet(directory, expected, inspect, publish) {
  const packages = [...targets, pkg].map(({ name }) => {
    const file = tarballName(name);
    const path = join(directory, file);
    const bytes = readFileSync(path);
    return { name, path, line: `${sha256(bytes)}  ${file}\n`,
      integrity: 'sha512-' + createHash('sha512').update(bytes).digest('base64') };
  });
  assert.equal(sha256(packages.map(p => p.line).join('')), expected, 'Package set differs from review');

  // Preflight all immutable versions before the first write. A retry may reuse
  // an identical platform tarball, but must never replace a published wrapper.
  for (const item of packages) {
    const existing = await inspect(item.name);
    if (existing === null) continue;
    assert.notEqual(item.name, pkg.name, 'Wrapper version is already published');
    assert.equal(existing, item.integrity, `Different tarball already published for ${item.name}`);
    item.published = true;
  }
  for (const item of packages) {
    if (item.published) continue;
    await publish(item.path);
    assert.equal(await inspect(item.name), item.integrity, `Check registry propagation for ${item.name}`);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  assert.equal(process.env.GITHUB_REPOSITORY, 'commits-sh/turbotokens');
  assert.equal(process.env.GITHUB_REF, 'refs/heads/main');
  assert.equal(process.env.GITHUB_EVENT_NAME, 'workflow_dispatch');
  await publishSet(process.argv[2], process.env.EXPECTED_SHA256, lookup, path => {
    execFileSync('npm', ['publish', path, '--ignore-scripts', `--registry=${registry}`,
      '--access', 'public', '--provenance'], { stdio: 'inherit' });
  });
}
