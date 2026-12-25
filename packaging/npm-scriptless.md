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
export npm_config_prefix="$HOME/prefix" npm_config_cache="$HOME/cache"
export YARN_REGISTRY="$registry" BUN_CONFIG_REGISTRY="$registry"
mkdir -p "$npm_config_prefix"
printf '{"name":"probe","version":"1.0.0","private":true}\n' > package.json
```

For Yarn Modern use `YARN_NPM_REGISTRY_SERVER="$registry"`,
`YARN_UNSAFE_HTTP_WHITELIST=127.0.0.1` and `YARN_ENABLE_SCRIPTS=false`.
Only the synthetic registry uses HTTP. Registry writes are disabled.
