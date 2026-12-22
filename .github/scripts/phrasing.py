#!/usr/bin/env python3
"""Finds phrases that this repository avoids: worn AI words, and "has no height" for "does not have a height".

    .github/scripts/phrasing.py             all Markdown files and Rust sources in git
    .github/scripts/phrasing.py FILE...     these files

In Rust sources it reads the comments and the strings.
"""

import re
import subprocess
import sys

VERB_NO = re.compile(
    r"\b(needs?|needed|requires?|takes?|took|sets?|sends?|sent|stores?|keeps?|kept|costs?|makes?|made|gets?|got|uses?"
    r"|used|shows?|includes?|wants?|loads?|opens?|carr(?:y|ies)|writes?|holds?|gives?|contains?|finds?|found|asks? for"
    r"|offers?|has|have|had|having|reads?|returns?|adds?|leaves?|puts?|accepts?|allows?|expects?|pays?|sees?|knows?"
    r"|counts?|logs?|calls?|runs?|ran|starts?|serves?|served|draws?)\s+no\s+(\S+)", re.I)
VERB_NO_OK = {"longer", "difference", "harm"}
WORDS = re.compile(
    r"\b(load-bearing|footguns?|seamless(?:ly)?|robust(?:ly|ness)?|leverag(?:e|es|ed|ing)|crucial(?:ly)?"
    r"|showcas(?:e|es|ed|ing)|delv(?:e|es|ed|ing)|unlock(?:s|ed|ing)?|honestly|genuinely|here is how|here's how"
    r"|this guide shows|not just|in seconds|by design|keeps working)\b", re.I)
# A unit in a comment ("the timeout in seconds"), a promise elsewhere.
IN_SECONDS = re.compile(r"\bin seconds\b", re.I)
# The comments (consecutive // lines as one) and strings of a Rust source; character literals only to skip them.
RUST = re.compile(
    r"""(?P<comment>//[^\n]*(?:\n[ \t]*//[^\n]*)*|/\*.*?\*/)"""
    r"""|\bb?r(?P<h>\#*)"(?P<raw>.*?)"(?P=h)|"(?P<str>(?:\\.|[^"\\])*)"|'(?:\\[^\n]+?|[^\\\n])'""", re.S)

CASES = {
    "The free plan needs no credit card.": 1,
    "It sends no referer and sets no cookies.": 2,
    "The page sets no\ncookies": 1,
    "It does not need a credit card.": 0,
    "It no longer works; it makes no difference": 0,
    "A seamless, robust setup.": 2,
    "mu.lock() is not the issue": 0,
}


def problems(text):
    """The (offset, phrase) pairs to avoid in text."""
    found = [(m.start(), m[0]) for m in WORDS.finditer(text)]
    for m in VERB_NO.finditer(text):
        if re.sub(r"\W", "", m[2].lower()) not in VERB_NO_OK:
            found.append((m.start(), m[0]))
    return sorted(found)


def check(name):
    """The (line, phrase) pairs to avoid in a file."""
    with open(name, encoding="utf-8") as f:
        text = f.read()
    parts = [(0, text)]
    if name.endswith(".rs"):
        parts = []
        for m in RUST.finditer(text):
            if m["comment"]:
                # the // of the next line is not part of the sentence
                blank = re.sub(r"\n[ \t]*//[/!]?", lambda s: "\n" + " " * (len(s[0]) - 1), m["comment"])
                parts.append((m.start(), IN_SECONDS.sub("", blank)))
            else:
                parts.append((m.start(), m["raw"] or m["str"] or ""))
    return [(1 + text.count("\n", 0, start) + part.count("\n", 0, at), phrase)
            for start, part in parts for at, phrase in problems(part)]


def main():
    for text, want in CASES.items():
        assert len(problems(text)) == want, (text, problems(text))
    names = sys.argv[1:] or subprocess.run(
        ["git", "ls-files", "-z", "*.md", "*.rs"], check=True, capture_output=True, text=True).stdout.split("\0")[:-1]
    count = 0
    for name in names:
        for line, phrase in check(name):
            print(f"{name}:{line}: {' '.join(phrase.split())!r}")
            count += 1
    if count:
        sys.exit(f"{count} phrases to reword, see Wording in AGENTS.md")
    print(f"{len(names)} files checked")


main()
