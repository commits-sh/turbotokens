// An ephemeral read-only registry. Serve packed bytes without publishing them.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createServer } from 'node:http';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { pathToFileURL } from 'node:url';
import { pkg, sha256, tarballName, releaseTargets } from './npm-packages.mjs';

export async function registry(packages) {
  const files = new Map();
  const server = createServer((req, res) => {
    const path = decodeURIComponent(req.url.split('?')[0]);
    const body = files.get(path);
    if (req.method !== 'GET' || !body) {
      res.writeHead(404, { 'Content-Type': 'application/json' });
      res.end('{"error":"not found"}');
      return;
    }
    res.setHeader('Content-Type', Buffer.isBuffer(body) ? 'application/octet-stream' : 'application/json');
    res.end(body);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}`;
  for (const { bytes, filename, ...manifest } of packages) {
    const { name, version } = manifest;
    const path = `/${name}/-/${filename}`;
    files.set(path, bytes);
    manifest.dist = {
      tarball: url + path,
      integrity: 'sha512-' + createHash('sha512').update(bytes).digest('base64'),
      shasum: createHash('sha1').update(bytes).digest('hex'),
    };
    files.set('/' + name, JSON.stringify({
      name, 'dist-tags': { latest: version }, versions: { [version]: manifest },
      // Model an established release for clients with a minimum release age.
      time: { [version]: '2020-01-01T00:00:00.000Z' },
    }));
    files.set(`/${name}/${version}`, JSON.stringify(manifest));
  }
  return { url, close: () => server.close() };
}

// Read metadata from the exact reviewed tarballs on macOS/Linux.
export function readPackages(directory) {
  const sums = readFileSync(join(directory, 'SHA256SUMS'), 'utf8').trim().split('\n');
  return [...releaseTargets(), pkg].map(({ name }) => {
    const filename = tarballName(name);
    const file = join(directory, filename);
    const bytes = readFileSync(file);
    if (!sums.includes(`${sha256(bytes)}  ${filename}`)) throw new Error(`Wrong digest for ${filename}`);
    const manifest = JSON.parse(execFileSync('tar', ['-xOzf', file, 'package/package.json']));
    if (manifest.name !== name || manifest.version !== pkg.version) throw new Error(`Wrong manifest for ${filename}`);
    return { ...manifest, filename, bytes };
  });
}

// Manual cross-manager checks, with no credentials or write endpoints.
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const server = await registry(readPackages(process.argv[2]));
  console.log(server.url);
}
