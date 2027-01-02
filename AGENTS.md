# AGENTS.md

Instructions for coding agents working on overpass-rust, a Rust reimplementation of the Overpass API.
`README.md` covers what it does and how to run it.

## Build and test

```sh
cargo build --release --locked
cargo test --release --locked                       # "unit tests" in CI, with Rust 1.99.1
cargo test --release --locked -- --ignored          # "random diffs" in CI: the randomized and slow tests
cargo fmt --check                                   # "lint" in CI, with the next command
cargo clippy --locked --all-targets -- -D warnings
.github/scripts/phrasing.py                         # "AI phrasing" in CI
cargo test --release --locked --lib <name>          # one test
cargo test --release --locked --lib <name> -- --ignored   # a randomized or slow test
```

- Test with `--release`. Some queries carry short timeouts that a debug build can exceed.
- Run `cargo fmt` before you commit. CI rejects code that is not formatted with the rustfmt of Rust 1.99.1.
- `Cargo.toml` gives the oldest supported Rust version (`rust-version`) and the clippy lints that are off.

To try a change by hand, use the extract in the repository:

```sh
B=target/release/overpass
$B --db data/monaco import compat/data/monaco.osm.gz
$B --db data/monaco query -q '[out:json];node[amenity=cafe](43.7,7.4,43.8,7.5);out;'
$B --db data/monaco serve --listen 127.0.0.1:8080
```

`data/` is in `.gitignore`. Do not send test traffic to public Overpass servers.

## Layout

| Path | Contents |
|---|---|
| `src/bin/overpass.rs` | command line |
| `src/ql/` | Overpass QL lexer and parser, XML query language |
| `src/exec/` | query engine: planner (`query.rs`), reading elements (`fetch.rs`), filters, recursion, areas, evaluators, history |
| `src/store/` | LMDB tables (`mod.rs`) and chunk encoding (`codec.rs`) |
| `src/bulk.rs`, `src/bulk_history.rs`, `src/sorter.rs` | bulk import |
| `src/update/`, `src/replicate.rs` | file readers, applying diffs, building areas, replication |
| `src/output/` | XML, JSON, CSV and PBF |
| `src/server.rs`, `src/spool.rs` | HTTP server, answers waiting for slow clients |
| `src/geo.rs`, `src/model.rs` | coordinates and cells, element types |
| `docs/spec/` | behaviour of Overpass API 0.7.62, extracted from its source |
| `tests/` | integration tests: updates and replication, limits, slow clients, PBF answers, box edges, random diffs |
| `examples/` | tools: `dbdump` (compare two databases), `loadgen` (HTTP load), `pbf2osm` (PBF to OSM XML), `migrate` (convert a database of version 0.4, to delete later) |

## Compatibility

- Queries and clients written for Overpass API 0.7.62 must keep working, with the same elements, number
  formatting, error messages and order by id. The order by place (`out qt`, `foreach`, `convert`) is our own.
  Read the matching file in `docs/spec/` before changing query behaviour or output, and update it when it is
  wrong or incomplete.
- Code that looks odd may reproduce a detail of Overpass API. Check the spec and the comments before you
  simplify it. A detail that queries and clients do not depend on can go.
- Some differences are on purpose, for example current geometry for ways whose nodes changed (`README.md`,
  "Compatibility"). Name any new difference in the pull request.
- Keep the OpenStreetMap copyright and ODbL notice in the answers.

## Rules for the code

- Parallel work inside a query goes through `par_run`, `par_map` or `par_parts` in `src/exec/mod.rs`, never
  through rayon directly. They let a light query run beside a heavy one. Index reads that wait for the disk go
  through `Snapshot::with_siblings`.
- Long loops in the query engine call `Engine::check`, so that a timeout or a disconnected client stops the
  query. Code that collects much data also calls `Engine::check_memory`.
- A change to the stored encoding makes existing databases unreadable, and importing the planet again takes
  long. Avoid it where you can. Otherwise change the format version in `src/store/mod.rs` and say so in the
  pull request.
- `src/geo.rs`, `src/exec/query.rs`, `src/exec/areageom.rs` and `src/exec/eval/geomfn.rs` contain code translated
  from Overpass API. Keep their licence headers. List any further translated code in `NOTICE`.
- Keep changes small and simple. Add a dependency only when it is needed, and commit `Cargo.lock` with it.

## Tests

- Every fix and feature needs a test that fails without the change. Unit tests are in the source files,
  tests that need a database or a server in `tests/`.
- For a faster path, also test that it gives the same answers as the path it replaces.
- `tests/integration/` holds queries and their recorded answers: on an extract of Liechtenstein, on the same
  extract with history after two small diffs, and on a few made-up elements (180th meridian, poles, missing
  nodes, deleted versions). CI compares them in the job "integration tests":

  ```sh
  mkdir -p data
  curl -fL -o data/liechtenstein-260101.osm.pbf https://download.geofabrik.de/europe/liechtenstein/liechtenstein-260101.osm.pbf
  tests/integration/run.py data/liechtenstein-260101.osm.pbf            # compare
  tests/integration/run.py data/liechtenstein-260101.osm.pbf --record   # write the answers of your build
  ```

  Add a query for a new feature, one behaviour per file. Record again only when an answer changes on purpose,
  read the difference in `expected/` and explain it in the pull request.
- Mark randomized or slow tests `#[ignore]` and limit their time and input size. The job "random diffs" runs them.
- Write your own test queries and data. Do not copy queries from server logs: they can hold private details.

### Complexity

CI runs Lizard 1.26.2 on Rust functions in `src/`, excluding tests. Use 10 as a guide. Split a function
when the parts are easier to understand and maintain on their own. Keep related decisions together
when splitting them would make the logic harder to follow.

CI warns when a new function exceeds 10 or an existing function above 10 gets more complex. These
warnings do not block merges. Moving a function to another file or changing its signature makes it
count as new. To check a branch locally, install `lizard==1.26.2` and run
`python3 .github/scripts/complexity.py "$(git merge-base HEAD origin/main)"`.

### Coverage

The job "coverage" runs the tests in a build that counts the lines they reach. Its summary shows the share of
each file and the changed lines that no test runs. The job fails when the total falls below the floor in
`.github/workflows/ci.yml`. Raise the floor when the total has grown, and lower it only with a reason in the pull
request. To see the gaps on your machine, with [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov):

```sh
rustup component add llvm-tools
source <(cargo llvm-cov show-env --sh)     # in a shell of its own: later builds there count lines too
# two to three times slower than usual, so a time limit in a test can fail
REVIEW_SECS=5 cargo test --release --locked --no-fail-fast -- --include-ignored
tests/integration/run.py data/liechtenstein-260101.osm.pbf
cargo llvm-cov report --release --lcov --output-path target/coverage.lcov
.github/scripts/coverage.py target/coverage.lcov --base origin/main
.github/scripts/coverage.py target/coverage.lcov --file src/geo.rs
```

A line that a test runs can still be wrong: check the result in the test.

## Measuring speed

- Compare release builds of the base and the branch on the same database. Warm both up, alternate them for at
  least 3 rounds and compare medians. Repeat with 7 to 9 rounds for anything that looks slower.
- Compare the answers too. They must be the same apart from the generator and timestamps.
- Report wall time and CPU time. A server runs many queries at once, so spreading the same work over more
  threads is not a gain by itself.
- Give the data, the hardware and the queries with every figure.

## Changelog, commits and pull requests

- Describe changes that users notice under `## Unreleased` in `CHANGELOG.md`. Say what changed, in one or two
  short sentences, without reasons or how it works. The version number changes at release.
- The commit subject says what changed. One topic per commit and per pull request.
- Do not put Claude, Codex or any other agent name in a commit message. This includes `Co-Authored-By` and
  "Generated with" lines.
- The pull request says what changed, why, and how you tested it. Report failed or skipped tests.
- Write plainly and briefly in docs, comments and messages.
- Wording: CI rejects worn AI words and a verb followed by "no" and a noun: write "does not have a height".
  "There is no", "no longer" and "makes no difference" are fine. The lists are in `.github/scripts/phrasing.py`.
- Never commit keys, passwords, server names or personal data.
