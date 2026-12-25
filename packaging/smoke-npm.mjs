// Exercise real package-manager resolution and shims, without a registry write.
import assert from 'node:assert/strict';
import { execFile, execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync, realpathSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { packPlatform, packWrapper, pkg, targets, releaseTargets } from './npm-packages.mjs';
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
  const scoped = releaseTargets().length > 0;
  const packages = process.argv[2] ? readPackages(process.argv[2])
    : [packWrapper(temporary)];
  if (scoped && !process.argv[2]) packages.push(await packPlatform(temporary, target));
  local = await registry(packages);
  const env = {
    ...process.env, HOME: temporary, USERPROFILE: temporary,
    TURBOTOKENS_NO_DOWNLOAD: scoped ? '1' : '0',
    npm_config_yes: 'true', npm_config_userconfig: join(temporary, '.npmrc'),
    npm_config_registry: local.url, npm_config_ignore_scripts: 'true',
    npm_config_cache: join(temporary, 'cache'), npm_config_prefix: prefix,
    npm_config_update_notifier: 'false', npm_config_fund: 'false', npm_config_audit: 'false',
  };
  const run = async (command, ...args) => {
    // cmd.exe gives a quoted name found on PATH the wrong %~dp0, so npm.cmd
    // looks for itself in the working directory. Quote full paths only.
    const shim = /[\\/]/.test(command) ? `"${command}.cmd"` : `${command}.cmd`;
    // cmd.exe splits an unquoted path at its spaces.
    const quoted = args.map(arg => /\s/.test(arg) ? `"${arg}"` : arg);
    const { stdout, stderr } = await promisify(execFile)(windows ? shim : command, windows ? quoted : args,
      { env, cwd: temporary, shell: windows, timeout: 120_000 });
    if (env.TURBOTOKENS_NO_DOWNLOAD === '1') assert.doesNotMatch(stderr, /turbotokens: downloading/);
    return stdout.trim();
  };

  // npm 9's npx inspects the global lib directory before its first install.
  mkdirSync(join(prefix, 'lib', 'node_modules'), { recursive: true });
  writeFileSync(join(temporary, 'package.json'), '{"name":"smoke","private":true}');
  const npm = await run('npm', '--version');
  // npm 6 ships the old standalone npx. Its local and global shims are covered below.
  if (parseInt(npm, 10) >= 7) {
    assert.equal(await run('npx', 'turbotokens', '--version'), version);
    env.TURBOTOKENS_NO_DOWNLOAD = '1';
    assert.equal(await run('npx', 'turbotokens', '--version'), version);
    assert.equal(await run('npx', '--offline', 'turbotokens', '--version'), version);
    console.log(`npm ${npm} • cold, warm and offline npx turbotokens --version → ${version}`);

    // npm reuses the same incomplete npx tree even after --include=optional.
    // A fresh manager cache and a missing optional package must still work.
    const fresh = join(temporary, 'fresh');
    env.TURBOTOKENS_NO_DOWNLOAD = '0';
    assert.equal(await run('npx', '--cache', fresh, '--omit=optional', 'turbotokens', '--version'), version);
    env.TURBOTOKENS_NO_DOWNLOAD = '1';
    assert.equal(await run('npx', '--cache', fresh, '--include=optional', 'turbotokens', '--version'), version);
    assert.equal(await run('npx', '--cache', fresh, 'turbotokens', '--version'), version);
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
  const installed = scoped ? join(temporary, 'node_modules', target.name)
    : join(temporary, '.turbotokens-npm', pkg.version, target.id);
  env.TURBOTOKENS_NO_DOWNLOAD = '1';
  // Replace the program. Linux refuses to write into one that is still
  // closing, and Windows can hold it for a moment.
  const program = join(installed, target.binary);
  rmSync(program, { maxRetries: 10, retryDelay: 100 });
  writeFileSync(program, 'tampered', { mode: 0o700 });
  await assert.rejects(run(executable, '--version'), /checksum mismatch/);
  rmSync(installed, { recursive: true, maxRetries: 10, retryDelay: 100 });
  if (scoped && parseInt(npm, 10) >= 7) {
    // The --omit=optional run above populated the fallback.
    assert.equal(await run(executable, '--version'), version);
  } else {
    await assert.rejects(run(executable, '--version'), /TURBOTOKENS_NO_DOWNLOAD/);
  }
  console.log('Rejected modified bytes and checked missing-package behavior');
} finally {
  local?.close();
  rmSync(temporary, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
