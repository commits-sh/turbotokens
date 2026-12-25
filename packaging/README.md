# Release packaging

The Rust version in `rust/Cargo.toml` is the binary's source of truth. The npm wrapper and Homebrew formula must match the published native release.

## Before publishing

1. Run the workspace tests, Clippy, and formatting checks under `rust/`.
2. Push the version tag to build all six release assets in `.github/workflows/release.yml`.
3. Download the release assets and verify their SHA-256 digests against GitHub's release metadata.
4. Update all four checksums in `Formula/turbotokens.rb` and all six in `npm/checksums.json`. Set the formula and npm package versions to the release version.
5. Run the packaging tests from the repository root:

```sh
python3 -m unittest discover -s packaging/tests -v
npm test --prefix npm
node packaging/smoke-npm.mjs
```

The npm smoke test serves the packed launcher and verified host package from a temporary read-only registry. It exercises npx and local and global installs with scripts blocked, then checks offline use and rejection of missing or damaged binaries. It uses the published GitHub release binary, so help assertions must match that release, not unreleased commands on `main`. It works on macOS, Linux, and Windows. The shell tests use a local archive and require a Unix shell.

## Homebrew

This repository is the Commits tap. Update [the formula](../Formula/turbotokens.rb) alongside the npm checksums. Test in a clean Homebrew prefix.

```sh
brew tap commits-sh/tap https://github.com/commits-sh/turbotokens.git
brew install commits-sh/tap/turbotokens
brew test commits-sh/tap/turbotokens
```

The formula includes macOS and Linux builds for arm64 and x64. Mirror the verified formula to the [original tap](https://github.com/maxmoneycash/homebrew-tap) for existing users. They can run `brew update && brew upgrade turbotokens`.

## npm

### Release order

1. Use a **new**, reviewed Rust release after 1.6.0. The published `turbotokens@1.6.0` is immutable. Never try to ship the changed wrapper at that version. The [native workflow](../.github/workflows/release.yml) still runs first. It uploads six archives, `SHA256SUMS`, `binary-checksums.json` and the pricing record.
2. Match the version, archive pins and Homebrew formula as above. Copy the release's `binary-checksums.json` to `npm/`. In `npm/package.json`, set `version` **and all six optional dependency versions** to the same exact release without `v`. No ranges. Keep the package names under the Commits scope. Review and merge these changes before dispatch.
3. From a clean checkout of that reviewed `main` revision on Linux or macOS, use Node 24.24.0 and its bundled npm, as in [npm-publish.yml](../.github/workflows/npm-publish.yml). Run the packaging checks above. Then generate the complete npm set in a fresh directory.

```sh
version=$(node -p 'require("./npm/package.json").version')
out=$(mktemp -d)
node packaging/verify-npm.mjs "$version" "$out"
(cd "$out" && shasum -a 256 -c SHA256SUMS)
node packaging/smoke-npm.mjs "$out"
for file in "$out"/*.tgz; do
  tar -tvzf "$file"
  tar -xOzf "$file" package/package.json
done
```

The verifier compares all six GitHub archive hashes with the committed pins before extraction and checks the six executable hashes independently. Review all seven tarballs. Each platform contains only the manifest, MIT license and executable. The launcher contains five files. Confirm the executable modes and review the launcher, its SHA-256 pins, manifest and documentation. Record the last printed digest, **the SHA-256 of the npm set's SHA256SUMS**. This differs from the GitHub archive list and from any individual tarball digest.

### One-time npm owner setup

An authorized `@commits-sh` organization maintainer needs permission to create [public scoped packages](https://docs.npmjs.com/creating-and-publishing-scoped-public-packages/) and manage their publishing settings. Check the six names first. An unauthenticated 404 does not prove ownership or availability. If any name already exists, verify its ownership and contents before proceeding.

The names are `@commits-sh/turbotokens-{darwin,linux,win32}-{arm64,x64}`. For each missing package, the owner can publish a metadata-only prerelease under a separate tag with 2FA. This reserves the name and leaves the actual release for GitHub provenance. Run this **only for confirmed new names**, from a clean checkout, after authorization. The loop assumes all six are new.

```sh
set -e
for target in darwin-arm64 darwin-x64 linux-arm64 linux-x64 win32-arm64 win32-x64; do
  bootstrap=$(mktemp -d)
  printf '{"name":"@commits-sh/turbotokens-%s","version":"0.0.0-bootstrap.0","license":"MIT","description":"Reserved for Turbo Tokens native releases","repository":"github:commits-sh/turbotokens"}\n' "$target" > "$bootstrap/package.json"
  (cd "$bootstrap" && npm publish --registry=https://registry.npmjs.org --access public --tag bootstrap --ignore-scripts)
done
```

On npmjs.com, open each platform package's **Settings → Trusted publishing → GitHub Actions**. Enter owner `commits-sh`, repository `turbotokens`, workflow filename `npm-publish.yml`, no environment. Enable direct **npm publish**. Confirm the existing unscoped `turbotokens` publisher has those same settings. Configure close to dispatch so the first successful publish falls within npm's [two-day validation window](https://docs.npmjs.com/trusted-publishers/). CI uses GitHub OIDC. No npm secret is required.

### Dispatch and verify

In [Publish Turbo Tokens to npm](https://github.com/commits-sh/turbotokens/actions/workflows/npm-publish.yml), choose **Run workflow** on `main`. Enter the exact version and the reviewed **set** digest. The workflow rebuilds the set, checks every byte against review, preflights all seven registry versions, then publishes each platform with provenance. It confirms the registry's SHA-512 integrity before publishing the wrapper last.

For a partial failure, check registry propagation and the trusted publisher for the affected package. If the wrapper is absent, rerun with the same revision, version and digest. Matching platforms are reused. A conflicting immutable version requires a fresh coordinated release. If the wrapper exists, verify it directly before taking any other action.

```sh
for name in $(node -p 'Object.keys(require("./npm/package.json").optionalDependencies).join(" ")') turbotokens; do
  npm view "$name@$version" author _npmUser dist.integrity dist.attestations
done
(cd "$out" && npx "turbotokens@$version" --version && npx turbotokens --version)
```

See [the design comparison and local registry results](npm-scriptless.md).

## Direct downloads

GitHub Releases contains `.tar.gz` archives for macOS/Linux and `.zip` archives for Windows, for both x64 and arm64. Each includes the binary, README, and license. Windows users can extract the archive and place `turbotokens.exe` on their PATH.

The archive's short README comes from `RELEASE_README.md`. Packaging replaces
`@REVISION@` with the built commit so its guide links match the binary. The
repository README's images and relative links are intended for GitHub.

The shell installer supports `TURBOTOKENS_VERSION` (for example `v1.1.3`) and `TURBOTOKENS_INSTALL_DIR`. Test it in a temporary directory before release:

```sh
TURBOTOKENS_VERSION=v1.1.3 TURBOTOKENS_INSTALL_DIR=/tmp/turbotokens-install sh install.sh
/tmp/turbotokens-install/turbotokens --version
```

## Reproducing release pricing

Each release workflow resolves one LiteLLM commit and downloads its pricing
snapshot once. Every native target verifies the same bytes before Cargo runs.
The release's `release-inputs.json` records the source revision, pricing commit,
immutable URL, byte count, and SHA-256. Download that JSON and its pricing URL
to reproduce the embedded input with `TURBOTOKENS_PRICING_JSON_PATH`.

For a manual workflow run, set `pricing_commit` to the full LiteLLM commit SHA
from a previous release. Omitting it resolves the current LiteLLM revision once;
individual platform builds do not fetch a newer copy independently. This pins
pricing input, not the entire toolchain or a bit-for-bit reproducible binary.

### Pricing checked for 1.6.0

Use `pricing_commit=932ccd5e583d6aef5c640d7fda337db2751ece28` for manual validation.
The [LiteLLM file](https://raw.githubusercontent.com/BerriAI/litellm/932ccd5e583d6aef5c640d7fda337db2751ece28/model_prices_and_context_window.json)
is 6,559,749 bytes with SHA-256
`1c9071fe61c10344ce90349daa52d9da1c96deb077ca2a4385768ab9046f0d22`.
A tag push resolves LiteLLM again. Check the published `release-inputs.json` and
repeat the offline check if the digest differs.

| Model | Input | Output | Cache read |
| --- | ---: | ---: | ---: |
| `claude-opus-5-6` | $4 | $20 | $0.20 |
| `claude-sonnet-5-6` | $2 | $10 | $0.10 |

Rates are USD per million tokens. For each model, use a synthetic Claude Code
log with separate days for 100,000 input, output and cache-read tokens.
With `turbotokens claude daily --offline --json --timezone UTC`, expect
$0.40, $2.00 and $0.02 for Opus and $0.20, $1.00 and $0.01 for Sonnet.

## Longer native checks

The release workflow tests synthetic reports and live log changes on all six
native targets. A manual run can also stress each target for 30 minutes, one
hour, or five hours using `soak_seconds`. Pull requests and version tags keep the
short checks. Manual runs retain archives and JSON evidence without publishing.

```sh
gh workflow run release.yml --repo commits-sh/turbotokens \
  --ref main -f soak_seconds=3600
```

Choose a reviewed branch or version tag with `--ref`. Record the run's commit SHA
alongside its evidence so the tested revision is unambiguous.
Each target runs the deterministic [Claude mutation harness](../rust/bench/stress-claude.py)
with isolated synthetic logs, checks all four token categories and recorded cost,
and requires cached/uncached JSON parity. This does not cover every agent or
application integration.
