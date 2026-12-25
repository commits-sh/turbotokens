// Shared by the release verifier and the packed-install smoke test (Node 22+).
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../npm', import.meta.url));
const read = file => JSON.parse(readFileSync(join(root, file), 'utf8'));
export const pkg = read('package.json');
export const archives = read('checksums.json');
export const binaries = read('binary-checksums.json');
export const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
const base = `https://github.com/commits-sh/turbotokens/releases/download/v${pkg.version}`;

export const targets = ['darwin', 'linux', 'win32'].flatMap(os => ['arm64', 'x64'].map(cpu => {
  const id = `${os}-${cpu}`;
  const platform = { darwin: 'macos', linux: 'linux', win32: 'windows' }[os];
  const asset = `turbotokens-${platform}-${cpu}.${os === 'win32' ? 'zip' : 'tar.gz'}`;
  return { id, os, cpu, asset, name: `@commits-sh/turbotokens-${id}`,
    binary: os === 'win32' ? 'turbotokens.exe' : 'turbotokens' };
}));

// The presence of the complete optionalDependencies map is the release switch.
export function releaseTargets(manifest = pkg) {
  if (!Object.hasOwn(manifest, 'optionalDependencies')) return [];
  assert.deepEqual(manifest.optionalDependencies,
    Object.fromEntries(targets.map(({ name }) => [name, manifest.version])));
  return targets;
}

export function checkWrapper(manifest) {
  assert.equal(manifest.name, 'turbotokens');
  assert.match(manifest.version, /^\d+\.\d+\.\d+$/);
  assert.equal(manifest.author.name, 'Commits');
  assert.equal(manifest.repository.url, 'git+https://github.com/commits-sh/turbotokens.git');
  assert.deepEqual(Object.keys(manifest.scripts), ['test']);
  assert.deepEqual(manifest.dependencies ?? {}, {});
  releaseTargets(manifest);
  assert.deepEqual(Object.keys(archives).sort(), targets.map(t => t.asset).sort());
  assert.deepEqual(Object.keys(binaries).sort(), targets.map(t => t.id).sort());
  for (const digest of [...Object.values(archives), ...Object.values(binaries)]) {
    assert.match(digest, /^[a-f0-9]{64}$/);
  }
}

export async function download(file) {
  const response = await fetch(`${base}/${file}`, { signal: AbortSignal.timeout(90_000) });
  assert.ok(response.ok, `${file} returned HTTP ${response.status}`);
  return Buffer.from(await response.arrayBuffer());
}

export function extract(target, bytes, directory) {
  // Authenticate before parsing the archive. Only read the named file to stdout.
  assert.equal(sha256(bytes), archives[target.asset], `Wrong release digest for ${target.asset}`);
  const archive = join(directory, target.asset);
  writeFileSync(archive, bytes);
  const windowsTar = join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe');
  const tar = process.platform === 'win32' && existsSync(windowsTar) ? windowsTar : 'tar';
  const unzip = target.os === 'win32' && process.platform !== 'win32';
  const binary = execFileSync(unzip ? 'unzip' : tar,
    [unzip ? '-p' : '-xOf', archive, target.binary], { maxBuffer: 128 * 1024 * 1024 });
  assert.equal(sha256(binary), binaries[target.id], `Wrong executable digest for ${target.id}`);
  return binary;
}

export function platformManifest({ os, cpu, name }) {
  return {
    name, version: pkg.version, description: `Turbo Tokens native executable for ${os} ${cpu}`,
    license: pkg.license, author: pkg.author, repository: pkg.repository,
    os: [os], cpu: [cpu],
    // Yarn PnP must put the executable on disk, outside its zip filesystem.
    preferUnplugged: true,
  };
}

export function tarballName(name) {
  return `${name.replace('@', '').replace('/', '-')}-${pkg.version}.tgz`;
}

function pack(directory, source, manifest, files) {
  const windows = process.platform === 'win32';
  const output = execFileSync(windows ? 'npm.cmd' : 'npm',
    ['pack', '--ignore-scripts', '--json', windows ? `"${source}"` : source],
    { encoding: 'utf8', shell: windows, cwd: directory });
  const result = JSON.parse(output);
  const info = Array.isArray(result) ? result[0] : result[manifest.name] || result;
  const filename = tarballName(manifest.name);
  assert.equal(info.filename, filename);
  assert.deepEqual(info.files.map(f => f.path).sort(), ['LICENSE', 'package.json', ...files].sort());
  if (!windows && manifest.os) {
    assert.ok(info.files.find(f => f.path === files[0]).mode & 0o111, 'Missing executable bit');
  }
  return { ...manifest, filename, bytes: readFileSync(join(directory, filename)) };
}

export function packWrapper(directory) {
  checkWrapper(pkg);
  return pack(directory, root, pkg, ['README.md', 'bin/turbotokens.js', 'bin/download.js', 'binary-checksums.json', 'checksums.json']);
}

export async function packPlatform(directory, target) {
  const source = resolve(directory, target.id);
  mkdirSync(source);
  const manifest = platformManifest(target);
  writeFileSync(join(source, 'package.json'), JSON.stringify(manifest, null, 2) + '\n');
  writeFileSync(join(source, 'LICENSE'), readFileSync(join(root, 'LICENSE')));
  const binary = extract(target, await download(target.asset), directory);
  writeFileSync(join(source, target.binary), binary, { mode: 0o755 });
  return pack(directory, source, manifest, [target.binary]);
}
