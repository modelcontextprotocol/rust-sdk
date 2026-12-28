"""Format Criterion mean latencies and their relative changes for GitHub Actions."""

import json
import sys
from pathlib import Path


def mean(directory):
    return json.loads((directory / "estimates.json").read_text())["mean"]["point_estimate"]


def status(change):
    if change <= -10:
        return "🟢 ↓"
    if change >= 10:
        return "🔴 ↑"
    return "⚪"


results = sorted(Path(sys.argv[1]).rglob("new/benchmark.json"))
if not results:
    sys.exit("No Criterion benchmark results found")

print("## Benchmarks")
print("Mean time per operation on the same runner. Negative changes are faster.")
print()
print("| Benchmark | Before | Now | Change | Status |")
print("| --- | ---: | ---: | ---: | :---: |")
for result in results:
    name = json.loads(result.read_text())["full_id"]
    directory = result.parent.parent
    before = mean(directory / "before")
    now = mean(directory / "new")
    # Use the displayed percentage so the status agrees with the table at each cutoff.
    change = round((now - before) / before * 100, 1)
    print(f"| `{name}` | {before:,.1f} ns | {now:,.1f} ns | {change:+.1f}% | {status(change)} |")

print()
print("🟢 ↓ At least 10% faster · ⚪ Less than 10% change · 🔴 ↑ At least 10% slower")
