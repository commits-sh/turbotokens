# Verify a live Mac feed

**Did this Mac observe at least 10,000 new Claude Code and Codex output tokens in one hour?**

Test a prediction with a signed stream. The example runs locally, uses no money and requires no wallet. Each recording gets its own public key. The signature authenticates the reported readings. A device owner can edit logs, change the clock or stop reporting. This example cannot certify provider activity or safely settle bets.

## Replay the example

Use Node.js 22+ from this directory. The Mac recorder signed 361 synthetic observations with a disposable key. These timestamps simulate an hour.

```sh
key=4c03ac5e03ab3431ff9b6c36d571fb030a372cd89d217941e5cccbeda0ee4cfa
node verify.mjs demo.ndjson "$key" | tail -1
node --test *.test.mjs
```

Expect **10,052** new output tokens and a local **yes**. Change one value or drop a line and verification fails. Early stops void the round. An incomplete recording has no result.

## Chart the output rate

Run the local viewer with Node.js 22+. Open the loopback URL it prints. Stop with Control-C.

```sh
node chart.mjs --demo
```

Switch between **15s**, **1m** and **5m**. Point at a candle, tap or use the arrow keys to inspect its rate and volume. **End** follows the latest reading. **CSV** exports the selected interval after the recording closes. The unsigned sample contains 133,475 simulated output tokens.

| Source | Command |
| --- | --- |
| Signed example above | `node chart.mjs demo.ndjson "$key"` |
| Completed recording | `node chart.mjs FILE EXPECTED_PUBLIC_KEY` |
| Live Mac | `node chart.mjs --follow FILE EXPECTED_PUBLIC_KEY` |

The browser receives only the calculated bars and recording status. The private URL works on this machine. Anyone with that URL on the same machine can see your chart while the viewer runs. **Verified replay** means the pinned key signed a complete recording. It can include synthetic activity.

### Use the data in your app

```sh
node candles.mjs demo.ndjson "$key" > candles.ndjson
```

The sample produces **240 fifteen-second bars** with **10,052** output tokens in total. The first bar opens at 0, reaches 28 and closes at 0. Its volume is 28.

| Field | Meaning |
| --- | --- |
| `open`, `high`, `low`, `close` | New output observed in the trailing second, in tokens/s. Each increase enters at its signed timestamp and expires exactly one second later. |
| `volume` | Sum of increases inside this bar. A jump can affect the next bar's rate while contributing volume only once. |
| `start`, `from`, `end` | UTC milliseconds. Bars align to multiples of 15 seconds. Coverage runs from `from` inclusive to `end` exclusive. `partial` marks clipped edges of the hour. |
| `seq` | Signed observation that advanced the chart. Several bars can share one observation. |

Replace the current bar on each `update`. Store a `bar` when the next verified reading crosses its boundary. Keep the whole chart provisional until `complete`. Discard it on `void`, an error or an interrupted stream. No new reading means no update. A signed heartbeat can confirm an idle period.

The rate measures **when the Mac observed output**. Bursty log writes can produce tall wicks. The chart cannot recover individual generation times or quote a market price. The source readings carry signatures. Anyone can recompute the bars from the same recording.

## Follow your Mac

Requires Commits for Mac 0.5.37 or later. If your menu lacks this action, use the sample above. Ordinary `turbotokens stream` output is unsigned.

1. Pair [Commits for Mac](https://commits.sh/download/mac). Choose **More → Start signed feed · 1 hr**.
2. Choose **Show feed in Finder** and **Copy feed public key**. Put that key and the file path into the command below. Start within 30 seconds of the first reading.
3. Keep the Mac awake. The recording stays on your Mac. To end early, choose **Stop signed feed**.

```sh
node candles.mjs --follow "/path/to/feed.ndjson" EXPECTED_PUBLIC_KEY
```

Use `verify.mjs` in place of `candles.mjs` for the cumulative counter. Both commands read the opening and then wake on local file changes. For an existing pipe use `-` as the file and omit `--follow`. For a completed recording, omit `--follow` and supply its path. Get the public key separately from the person who started the feed. A key copied from an untrusted recording lets anyone substitute a different feed.

### Measure local latency

Run `node latency.mjs` to time 200 synthetic writes in a temporary directory. Each sample starts after a signed append returns and ends when the matching verified candle update arrives in the same Node process. The test checks every sequence and total. It excludes generation, agent logging, Mac collection and signing, rendering and network delays.

## What counts

| Signal | Rule |
| --- | --- |
| Opening | Zero new output. Ignore usage before the first sample. |
| Reading | Sum new output observed by the Mac's Claude Code and Codex readers. Inputs, cache reads, cache writes and estimated costs stay out. |
| Cadence | In Mac 0.5.38, active writes can wake the recorder between regular scans. Version 0.5.37 samples about once per second. Both sign changes and send a heartbeat about every ten seconds when idle. A single write may cover several seconds of generation. |
| Clock | Use the last observation strictly before the one-hour boundary. The closing sample cannot add late output. |
| Failure | Reject broken links, wrong keys, counter regressions and gaps over 30 seconds. The live verifier also expires a silent stream and refuses timestamps more than five seconds ahead of its clock. |

Every line has seven fields. The signed message is UTF-8, with decimal integers and lowercase hexadecimal keys and hashes.

```text
commits.sh/claude-codex-output/v1|pubkey|seq|ts|output|prev|state
```

`sig` is the Ed25519 signature. `ts` is Unix time in milliseconds. `seq` starts at zero. `prev` is SHA-256 of the prior message, or 64 zeros at opening. States are `open`, `tick`, `close` and `cancel`. Counts and timing can reveal activity patterns. Keep files private unless you choose to share them.

## Try the Solana check

The [adapter](solana.mjs) constructs a [native Ed25519 instruction](https://solana.com/docs/core/programs/precompiles) for a frame. These optional libraries run the local simulation. Install them in an empty temporary directory.

```sh
deps=$(mktemp -d)
npm install --prefix "$deps" --ignore-scripts --no-audit --no-fund @solana/kit@8.6.0 litesvm@1.6.4
NODE_PATH="$deps/node_modules" node solana.mjs demo.ndjson "$key"
```

Node checks the entire recording and computes the example outcome. LiteSVM executes the closing signature check and rejects a modified signature. No transaction is sent to a public cluster. A real market would still need independent observation times, a rule for missing data, a pinned source and protection against manipulated usage.
