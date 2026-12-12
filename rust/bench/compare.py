#!/usr/bin/env python3
"""Compare native daily or monthly JSON reports on identical synthetic Claude logs.

All tools get a warm-up before interleaved measurements. No package manager
or network pricing warm-up is included. Checks all four token categories on
every run; pricing and JSON schemas are intentionally not compared.
"""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile
import time


def counters(tool, output):
    report = json.loads(output)
    if tool == 'tokscale':
        return [sum(row[key] for row in report['entries'])
                for key in ('input', 'output', 'cacheWrite', 'cacheRead')]
    return [report['totals'][key] for key in
            ('inputTokens', 'outputTokens', 'cacheCreationTokens', 'cacheReadTokens')]


def fixture_counters(data):
    # Check each column against the original synthetic records as well as
    # the generator's total. No tool gets to define the expected answer.
    keys = ('input_tokens', 'output_tokens', 'cache_creation_input_tokens', 'cache_read_input_tokens')
    counts = [0] * len(keys)
    for path in data.rglob('*.jsonl'):
        with path.open() as lines:
            for line in lines:
                usage = json.loads(line)['message']['usage']
                for index, key in enumerate(keys):
                    counts[index] += usage[key]
    if sum(counts) != int((data / 'TOTAL_TOKENS').read_text()):
        raise RuntimeError('Generator total differs from original records')
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for tool in ('turbotokens', 'ccusage'):
        parser.add_argument('--' + tool, type=Path, required=True)
    parser.add_argument('--baseline', type=Path, help='Second Turbo Tokens build with a separate cache')
    parser.add_argument('--tokscale', type=Path, help='Required for the monthly comparison')
    parser.add_argument('--tokscale-offline', action='store_true',
                        help='Pass --offline to recent Tokscale releases')
    parser.add_argument('--data', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--sizes', nargs='+', type=int, default=[1, 5, 10, 25, 50])
    parser.add_argument('--runs', type=int, default=5)
    parser.add_argument('--report', choices=('daily', 'monthly'), default='monthly')
    args = parser.parse_args()
    if args.runs < 3:
        parser.error('Use at least three runs')
    if args.report == 'monthly' and not args.tokscale:
        parser.error('--tokscale is required for monthly reports')
    names = ['turbotokens', 'ccusage']
    if args.baseline:
        names.insert(0, 'baseline')
    if args.report == 'monthly':
        names.append('tokscale')
    binaries = {name: getattr(args, name).resolve() for name in names}
    tools = {name: {
        'version': subprocess.check_output([str(path), '--version'], text=True).strip(),
        'sha256': hashlib.sha256(path.read_bytes()).hexdigest(),
        'file': subprocess.check_output(['file', '-b', str(path)], text=True).strip(),
    } for name, path in binaries.items()}
    rows = []
    with tempfile.TemporaryDirectory(prefix='turbotokens-compare-') as scratch:
        root = Path(scratch)
        for size in args.sizes:
            data = (args.data / ('tok-%sB' % size)).resolve()
            home = root / str(size)
            home.mkdir()
            (home / '.claude').symlink_to(data, target_is_directory=True)
            system = {k: os.environ[k] for k in ('PATH', 'SYSTEMROOT', 'WINDIR', 'TMPDIR') if k in os.environ}
            env = dict(system, HOME=str(home), USERPROFILE=str(home),
                       XDG_CACHE_HOME=str(home / '.cache'), XDG_CONFIG_HOME=str(home / '.config'),
                       DO_NOT_TRACK='1', CCUSAGE_TELEMETRY_DISABLED='1', TOKSCALE_TELEMETRY_DISABLED='1',
                       CLAUDE_CONFIG_DIR=str(data),
                       TURBOTOKENS_CACHE='on',
                       TOKSCALE_CONFIG_DIR=str(home / 'tokscale-config'),
                       TZ='UTC', NO_COLOR='1')
            environments = {name: dict(env, TURBOTOKENS_CACHE_DIR=str(home / (name + '-cache')))
                            for name in names}
            commands = {
                name: [str(binaries[name]), 'claude', args.report, '--offline', '--json']
                for name in names if name != 'tokscale'
            }
            if 'tokscale' in names:
                commands['tokscale'] = [str(binaries['tokscale']), 'monthly', '--client',
                                        'claude', '--home', str(home), '--json', '--no-spinner']
                if args.tokscale_offline:
                    commands['tokscale'].append('--offline')
            expected = fixture_counters(data)

            def run(name):
                start = time.perf_counter()
                result = subprocess.run(commands[name], env=environments[name], cwd=home, check=True,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                        timeout=300)
                elapsed = time.perf_counter() - start
                counts = counters(name, result.stdout)
                if counts != expected:
                    raise RuntimeError('%s token categories differ: %r != %r' %
                                       (name, counts, expected))
                return elapsed

            for name in names:
                run(name)
            samples = {name: [] for name in names}
            for repetition in range(args.runs):
                # Rotate the first tool to reduce systematic order effects.
                offset = repetition % len(names)
                order = names[offset:] + names[:offset]
                for name in order:
                    elapsed = run(name)
                    samples[name].append(elapsed)
                    print('%sB / %s / run %s: %.3fs' %
                          (size, name, repetition + 1, elapsed), flush=True)
            rows.append({'recorded_tokens': sum(expected),
                         'bytes': sum(path.stat().st_size for path in data.rglob('*.jsonl')),
                         'files': len(list(data.rglob('*.jsonl'))),
                         'token_categories': dict(zip(('input', 'output', 'cache_creation', 'cache_read'), expected)),
                         'token_parity': True, 'seconds': samples,
                         'median_seconds': {name: statistics.median(times) for name, times in samples.items()}})
    result = {'measured_at': datetime.now(timezone.utc).isoformat(),
              'host': platform.platform(),
              'processor': subprocess.check_output(['sysctl', '-n', 'machdep.cpu.brand_string'], text=True).strip()
              if platform.system() == 'Darwin' else platform.processor(),
              'tools': tools, 'runs': args.runs,
              'report': args.report,
              'method': 'Native JSON reports with separate warm application caches, warm OS reads and rotating tool order. Subprocess wall time includes output. Each trial checks all four token categories against the identical synthetic files. No daemon.',
              'commands': {name: ['<isolated-home>' if arg == str(home) else arg
                                  for arg in command[1:]] for name, command in commands.items()},
              'datasets': rows}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, indent=2) + '\n')


if __name__ == '__main__':
    main()
