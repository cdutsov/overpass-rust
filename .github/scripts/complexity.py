"""Limit cyclomatic complexity in src/, excluding tests as in the coverage report."""

import subprocess
import sys
from collections import defaultdict
from pathlib import Path

import lizard
from coverage import test_lines

LIMIT = 10


def functions(path, source):
    tests = test_lines(source)
    for fn in lizard.analyze_file.analyze_source_code(path, source).function_list:
        if fn.start_line not in tests:
            # rustfmt ends a parameter list over several lines with a comma.
            yield fn.cyclomatic_complexity, path, fn.long_name.rstrip(" ,"), fn.start_line


def git(*args):
    return subprocess.check_output(["git", *args], text=True)


def check(base):
    # Different impls can have the same signature. Use each old score at most once.
    ceilings = defaultdict(list)
    for path in git("ls-tree", "-r", "--name-only", base, "src").splitlines():
        if path.endswith(".rs"):
            for score, _, signature, _ in functions(path, git("show", f"{base}:{path}")):
                if score > LIMIT:
                    ceilings[path, signature].append(score)
    for scores in ceilings.values():
        scores.sort()

    current = sorted((row for p in Path("src").rglob("*.rs")
                      for row in functions(str(p), p.read_text())), reverse=True)
    if not current:
        sys.exit("Lizard found zero functions in src/")
    above = sum(score > LIMIT for score, *_ in current)
    print(f"Cyclomatic complexity above {LIMIT}: {above} of {len(current)} functions")
    failed = False
    for i, (score, path, signature, line) in enumerate(current):
        scores = ceilings[path, signature]
        limit = scores.pop() if scores else LIMIT
        if i < 10 or score > limit:
            print(f"{path}:{line} {signature.split()[0]} scores {score} (limit {limit})")
        if score > limit:
            failed = True
    return failed


if __name__ == "__main__":
    sys.exit(check(sys.argv[1]))
