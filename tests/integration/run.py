#!/usr/bin/env python3
"""Checks the answers to the queries in this directory on an extract of Liechtenstein.

  tests/integration/run.py EXTRACT.osm.pbf             compare with the recorded answers
  tests/integration/run.py EXTRACT.osm.pbf --record    write the answers of this build to expected/

Three databases are built with the command line program and queried over HTTP:
  queries/               the extract with areas
  queries-history/       the extract with history, after change-1.osc and change-2.osc
  queries-made-up/       made-up.osh, a few elements with all their versions, and what
                         Liechtenstein lacks: the 180th meridian, the poles, missing nodes
generated.py            fixed-seed queries, including XML errors and wide unions
The generated answers are stored as status and SHA-256 per query in expected/generated.txt.
The answers in PBF are recorded as text, one line per element.
"""

import argparse
import difflib
import hashlib
import itertools
import json
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib
from pathlib import Path

import generated

HERE = Path(__file__).resolve().parent
# The version changes with every release.
GENERATOR = re.compile(r"(Overpass API via overpass-rust v\.)[0-9][^\"<\s]*")


def request(url, data=None, method=None, headers={}):
    """Returns the status, the body and the headers of an answer."""
    req = urllib.request.Request(url, data, headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=120) as r:
            body = r.read()
            text = pbf_text(body) if r.headers["Content-Type"] == "application/octet-stream" else body.decode()
            return r.status, text, r.headers
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode(), e.headers


def form(**fields):
    return urllib.parse.urlencode(fields)


def varints(b):
    value = shift = 0
    for byte in b:
        value |= (byte & 127) << shift
        shift += 7
        if byte < 128:
            yield value
            value = shift = 0


def signed(n):
    return n >> 1 ^ -(n & 1)


def deltas(b):
    return list(itertools.accumulate(map(signed, varints(b))))


def fields(b):
    """The field numbers and values of a protobuf message."""
    at = 0

    def varint():
        nonlocal at
        start = at
        while b[at] > 127:
            at += 1
        at += 1
        return next(varints(b[start:at]))

    while at < len(b):
        key, value = varint(), varint()
        if key & 7 == 2:
            value, at = b[at:at + value], at + value
        yield key >> 3, value


def pbf_text(data):
    """An OSM PBF file as text, read without the code of the server."""
    lines, at = [], 0
    while at < len(data):
        size = int.from_bytes(data[at:at + 4], "big")
        head = dict(fields(data[at + 4:at + 4 + size]))
        at += 4 + size
        blob = dict(fields(data[at:at + head[3]]))
        at += head[3]
        raw = zlib.decompress(blob[3])
        assert len(raw) == blob[2]
        if head[1] == b"OSMHeader":
            names = {1: "box west, east, north, south", 4: "needs", 16: "program", 17: "source", 32: "time"}
            for field, value in fields(raw):
                if field == 1:
                    value = [signed(v) / 1e9 for _, v in fields(value)]
                lines.append(f"{names[field]}: {value.decode() if isinstance(value, bytes) else value}")
        else:
            lines += ["block", *block_text(raw)]
    return "\n".join(lines) + "\n"


def block_text(raw):
    (_, table), *groups = fields(raw)
    strings = [s.decode() for _, s in fields(table)]

    def line(kind, id, *rest, tags=(), meta=()):
        texts = [f"{k}={json.dumps(v, ensure_ascii=False)}" for k, v in tags]
        if meta:
            version, seconds, changeset, uid, user = meta
            when = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seconds))
            texts.append(f"(version {version}, {when}, changeset {changeset}, user {uid} {json.dumps(strings[user], ensure_ascii=False)})")
        return " ".join([kind, str(id), *rest, *texts])

    for _, group in groups:
        for kind, element in fields(group):
            f = dict(fields(element))
            if kind == 2:
                info = dict(fields(f.get(5, b"")))
                metas = zip(varints(info[1]), *(deltas(info[n]) for n in (2, 3, 4, 5))) if info else itertools.repeat(())
                keys_vals = varints(f.get(10, b""))
                for id, lat, lon, meta in zip(deltas(f[1]), deltas(f[8]), deltas(f[9]), metas):
                    tags = [(strings[k], strings[next(keys_vals)]) for k in iter(lambda: next(keys_vals, 0), 0)]
                    yield line("node", id, f"{lat / 1e7:.7f}", f"{lon / 1e7:.7f}", tags=tags, meta=meta)
                continue
            tags = [(strings[k], strings[v]) for k, v in zip(varints(f.get(2, b"")), varints(f.get(3, b"")))]
            info = dict(fields(f.get(4, b"")))
            meta = [info.get(n, 0) for n in range(1, 6)] if info else ()
            if kind == 3:
                yield line("way", f[1], *map(str, deltas(f.get(8, b""))), tags=tags, meta=meta)
            else:
                members = zip(f.get(10, b""), deltas(f.get(9, b"")), varints(f.get(8, b"")))
                yield line("relation", f[1], *("nwr"[t] + str(ref) + "@" + json.dumps(strings[role], ensure_ascii=False) for t, ref, role in members), tags=tags, meta=meta)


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


def answer(server, query):
    status, body, _ = request(server.url + "interpreter", form(data=query).encode())
    return f"HTTP {status}\n" + GENERATOR.sub(r"\1x", body)


def check_generated(server, record):
    path = HERE / "expected/generated.txt"
    expected = [] if record else path.read_text().splitlines()
    actual, failed = [], []
    for i, query in enumerate(generated.queries()):
        got = answer(server, query)
        line = got.splitlines()[0] + " " + hashlib.sha256(got.encode()).hexdigest()
        actual.append(line)
        if not record and (i >= len(expected) or expected[i] != line):
            failed.append(f"generated.txt line {i+1}: {query}")
            print(f"{query}\n{got[:500]}")
    if record:
        path.write_text("\n".join(actual) + "\n")
    elif len(expected) > len(actual):
        failed.append("generated.txt has more answers than queries")
    return len(actual), failed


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
        got = answer(server, q.read_bytes().decode())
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


def check_lock(run, db):
    """The commands that change the data do not run next to each other."""
    import fcntl
    failed = []
    with open(f"{db}/update.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        change = HERE / "change-2.osc"
        for cmd in (["import", change], ["update", change], ["replicate", "--once"], ["check-ways", "--repair"]):
            done = run(*cmd)
            if done.returncode == 0 or done.stdout or "another command" not in done.stderr:
                failed.append(f"{cmd[0]} next to another command")
    return failed


def check_running_import(command):
    """Other commands stop at once while an import runs, and do not call it unfinished."""
    failed = []
    change = HERE / "change-2.osc"
    with subprocess.Popen(command("import", "-"), stdin=subprocess.PIPE, stderr=subprocess.DEVNULL) as running:
        def expect(message, *cmd):
            try:
                done = subprocess.run(command(*cmd), capture_output=True, text=True, timeout=10)
            except subprocess.TimeoutExpired:
                failed.append(f"{' '.join(map(str, cmd))} waits for a running import")
                return
            if done.returncode == 0 or message not in done.stderr:
                failed.append(f"{' '.join(map(str, cmd))} next to an import: {done.stderr.strip()}")

        try:
            running.stdin.write(b'<osm version="0.6"><node id="1" version="1" lat="1" lon="1"/>')
            running.stdin.flush()
            for _ in range(100):
                if "import into" in subprocess.run(command("info"), capture_output=True, text=True).stderr:
                    break
                time.sleep(0.1)
            for cmd in (["import", change], ["update", change], ["replicate", "--once"], ["check-ways", "--repair"]):
                expect("another command", *cmd)
            for cmd in (["check-ways"], ["info"], ["query", "-q", "node(1);out;"], ["serve", "--listen", "127.0.0.1:0"]):
                expect("is running", *cmd)
        finally:
            running.kill()
            running.wait()
        expect("did not finish", "info")
        expect("did not finish", "update", change)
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
        run("history", "import", "--attic", args.extract)
        run("history", "update", HERE / "change-1.osc", "--timestamp", "2026-02-02T00:00:00Z")
        run("history", "update", HERE / "change-2.osc", "--timestamp", "2026-03-02T00:00:00Z")
        run("made-up", "import", HERE / "made-up.osh", "--timestamp", "2024-01-01T00:00:00Z")
        failed += check_lock(lambda *cmd: subprocess.run([args.bin, "--db", f"{tmp}/current", *map(str, cmd)], capture_output=True, text=True), f"{tmp}/current")
        failed += check_running_import(lambda *cmd: [args.bin, "--db", f"{tmp}/unfinished", *map(str, cmd)])
        for db, queries in (("current", "queries"), ("history", "queries-history"), ("made-up", "queries-made-up")):
            with Server(args.bin, f"{tmp}/{db}", args.port) as server:
                n, bad = check_queries(server, queries, args.record)
                count += n
                failed += bad
                if db == "current":
                    failed += check_server(server)
                    n, bad = check_generated(server, args.record)
                    count += n
                    failed += bad
    if failed:
        print(f"\n{len(failed)} failed:", *failed, sep="\n  ")
        sys.exit(1)
    print(f"{count} answers " + ("recorded" if args.record else "as recorded"))


if __name__ == "__main__":
    main()
