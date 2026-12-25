# Running Turbo Tokens with install scripts disabled

## Decision

Ship the six native executables as exact-version optional dependencies under
`@commits-sh`. Use the same platform selection pattern as
[Biome](https://github.com/biomejs/biome/blob/main/packages/@biomejs/biome/package.json)
and [esbuild](https://github.com/evanw/esbuild/blob/master/scripts/esbuild.js).
Turbo Tokens needs no installation hook. The [release builds](linux.md) already
link Linux statically, so each CPU needs just one Linux package for glibc and musl.

| Concern | Platform packages (chosen) | Pinned GitHub download on first run |
| --- | --- | --- |
| npm 12 and script policies | No lifecycle script. The manager resolves the OS and CPU. | No lifecycle script. The launcher performs the download. |
| First run offline | Works after installation. A cold install needs a registry or populated manager cache. | Even a completed install needs GitHub access until that exact version and platform have been cached. |
| Corporate networks | Uses the manager's existing registry, proxy, CA and credentials. Mirrors must include the scope. | Needs GitHub and redirect hosts, proxy and CA support in the launcher, and a writable executable cache. |
| Size | Small wrapper plus a native package. Some clients cache other targets too. | Small wrapper, then one compressed release archive and its extracted executable. |
| Integrity | Registry integrity plus exact dependency versions and an independent executable SHA-256 in the wrapper. Six more names to secure. | Pin the exact release URL and archive SHA-256. Verify before extraction, manage concurrent writers and verify cached bytes on reuse. |
| Release work | Publish six scoped packages, check their integrity, then publish the unscoped launcher. [Owner setup](README.md#one-time-npm-owner-setup) is required. | Publish six GitHub archives and one wrapper under the existing name. No new npm permissions. |

The deciding case is a machine that can install through an internal npm mirror
but cannot reach GitHub when the user runs the command. Package managers also
handle cache eviction and concurrent installs. The cost is a coordinated release
and a dependency on [optional packages being enabled](https://docs.npmjs.com/cli/v11/configuring-npm/package-json/#optionaldependencies).
The launcher refuses a missing, mismatched or modified package without attempting
another download or falling back to an old `vendor/` executable.

A first-run downloader based on 1.6.0 would defer the existing 3,699,117 to
4,564,237 byte release download. The published wrapper alone was 6,352 bytes.
The six archive pins matched the release's `SHA256SUMS`. Inspection with
`file` identified static ARM64 and static PIE x86-64 ELF binaries, two Mach-O
executables and two Windows PE executables.

Verifying on every launch has a measurable cost. On this Apple silicon Mac,
Node 22.23.2 read and hashed the 9,018,348 byte Intel Mac executable in
5.07–8.17 ms per warm run (ten samples after one warm-up). That measures
`readFileSync` and `createHash('sha256')` together, excluding process startup.
It avoids keeping a separate cache of trusted paths or timestamps.

## Reproduction with the published 1.6.0

Node 22.23.2 on Apple silicon, npm 12.2.3, fresh temporary home and project,
no script-policy override. The file was the registry's published 1.6.0 tarball
checked against its SHA-512 integrity. The install returned zero.

```text
$ node ../cli/bin/npm-cli.js install ../old.tgz

added 1 package in 1s
npm warn install-scripts 1 package had install scripts blocked because they are not covered by allowScripts:
npm warn install-scripts   turbotokens@1.6.0 (postinstall: node install.js)
npm warn install-scripts
npm warn install-scripts Run `npm install-scripts ls` to review, or `npm install-scripts approve <pkg>` to allow.
```

The same file installed with `node ../cli/bin/npm-cli.js install -g ../old.tgz`
under a temporary prefix. npm again warned that the postinstall was blocked,
and the global shim exited 1. In another empty project the real npx command
also exited 1.

```text
$ node ../cli/bin/npx-cli.js turbotokens --version
npm warn exec The following package was not found and will be installed: turbotokens@1.6.0
npm notice run npx
npm notice run 'turbotokens' --version
turbotokens: binary is missing. The installer downloads and verifies the native CLI.
If your policy permits install scripts, use the command for your npm version (npm -v).
npm 12+: npm install -g --allow-scripts=turbotokens turbotokens
npm 11 and earlier: npm install -g turbotokens --ignore-scripts=false
Native downloads: https://github.com/commits-sh/turbotokens/releases/latest
```

## Packed results

On macOS arm64, Node 22.23.2 and npm 10.9.8 packed the verified 1.6.0
executables and the revised launcher from commit `0c28cc3`. The npm set
digest was `025534bae13542f5ede1ce848c180b8856e24f4c9bdd836f7bc45f4b2187e303`.
Repeating `node packaging/verify-npm.mjs 1.6.0 "$out"` in a fresh directory
with Node 24.24.0 and npm 11.21.3 produced the same seven digests.
This is local test evidence only. The next release needs its own version,
review and set digest.

| Tarball | Compressed bytes |
| --- | ---: |
| turbotokens | 5,187 |
| darwin-arm64 | 3,993,962 |
| darwin-x64 | 4,363,640 |
| linux-arm64 | 4,333,627 |
| linux-x64 | 4,626,186 |
| win32-arm64 | 3,688,938 |
| win32-x64 | 4,108,025 |

The local registry saw requests for just the wrapper and darwin-arm64 tarballs
(3,999,149 bytes combined) from npm, pnpm, Yarn 4 and Bun. Yarn Classic
requested all seven (25,128,077 bytes) and linked two. These are distinct
tarballs requested, excluding metadata and repeat requests.

All clients launched the native version. The npm smoke test also checked
that a modified executable and an absent platform package both failed.
A separate synthetic report from the Apple silicon launcher matched the
Intel macOS binary under Rosetta byte for byte (830 bytes, 370 tokens).
Only macOS binaries ran locally. Linux and Windows execution remains a CI
check. The [Linux workflow](linux.md) covers both glibc and musl distributions.

## Repeating the packed checks

Run `node packaging/smoke-npm.mjs` for the host-only test. For the full set,
follow [release verification](README.md#release-order) to create `$out` and run
`node packaging/npm-registry.mjs "$out"`. It serves only the verified tarballs
and their metadata on a random loopback port. Its synthetic timestamp models
a release past the package manager's cooldown. A real new version can take
longer to become eligible under a minimum-age policy. Stop it after testing.

Use a new empty directory and home per client. Set `registry` below to the
printed loopback URL. Put the selected package manager on PATH.

```sh
export HOME="$PWD/home" npm_config_registry="$registry" npm_config_ignore_scripts=true
export npm_config_audit=false npm_config_fund=false npm_config_update_notifier=false
export npm_config_loglevel=error npm_config_progress=false CI=1 NO_PROXY=127.0.0.1
export npm_config_prefix="$HOME/prefix" npm_config_cache="$HOME/cache"
export BUN_CONFIG_REGISTRY="$registry"
mkdir -p "$npm_config_prefix/lib/node_modules"
printf '{"name":"probe","version":"1.0.0","private":true}\n' > package.json
```

After each global install, prepend `$npm_config_prefix/bin` to PATH for the
version check. Keep the original PATH free of existing Turbo Tokens binaries.
For pnpm, set `registry` to the same URL in the project's `.npmrc` and
`ignore-scripts=true`. For Bun, use a fresh `BUN_INSTALL_CACHE_DIR` and set
`[install]` → `registry` in `bunfig.toml` to the same URL.
For Yarn Classic, export `YARN_REGISTRY="$registry"` and set `packageManager`
to `yarn@1.22.22` in the disposable project if a parent directory specifies
another manager. For Yarn Modern use `YARN_NPM_REGISTRY_SERVER="$registry"`,
`YARN_UNSAFE_HTTP_WHITELIST=127.0.0.1` and `YARN_ENABLE_SCRIPTS=false`.
Only the synthetic registry uses HTTP. Registry writes are disabled.

## Local runs against packed tarballs

The transcripts below show the commands and trimmed output, with stderr
before stdout for each command and temporary pnpm home paths shown as
`$HOME`. npm 9 initially failed to inspect an empty global prefix, so the
fixture now creates its standard library directory. Yarn Classic initially
inherited a pnpm declaration from a parent directory. Its rerun pins the
manager in the test project. Neither fix changes the installed packages.

The default-policy npm 12 run unset `npm_config_ignore_scripts` and used one
synthetic Claude entry. All other runs disabled scripts. The upgrade used the
published tarball as `old.tgz`, added a stale `vendor/turbotokens` file and
installed the local registry's `latest` into the same prefix. The old
`install.js` was gone and the new launcher worked. Both packages deliberately
had version 1.6.0. A public upgrade to a higher version has yet to ship.

### npm 9

```text
$ npm --version
9.9.4
$ npx turbotokens --version
turbotokens 1.6.0
$ npm install -g turbotokens
added 2 packages in 806ms
$ turbotokens --version
turbotokens 1.6.0
$ npm install turbotokens
added 2 packages in 1s
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
$ npm ci --offline
added 2 packages in 613ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
```

### npm 10

```text
$ npm --version
10.9.8
$ npx turbotokens --version
turbotokens 1.6.0
$ npm install -g turbotokens
added 2 packages in 304ms
$ turbotokens --version
turbotokens 1.6.0
$ npm install turbotokens
added 2 packages in 431ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
$ npm ci --offline
added 2 packages in 463ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
```

### npm 11

```text
$ npm --version
11.21.3
$ npx turbotokens --version
turbotokens 1.6.0
$ npm install -g turbotokens
added 2 packages in 558ms
$ turbotokens --version
turbotokens 1.6.0
$ npm install turbotokens
added 2 packages in 1s
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
$ npm ci --offline
added 2 packages in 648ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
```

### npm 12.0

```text
$ npm --version
12.0.0
$ npx turbotokens --version
turbotokens 1.6.0
$ npm install -g turbotokens
added 2 packages in 768ms
$ turbotokens --version
turbotokens 1.6.0
$ npm install turbotokens
added 2 packages in 650ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
$ npm ci --offline
added 2 packages in 436ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
```

### npm 12.2

```text
$ npm --version
12.2.3
$ npx turbotokens --version
turbotokens 1.6.0
$ npm install -g turbotokens
added 2 packages in 418ms
$ turbotokens --version
turbotokens 1.6.0
$ npm install turbotokens
added 2 packages in 671ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
$ npm ci --offline
added 2 packages in 551ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
```

### npm 12 with default script policy

```text
$ npm --version
12.2.3
$ npx turbotokens
╭────────────────────────────────────────────╮
│                                            │
│  Coding (Agent) CLI Usage Report - Daily   │
│              Detected: Claude              │
│                                            │
╰────────────────────────────────────────────╯

┌───────────┬──────────────┬───────────┬──────────┬──────────┬──────────────┬────────────┬──────────────┬────────────┐
│ Date      │ Agent        │ Models    │    Input │   Output │ Cache Create │ Cache Read │ Total Tokens │ Cost (USD) │
├───────────┼──────────────┼───────────┼──────────┼──────────┼──────────────┼────────────┼──────────────┼────────────┤
│ 2026-12-… │ All          │           │      100 │      200 │           30 │         40 │          370 │      $0.12 │
├───────────┼──────────────┼───────────┼──────────┼──────────┼──────────────┼────────────┼──────────────┼────────────┤
│           │ - Claude     │ -         │      100 │      200 │           30 │         40 │          370 │      $0.12 │
│           │              │ sonnet-4  │          │          │              │            │              │            │
├───────────┼──────────────┼───────────┼──────────┼──────────┼──────────────┼────────────┼──────────────┼────────────┤
│ Total     │              │           │      100 │      200 │           30 │         40 │          370 │      $0.12 │
└───────────┴──────────────┴───────────┴──────────┴──────────┴──────────────┴────────────┴──────────────┴────────────┘
$ npx turbotokens --version
turbotokens 1.6.0
$ npm install -g turbotokens
added 2 packages in 793ms
$ turbotokens --version
turbotokens 1.6.0
$ npm install turbotokens
added 2 packages in 556ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
$ npm ci --offline
added 2 packages in 491ms
$ ./node_modules/.bin/turbotokens --version
turbotokens 1.6.0
```

### Replacing the published 1.6.0 installation

```text
$ npm install -g ./old.tgz
added 1 package in 333ms
$ npm install -g turbotokens@latest
added 1 package, and changed 1 package in 849ms
$ turbotokens --version
turbotokens 1.6.0
```

### pnpm 10

```text
$ pnpm --version
10.34.10
$ pnpm add --ignore-scripts turbotokens
$ pnpm exec turbotokens --version
turbotokens 1.6.0
```

### pnpm 11

```text
$ pnpm --version
11.29.1
$ pnpm add --ignore-scripts turbotokens
Progress: resolved 1, reused 0, downloaded 0, added 0
Packages: +2
++
Packages are cloned from the content-addressable store to the virtual store.
  Content-addressable store is at: $HOME/pnpm/store/v11
  Virtual store is at:             node_modules/.pnpm
Progress: resolved 7, reused 0, downloaded 2, added 2, done

dependencies:
+ turbotokens 1.6.0

Done in 1.1s using pnpm v11.29.1
$ pnpm exec turbotokens --version
turbotokens 1.6.0
```

### pnpm 12

```text
$ pnpm --version
12.30.1
$ pnpm add --ignore-scripts turbotokens
Progress: resolved 0, reused 0, downloaded 1, added 0
Packages are cloned from the content-addressable store to the virtual store.
  Content-addressable store is at: $HOME/pnpm/store/v11
  Virtual store is at:             node_modules/.pnpm
Progress: resolved 2, reused 0, downloaded 2, added 2, done
Packages: +2 (100% downloaded)
↓↓

dependencies:
+ turbotokens 1.6.0

Done in 201ms using pnpm v12.30.1
$ pnpm exec turbotokens --version
turbotokens 1.6.0
```

### Yarn Classic

```text
$ yarn --version
1.22.22
$ yarn add --ignore-scripts --no-progress turbotokens
warning ../../../../package.json: No license field
warning Ignored scripts due to flag.
yarn add v1.22.22
info No lockfile found.
[1/4] Resolving packages...
[2/4] Fetching packages...
[3/4] Linking dependencies...
[4/4] Building fresh packages...
success Saved lockfile.
success Saved 2 new dependencies.
info Direct dependencies
└─ turbotokens@1.6.0
info All dependencies
├─ @commits-sh/turbotokens-darwin-arm64@1.6.0
└─ turbotokens@1.6.0
Done in 1.42s.
$ yarn --silent turbotokens --version
warning ../../../../package.json: No license field
turbotokens 1.6.0
```

### Yarn Plug’n’Play

```text
$ yarn --version
4.19.0
$ yarn add turbotokens
➤ YN0000: · Yarn 4.19.0
➤ YN0000: ┌ Resolution step
➤ YN0085: │ + turbotokens@npm:1.6.0, and 6 more.
➤ YN0000: └ Completed
➤ YN0000: ┌ Fetch step
➤ YN0013: │ 2 packages were added to the project (+ 7.3 MiB).
➤ YN0000: └ Completed
➤ YN0000: ┌ Link step
➤ YN0000: └ Completed
➤ YN0000: · Done in 0s 235ms
$ yarn turbotokens --version
turbotokens 1.6.0
```

### Bun

```text
$ bun --version
1.3.11
$ bun add --ignore-scripts turbotokens
Resolving dependencies
Resolved, downloaded and extracted [18]
Saved lockfile
bun add v1.3.11 (af24e281)

installed turbotokens@1.6.0 with binaries:
 - turbotokens

2 packages installed [144.00ms]
$ bunx turbotokens --version
turbotokens 1.6.0
$ bunx --bun turbotokens --version
turbotokens 1.6.0
```

### Intel macOS compatibility

The older runtime check used a separate pack under Intel Node 14.14.0 and
npm 6.14.8 on PATH, with Node 22 as the test runner. The smoke test sets
`npm_config_ignore_scripts=true` and exercises both installed shims. It skips
npm 6's standalone npx. Two launcher tests initially exceeded 15 seconds
under translation. All 11 passed with the longer cross-architecture timeout.

```text
$ "$runner" packaging/smoke-npm.mjs
npm 6.14.8 • local and global shims passed for darwin-x64
Rejected a modified executable and a missing platform package
```
