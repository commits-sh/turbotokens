"""The Homebrew tap and npm installer share the native release archives."""
import json
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]


class HomebrewReleaseTests(unittest.TestCase):
    def test_tap_and_npm_pin_the_same_release(self):
        formula = (ROOT / "Formula/turbotokens.rb").read_text()
        package = json.loads((ROOT / "npm/package.json").read_text())
        pins = json.loads((ROOT / "npm/checksums.json").read_text())
        self.assertEqual(re.findall(r'^  version "([^"]+)"$', formula, re.M), [package["version"]])
        declared = re.findall(
            r'url "https://github\.com/commits-sh/turbotokens/releases/download/v#\{version\}/([^"]+)"'
            r'\s+sha256 "([a-f0-9]{64})"', formula)
        archives = {name: sha for name, sha in pins.items() if name.endswith(".tar.gz")}
        self.assertEqual(len(archives), 4)
        self.assertCountEqual(declared, archives.items())
