# Release packaging

The Rust version in `rust/Cargo.toml` is the binary's source of truth. The npm wrapper and Homebrew formula must match the published release they download.

## Before publishing

1. Run the workspace tests, Clippy, and formatting checks under `rust/`.
2. Push the version tag to build all six release assets in `.github/workflows/release.yml`.
3. Download the release assets and verify their SHA-256 digests against GitHub's release metadata.
4. Update all four checksums in `Formula/turbotokens.rb` and all six in `npm/checksums.json`. Set the formula and npm package versions to the release version.
5. Run the packaging tests from the repository root:

```sh
python3 -m unittest discover -s packaging/tests -v
node packaging/smoke-npm.cjs
```

The npm smoke test packs the package, installs it in a temporary directory, exercises the executable shim, and checks missing-binary and checksum-failure handling. It downloads the published GitHub release binary, so help assertions must match that release, not unreleased commands on `main`. It works on macOS, Linux, and Windows. The shell tests use a local archive and require a Unix shell.

## Homebrew

This repository is the Commits tap. Update [the formula](../Formula/turbotokens.rb) alongside the npm checksums. Test in a clean Homebrew prefix.

```sh
brew tap commits-sh/tap https://github.com/commits-sh/turbotokens.git
brew install commits-sh/tap/turbotokens
brew test commits-sh/tap/turbotokens
```

The formula includes macOS and Linux builds for arm64 and x64. Mirror the verified formula to the [original tap](https://github.com/maxmoneycash/homebrew-tap) for existing users. They can run `brew update && brew upgrade turbotokens`.

## npm

Commits publishes the existing [`turbotokens` package](https://www.npmjs.com/package/turbotokens) from this repository. The tarball contains a downloader and a Node launcher. Its six SHA-256 pins tie the installer to the native release. The binary goes into `vendor/` at install time.

From a clean checkout of reviewed `main`, use Node 24.24.0 and its bundled npm on macOS or Linux. Run the packaging tests above, then check the version, release checksums and contents of the exact tarball you plan to publish.

```sh
version=$(node -p 'require("./npm/package.json").version')
out=$(mktemp -d)
node packaging/verify-npm.mjs "$version" "$out"
tar -tzf "$out/turbotokens-$version.tgz"
```

Review those six files and the SHA-256 printed by the verifier. In [Publish Turbo Tokens to npm](https://github.com/commits-sh/turbotokens/actions/workflows/npm-publish.yml), choose **Run workflow** on `main`. Enter the exact version and digest. A checksum or content mismatch stops publication. npm trusts only this workflow through [GitHub Actions OIDC](https://docs.npmjs.com/trusted-publishers/). It publishes the verified tarball with provenance and needs no stored npm token.

Verify the publisher, integrity and provenance, then run the public package outside the checkout. With npm 12 add `--allow-scripts=turbotokens` after `npx`.

```sh
npm view "turbotokens@$version" author _npmUser dist.integrity dist.attestations
(cd "$out" && npx --yes "turbotokens@$version" --version)
```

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
