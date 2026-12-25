#!/usr/bin/env python3
"""Shows how much of the code in src/ the tests run, as Markdown. The code of the tests does not count.

    .github/scripts/coverage.py LCOV                   lines per file
    .github/scripts/coverage.py LCOV --file src/geo.rs the lines of one file that no test runs
    .github/scripts/coverage.py LCOV --base REV        also the lines changed since REV that no test runs
    .github/scripts/coverage.py LCOV --floor 95        fails when fewer than 95 % of the lines are run

LCOV is a report of cargo-llvm-cov, see "Coverage" in AGENTS.md.
"""

import argparse
import re
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FN = re.compile(r"\s*(?:pub(?:\([a-z]+\))? )?(?:const |unsafe )*fn (\w+)")


def test_lines(source):
    """The numbers of the lines under #[cfg(test)]."""
    out, lines, i = set(), source.splitlines(), 0
    while i < len(lines):
        m = re.match(r"(\s*)#\[cfg\(test\)\]", lines[i])
        end = i
        if m:
            end += 1
            while lines[end].strip().startswith("#["):
                end += 1
            if not re.search(r"[;,}]\s*$", lines[end]):
                while lines[end].rstrip() not in (m[1] + "}", m[1] + "};", m[1] + "},"):
                    end += 1
            out.update(range(i + 1, end + 2))
        i = end + 1
    return out


def read(lcov):
    """How often each line ran, per file in src/."""
    files, lines = defaultdict(dict), None
    for row in lcov.read_text().splitlines():
        if row.startswith("SF:"):
            path = Path(row[3:])
            path = path.relative_to(ROOT) if path.is_absolute() else path
            lines = files[str(path)] if path.parts[0] == "src" else {}
        elif row.startswith("DA:"):
            line, count = map(int, row[3:].split(",")[:2])
            lines[line] = max(lines.get(line, 0), count)
    for path, lines in files.items():
        for line in test_lines((ROOT / path).read_text()) & lines.keys():
            del lines[line]
    return files


def changed(base):
    """The lines that are new or different since a revision, per file."""
    out, path = defaultdict(set), None
    diff = subprocess.run(["git", "diff", "-U0", "--no-ext-diff", base, "--", "src"], cwd=ROOT, check=True, capture_output=True, text=True).stdout
    for row in diff.splitlines():
        if row.startswith("+++ "):
            path = row[6:]
        elif m := re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", row):
            out[path].update(range(int(m[1]), int(m[1]) + int(m[2] or 1)))
    return out


def ranges(missed, counted):
    """Runs of lines without a line in between that a test runs."""
    out = []
    for line in sorted(missed):
        if out and not any(n in counted and n not in missed for n in range(out[-1][1], line)):
            out[-1][1] = line
        else:
            out.append([line, line])
    return out


def show(path, missed, counted):
    source = (ROOT / path).read_text().splitlines()
    for a, b in ranges(missed, counted):
        name = next((m[1] for n in range(a, 0, -1) if (m := FN.match(source[n - 1]))), "")
        print(f"\n`{path}:{a}`" + (f" in `{name}`" if name else "") + "\n\n```rust")
        print("\n".join(source[a - 1 : b]) + "\n```")


def main():
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("lcov", type=Path)
    args.add_argument("--file")
    args.add_argument("--base")
    args.add_argument("--floor", type=float, default=0)
    args = args.parse_args()
    assert test_lines("a\n#[cfg(test)]\nuse b;\nc\n    #[cfg(test)]\n    #[d]\n    mod e {\n        f\n    }\ng") == {2, 3, 5, 6, 7, 8, 9}

    files = read(args.lcov)
    missed = {path: {n for n, count in lines.items() if not count} for path, lines in files.items()}
    if args.file:
        show(args.file, missed[args.file], files[args.file])
        return
    total, gaps = sum(map(len, files.values())), sum(map(len, missed.values()))
    share = 100 * (total - gaps) / total
    print(f"## Coverage: {share:.2f} % of the lines\n\nThe tests run {total - gaps} of {total} lines.")
    if args.base:
        new = {path: lines & files[path].keys() for path, lines in changed(args.base).items() if path in files}
        count, open_ = sum(map(len, new.values())), sum(len(lines & missed[path]) for path, lines in new.items())
        if count:
            print(f"\n### Changed lines\n\nThe tests run {count - open_} of {count} changed lines." + (" Not run:" if open_ else ""))
        for path, lines in new.items():
            show(path, lines & missed[path], files[path])
    print("\n### Files\n\n| File | Lines | Not run | Share |\n|---|---:|---:|---:|")
    for path, lines in sorted(files.items(), key=lambda f: -len(missed[f[0]])):
        if lines:
            print(f"| `{path}` | {len(lines)} | {len(missed[path])} | {100 - 100 * len(missed[path]) / len(lines):.1f} % |")
    if share < args.floor:
        sys.exit(f"The tests run {share:.2f} % of the lines, below the floor of {args.floor} %. Add tests for the changed lines in the list above.")


if __name__ == "__main__":
    main()
