"""Format Criterion mean latencies and their relative changes for GitHub Actions."""

import json
import sys
from pathlib import Path


def mean(directory):
    return json.loads((directory / "estimates.json").read_text())["mean"]["point_estimate"]


results = sorted(Path(sys.argv[1]).rglob("new/benchmark.json"))
if not results:
    sys.exit("No Criterion benchmark results found")

print("## Benchmarks")
print("Mean time per operation on the same runner. Negative changes are faster.")
print()
print("| Benchmark | Before | Now | Change |")
print("| --- | ---: | ---: | ---: |")
for result in results:
    name = json.loads(result.read_text())["full_id"]
    directory = result.parent.parent
    before = mean(directory / "before")
    now = mean(directory / "new")
    print(f"| `{name}` | {before:,.1f} ns | {now:,.1f} ns | {now / before - 1:+.1%} |")
