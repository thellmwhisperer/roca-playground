"""Compare the frozen Go test inventory with tests registered in Rust test binaries."""
from collections import Counter
import csv
import hashlib
from pathlib import Path
import subprocess
import sys

PIN = "f49609bed55ef478229329c71f3fcbd790fdad98c8b195ac4033ea2826f4746e"
NA_CAP = 5


def registered(*args):
    listing = subprocess.check_output(
        ["cargo", "test", "--offline", "--locked", "--", "--list", *args],
        text=True,
    )
    return Counter(
        line[:-6].split("::")[-1]
        for line in listing.splitlines()
        if line.endswith(": test")
    )


def main():
    with Path("tests/port/inventory.tsv").open(encoding="utf-8") as stream:
        rows = list(csv.DictReader(stream, delimiter="\t", quoting=csv.QUOTE_NONE))
    source = "".join(f"{r['go_source']}\t{r['name']}\n" for r in rows)
    if hashlib.sha256(source.encode()).hexdigest() != PIN:
        sys.exit("The source list must match all 199 declarations at b732ef5.")
    tests = registered()
    ignored = registered("--ignored")
    errors = []
    counts = Counter()
    for row in rows:
        name, target = row["name"], row["cargo_target"]
        if target.startswith("N/A ") and target[4:].strip():
            counts["external or retired"] += 1
            if tests[name]:
                errors.append(f"{name} is registered but still marked N/A")
            continue
        if target != "cargo":
            errors.append(f"{name} requires cargo, got {target!r}")
        if tests[name] != 1 or ignored[name] != 0:
            errors.append(
                f"{name} registered {tests[name]} times, ignored {ignored[name]} times"
            )
        counts[target] += 1
    if counts["external or retired"] > NA_CAP:
        errors.append("The number of exceptions increased")
    if errors:
        sys.exit("\n".join(errors))
    print("Go test inventory", len(rows), dict(counts))


if __name__ == "__main__":
    main()
