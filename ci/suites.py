#!/usr/bin/env python3
"""Print the smoke suites that one of several CI jobs should run.

Every suite belongs to exactly one shard, whatever the number of shards."""
import argparse
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from check_suites import HEADLESS, NATIVE_CHECKS

# Approximate seconds on a CI runner. They only balance shards.
SECONDS = dict(
    headless={"compression": 38, "progress": 36, "graphics": 19, "clipboard-read": 16, "clipboard": 14,
              "daemon-resource": 12, "frontend-input": 8, "hyperlinks": 6, "serve": 5, "git": 5, "scrollback": 4},
    native={"remotes-ui": 240, "local-execution": 95, "terminal-input": 90, "remote-window": 68,
            "clipboard-read-ui": 54, "multi-window": 24, "progress-ui": 26, "terminal-feedback": 23,
            "renderer": 16, "desktop": 35, "program-status-ui": 15},
)
DEFAULT_SECONDS = dict(headless=2, native=10)

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("kind", choices=("headless", "native"))
parser.add_argument("shard", nargs="?", default="1/1", help="Shard number and count, such as 2/3")
args = parser.parse_args()
number, count = map(int, args.shard.split("/"))
if not 1 <= number <= count:
    parser.error("The shard number must be between 1 and the shard count.")

suites = HEADLESS if args.kind == "headless" else NATIVE_CHECKS
# Give each suite, longest first, to the shard with the least work.
seconds = {name: SECONDS[args.kind].get(name, DEFAULT_SECONDS[args.kind]) for name in suites}
shards = [[] for _ in range(count)]
for name in sorted(seconds, key=lambda name: (-seconds[name], name)):
    min(shards, key=lambda shard: sum(seconds[name] for name in shard)).append(name)
print(*shards[number - 1])
