// Exercise real package-manager resolution and shims, without a registry write.
import assert from 'node:assert/strict';
import { execFile, execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync, realpathSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { packPlatform, packWrapper, pkg, targets } from './npm-packages.mjs';
import { readPackages, registry } from './npm-registry.mjs';

const temporary = realpathSync(mkdtempSync(join(tmpdir(), 'turbotokens-npm-')));
const windows = process.platform === 'win32';
const prefix = join(temporary, 'global');
const version = `turbotokens ${pkg.version}`;
let local;
try {
  // The Node on PATH runs npm and the installed shim. It can have a
  // different architecture from this test runner (e.g. Intel under Rosetta).
  const arch = execFileSync('node', ['-p', 'process.arch'], { encoding: 'utf8' }).trim();
  const target = targets.find(t => t.id === `${process.platform}-${arch}`);
  assert.ok(target, `Unsupported test target ${process.platform}-${arch}`);
  const packages = process.argv[2] ? readPackages(process.argv[2])
    : [packWrapper(temporary), await packPlatform(temporary, target)];
  local = await registry(packages);
  const env = {
    ...process.env, HOME: temporary, USERPROFILE: temporary,
    npm_config_userconfig: join(temporary, '.npmrc'),
    npm_config_registry: local.url, npm_config_ignore_scripts: 'true',
    npm_config_cache: join(temporary, 'cache'), npm_config_prefix: prefix,
    npm_config_update_notifier: 'false', npm_config_fund: 'false', npm_config_audit: 'false',
  };
  const run = async (command, ...args) => {
    const { stdout } = await promisify(execFile)(windows ? `"${command}.cmd"` : command, args,
      { env, cwd: temporary, shell: windows, timeout: 120_000 });
    return stdout.trim();
  };

  // npm 9's npx inspects the global lib directory before its first install.
  mkdirSync(join(prefix, 'lib', 'node_modules'), { recursive: true });
  writeFileSync(join(temporary, 'package.json'), '{"name":"smoke","private":true}');
  const npm = await run('npm', '--version');
  // npm 6 ships the old standalone npx. Its local and global shims are covered below.
  if (parseInt(npm, 10) >= 7) {
    assert.equal(await run('npx', 'turbotokens', '--version'), version);
    console.log(`npm ${npm} • npx turbotokens --version → ${version}`);
  }
  await run('npm', 'install', '-g', 'turbotokens');
  const global = join(prefix, windows ? '' : 'bin', 'turbotokens');
  assert.equal(await run(global, '--version'), version);
  // npm 6 on Windows can interpret a prefix as a global install.
  delete env.npm_config_prefix;
  await run('npm', 'install', 'turbotokens');
  local.close();
  const executable = join(temporary, 'node_modules', '.bin', 'turbotokens');
  assert.equal(await run(executable, '--version'), version);
  const help = await run(executable, '--help');
  if (/^\s+stream\s/m.test(help)) {
    assert.match(await run(executable, 'stream', '--help'), /newline-delimited JSON/);
  }
  assert.match(await run(executable, 'heatmap', '--help'), /--svg/);
  assert.match(await run(executable, 'wrapped', '--help'), /--year/);
  assert.match(await run(executable, 'limits', '--help'), /plan-limit/);
  assert.match(await run(executable, 'completions', '--help'), /bash\|zsh\|fish/);
  console.log(`npm ${npm} • local and global shims passed for ${target.id}`);
  const installed = join(temporary, 'node_modules', target.name);
  writeFileSync(join(installed, target.binary), 'tampered');
  await assert.rejects(run(executable, '--version'), /checksum mismatch/);
  rmSync(installed, { recursive: true });
  await assert.rejects(run(executable, '--version'), /optional dependencies/);
  console.log('Rejected a modified executable and a missing platform package');
} finally {
  local?.close();
  rmSync(temporary, { recursive: true, force: true });
}
