# README visuals

The README masthead is an animated SVG. The screenshots, terminal recording and exported cards below it come from the CLI.

The terminal screenshots and SVG exports use generated Claude Code and Codex logs. The browser dashboard also includes synthetic Gemini CLI sessions. They contain no personal usage history. Performance figures come from the separate [benchmarks](../rust/bench/README.md).

## Verify the numbers

The [daily fixture](fixtures/daily.json) ends on December 12, 2026 UTC. The Codex row has 141,379 uncached input tokens, 40,000 cache reads and 34,153 output tokens. On the standard short-context tier, `(141379 × 8 + 40000 × 0.40 + 34153 × 40) / 1000000` gives **$2.513152**. Claude adds **$1.0758146**. Rounding after addition gives **$3.59** for that day.

These are the standard rates used by the examples, checked against the provider tables on December 12, 2026 UTC. Prices are USD per million tokens. The synthetic requests use short contexts, ordinary service and five-minute Claude cache writes. A dash means the example has no writes for that model.

| Model ID | Input | Cache write | Cache read | Output | Source |
| --- | ---: | ---: | ---: | ---: | --- |
| `claude-opus-5-5` | 4 | 5 | 0.20 | 20 | [Anthropic](https://platform.claude.com/docs/en/about-claude/pricing) |
| `claude-fable-5-2` | 8 | 10 | 0.20 | 40 | [Anthropic](https://platform.claude.com/docs/en/about-claude/pricing) |
| `gpt-6.3-astra` | 8 | — | 0.40 | 40 | [OpenAI](https://developers.openai.com/api/docs/pricing/) |
| `gpt-6.2-sol` | 2 | — | 0.10 | 10 | [OpenAI](https://developers.openai.com/api/docs/pricing/) |
| `gemini-4-carbon` | 4 | — | 0.20 | 20 | [Google](https://aistudio.google.com/docs/pricing#gemini-4-carbon) |

`node --test examples/dashboard.test.mjs` independently recomputes all fixture costs using these rates, checks the dashboard shares quoted in the README and reconciles the banner with the last day. When refreshing the sample, recheck model IDs, context thresholds and cache prices against the providers. Update the dated table and test together. Subscription bills, priority processing, one-hour caches and custom rates can differ.

## Refresh the dashboard

```sh
python3 demo/dashboard.py --binary rust/target/release/turbotokens
node --test examples/dashboard.test.mjs
```

The generator creates a separate temporary home for each of two machines. It runs `daily --offline --timezone UTC --by-agent --json`, checks the totals and writes compact model rows to [the standalone report](../examples/dashboard.html). The screenshots in `assets/dashboard.png` and `assets/dashboard-mobile.png` show the default view at 1180 and 390 CSS pixels. Capture the full page, with no tooltip open. The CLI embeds this file at compile time, so rebuild after editing it.

## Capture the product

Build the current binary and run the capture from the repository root.

```sh
python3 demo/showcase.py --binary rust/target/release/turbotokens
```

This creates a temporary dataset using seed 42, runs the actual daily, heatmap, and wrapped commands, and records 12 seconds of `live --offline` in a real PTY while synthetic events are appended. The child has an isolated environment. The live recording preserves elapsed time; its data feed is synthetic.

To inspect the machine-readable stream in your own terminal, run the following command.

```sh
rust/target/release/turbotokens stream --offline --interval 100
```

The first line is a snapshot. Startup can replay earlier usage events. Keep the snapshot and those events separate when calculating totals. Stop with Ctrl-C.

`fixtures/capture.json` records the version, date, and commands. Text, JSON, SVG, and asciicast output are saved in `fixtures/`. The SVG exports in `assets/` are direct CLI output, with no palette swap or edited statistics. The yearly card may show fewer project details for adapters that do not expose them.

## Render terminal captures

The text renderer draws box borders as continuous vectors. The asciicast renderer interprets the terminal with pyte. Use Python with pyte installed for the latter.

```sh
python3 demo/render_text.py demo/fixtures/daily.txt assets/daily-report.svg
rsvg-convert -z 2 assets/daily-report.svg -o assets/daily-report.png

python3 demo/render_svg.py demo/fixtures/live.cast assets/live-dashboard.svg 104 40 15 trim
rsvg-convert -z 2 assets/live-dashboard.svg -o assets/live-dashboard.png

python3 demo/render_gif.py demo/fixtures/live.cast assets/live-demo.gif
```

The animation renderer needs pyte, Pillow, and `rsvg-convert`. It samples the original recording at two frames per second, preserves elapsed time, and adds a two-second final hold. A shared GIF palette keeps the background steady.

These are optional asset-generation tools. They are not runtime dependencies of turbotokens.

The benchmark plotters also use this material through `demo/glass.py`. They require matplotlib and `rsvg-convert`; the checked-in measurements remain the source of every plotted value.

## Brand and social image

```sh
python3 demo/brand.py
rsvg-convert assets/social-card.svg -o assets/social-card.png
```

The opening count is the Codex subtotal on the last day of [the daily report](fixtures/daily.json). The animation adds the Claude Code usage to reach the daily total. The six-second timing illustrates addition. It says nothing about how long the model took. It uses the Count-up, Line Draw and Stagger effects from the [Data Story motion guide](https://github.com/gongnyang/awesome-ai-motion/tree/main/recipes/data-story), with custom paths for the lettering and turbine. The surrounding picture element selects a still when the reader requests reduced motion. Keep the mobile sources before the desktop fallback.

The synthetic session IDs and timestamps are generated locally. The checked-in captures used a local build from `96441cd` with a December 12, 2026 LiteLLM snapshot. The CLI version in the capture metadata is the workspace version. A downloaded binary with an older snapshot can give different cost estimates. Check [Anthropic](https://platform.claude.com/docs/en/about-claude/models/overview) and [Codex](https://developers.openai.com/codex/models/) when refreshing these model IDs. Keep older regression cases intact so historical logs continue to work.

The 1280 × 640 social image is ready to select under the repository’s social preview settings.

## Older tooling

`seed.sh`, `feed.sh`, `cast_to_ansi.py`, `render_cast.py`, `light_svg.py`, `speed_chart.py`, and `social_card.py` remain available for older recordings. The current README uses the workflow above. In particular, do not palette-swap native SVGs for new product previews. Render what the released CLI produces.
