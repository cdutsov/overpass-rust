#!/usr/bin/env python3
"""Checks the answers to the queries in this directory on an extract of Liechtenstein.

  tests/integration/run.py EXTRACT.osm.pbf             compare with the recorded answers
  tests/integration/run.py EXTRACT.osm.pbf --record    write the answers of this build to expected/

Three databases are built with the command line program and queried over HTTP:
  queries/               the extract with areas
  queries-history/       the extract with history, after change-1.osc and change-2.osc
  queries-made-up/       made-up.osh, a few elements with all their versions, and what
                         Liechtenstein lacks: the 180th meridian, the poles, missing nodes
"""

import argparse
import difflib
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
# The version changes with every release.
GENERATOR = re.compile(r"(Overpass API via overpass-rust v\.)[0-9][^\"<\s]*")


def request(url, data=None, method=None, headers={}):
    """Returns the status, the body and the headers of an answer."""
    req = urllib.request.Request(url, data, headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=120) as r:
            return r.status, r.read().decode(), r.headers
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode(), e.headers


def form(**fields):
    return urllib.parse.urlencode(fields)


class Server:
    def __init__(self, binary, db, port):
        self.url = f"http://127.0.0.1:{port}/api/"
        self.process = subprocess.Popen([binary, "--db", db, "serve", "--listen", f"127.0.0.1:{port}"])

    def __enter__(self):
        for _ in range(100):
            if self.process.poll() is not None:
                sys.exit("the server stopped")
            try:
                request(self.url + "timestamp")
                return self
            except OSError:
                time.sleep(0.1)
        self.process.kill()
        sys.exit("the server does not answer")

    def __exit__(self, *_):
        self.process.terminate()
        self.process.wait()


def check_queries(server, name, record):
    """Returns the number of queries and the names of those with another answer."""
    expected = HERE / "expected" / name
    queries = sorted((HERE / name).glob("*.ql"))
    if record:
        expected.mkdir(parents=True, exist_ok=True)
        for old in expected.glob("*.out"):
            old.unlink()
        failed = []
    else:
        left = {f.stem for f in expected.glob("*.out")} - {q.stem for q in queries}
        failed = [f"{name}/{stem}: an answer without a query" for stem in sorted(left)]
    for q in queries:
        status, body, _ = request(server.url + "interpreter", form(data=q.read_bytes().decode()).encode())
        got = f"HTTP {status}\n" + GENERATOR.sub(r"\1x", body)
        file = expected / (q.stem + ".out")
        if record:
            file.write_bytes(got.encode())
            continue
        want = file.read_bytes().decode() if file.exists() else ""
        if got != want:
            failed.append(f"{name}/{q.stem}")
            diff = list(difflib.unified_diff(want.splitlines(), got.splitlines(), "expected", "got", lineterm="", n=1))
            print(f"--- {name}/{q.stem}\n" + "\n".join(diff[:40]))
            if len(diff) > 40:
                print(f"... {len(diff) - 40} more lines")
    return len(queries), failed


def check_server(server):
    """The parts of the HTTP server that the queries do not use."""
    failed = []

    def check(what, ok):
        if not ok:
            failed.append("server: " + what)

    url = server.url + "interpreter"
    query = "[out:json];node(1107468612);out;"
    posted = request(url, form(data=query).encode())
    check("content type", posted[2]["Content-Type"] == "application/json")
    check("GET", request(url + "?" + form(data=query))[:2] == posted[:2])
    check("query as the request body", request(url, query.encode())[:2] == posted[:2])
    check("HEAD", request(url + "?" + form(data=query), method="HEAD")[:2] == (200, ""))
    check("HEAD of a wrong query", request(url + "?" + form(data="node(1"), method="HEAD")[:2] == (200, ""))

    origin = {"Origin": "https://example.org", "Access-Control-Request-Headers": "x-test"}
    status, _, headers = request(url, method="OPTIONS", headers=origin)
    check("OPTIONS", status == 200 and "POST" in headers["Access-Control-Allow-Methods"])
    check("access from other sites", headers["Access-Control-Allow-Origin"] == "*" and headers["Access-Control-Allow-Headers"] == "x-test")

    # bbox is west, south, east, north, as OpenLayers sends it
    boxed = request(url + "?" + form(data="[out:json];node[amenity=pharmacy](bbox);out ids;", bbox="9.51,47.13,9.53,47.15"))
    check("bbox parameter", '"id": 1107468612' in boxed[1] and '"id": 995356599' not in boxed[1])
    jsonp = request(url + "?" + form(data=query, jsonp="show"))
    check("jsonp parameter", jsonp[1].startswith("show(") and '"id": 1107468612' in jsonp[1])
    check("jsonp parameter with other characters", request(url + "?" + form(data=query, jsonp="a(b"))[0] == 400)

    check("timestamp", request(server.url + "timestamp")[:2] == (200, "2026-01-01T21:21:30Z\n"))
    status, body, _ = request(server.url + "status")
    check("status", status == 200 and "slots available now" in body)
    check("unknown path", request(server.url + "nosuch")[0] == 404)
    return failed


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("extract", help="liechtenstein-260101.osm.pbf from Geofabrik")
    ap.add_argument("--bin", default=str(HERE.parents[1] / "target/release/overpass"))
    ap.add_argument("--port", type=int, default=18080)
    ap.add_argument("--record", action="store_true", help="write the answers instead of comparing them")
    args = ap.parse_args()

    count, failed = 0, []
    with tempfile.TemporaryDirectory(prefix="overpass-extract-") as tmp:
        def run(db, *cmd):
            subprocess.run([args.bin, "--db", f"{tmp}/{db}", *map(str, cmd)], check=True)

        run("current", "import", args.extract)
        run("current", "make-areas", "--quiet")
        run("history", "import", "--attic", args.extract)
        run("history", "update", HERE / "change-1.osc", "--timestamp", "2026-02-02T00:00:00Z")
        run("history", "update", HERE / "change-2.osc", "--timestamp", "2026-03-02T00:00:00Z")
        run("history", "make-areas", "--quiet")
        run("made-up", "import", HERE / "made-up.osh", "--timestamp", "2024-01-01T00:00:00Z")
        run("made-up", "make-areas", "--quiet")
        for db, queries in (("current", "queries"), ("history", "queries-history"), ("made-up", "queries-made-up")):
            with Server(args.bin, f"{tmp}/{db}", args.port) as server:
                n, bad = check_queries(server, queries, args.record)
                count += n
                failed += bad
                if db == "current":
                    failed += check_server(server)
    if failed:
        print(f"\n{len(failed)} failed:", *failed, sep="\n  ")
        sys.exit(1)
    print(f"{count} answers " + ("recorded" if args.record else "as recorded"))


if __name__ == "__main__":
    main()
