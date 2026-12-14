# turbotokens

Token usage and estimated cost reports for AI coding agents. This archive
contains the native executable; it needs no Node.js runtime or turbotokens
account. Reports read the usage logs already on your machine.

## Run from the extracted folder

On **macOS or Linux**, open a terminal in this folder:

```sh
./turbotokens --version
./turbotokens doctor
./turbotokens claude daily --offline
```

On **Windows**, open PowerShell in this folder:

```powershell
.\turbotokens.exe --version
.\turbotokens.exe doctor
.\turbotokens.exe claude daily --offline
```

Replace `claude` with `codex` to read Codex logs, or omit the agent and report
arguments to see daily usage across detected agents. Add `--json` for scripts.
`doctor` explains which log directories were found. Costs are estimates.

To run the command from any folder, add the extracted folder to your PATH.
The installation guide below includes steps for each platform and WSL.

## Explore your usage

Try the offline report with synthetic data first. Open `sample.html` locally
and choose **7D → What changed? → Model** to compare two weeks.

```sh
turbotokens dashboard --demo --out sample.html
turbotokens dashboard --last 30 --timezone UTC --out report.html
turbotokens stream --agent codex --totals --offline
```

Keep `report.html` private. It contains your usage, dates and model names.
The stream reports updated daily totals and a recent token rate. Replace
the previous value for each agent, device and day with each new snapshot.
Press Ctrl-C to stop.

## Check estimates before publishing

A report can count tokens even when a model has no known price. Watch for
warnings on stderr. Set `TURBOTOKENS_REQUIRE_PRICING=1` to reject JSON exports
with flagged usage.

For recurring reports, save an accepted `monthly --json --by-agent` export.
Set `TURBOTOKENS_PREVIOUS_MONTHLY` to its path and run the same command with
the same sources and settings. Write the new report to a **different file**.
Check the exit status before replacing the saved copy.
[See the checks and their limits](https://github.com/commits-sh/turbotokens/blob/@REVISION@/docs/usage.md#checking-estimates-before-publication).

## Guides for this release

- [Combine devices or build a live chart](https://github.com/commits-sh/turbotokens/blob/@REVISION@/examples/README.md)
- [Install, verify checksums, and configure PATH](https://github.com/commits-sh/turbotokens/blob/@REVISION@/docs/installation.md)
- [Migrate an existing ccusage integration](https://github.com/commits-sh/turbotokens/blob/@REVISION@/docs/migrating-from-ccusage.md)
- [Reports, live monitoring, and other commands](https://github.com/commits-sh/turbotokens/blob/@REVISION@/docs/usage.md)
- [Full README and examples](https://github.com/commits-sh/turbotokens/blob/@REVISION@/README.md)
- [Report a bug](https://github.com/commits-sh/turbotokens/issues/new?template=bug_report.yml)

MIT licensed. See the included `LICENSE`. turbotokens began as a fork of
[ccusage](https://github.com/ccusage/ccusage) by @ryoppippi; its attribution is
preserved.
