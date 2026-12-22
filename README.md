<p align="center">
  <a href="https://overpass.ch"><img src="logo.png" alt="overpass.ch" width="209"></a>
</p>

# overpass-rust

overpass-rust is a reimplementation of the [Overpass API](https://wiki.openstreetmap.org/wiki/Overpass_API)
in Rust. It answers queries on current OpenStreetMap data and gives the same answers as Overpass API
0.7.62, so Overpass Turbo, QGIS, OSMnx, overpy and other clients work with it without changes. It
serves the planet queries of [overpass.ch](https://overpass.ch).

On the same hardware and full-planet data, the median response time was **5 ms with overpass-rust**
and **650 ms with Overpass API 0.7.62.11**. See the [benchmark and method](#speed-on-the-planet).

overpass-rust supports Overpass QL, including areas and evaluators. Import a full-history
file with `overpass import --history` to run `[date:]`, `[diff:]` and `[adiff:]`.
`[out:pbf]` returns an OSM PBF file.
XML input supports the date and diff settings. Use Overpass QL for timeline, retro, compare
and changed. The `out:popup`, `out:custom` and `local` features are unavailable.

## Speed on the planet

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/response-times-dark.png">
  <img src="docs/figures/response-times.png" width="792" alt="Response times on a logarithmic scale. Median, p95 and p99 were 5 ms, 134 ms and 388 ms for overpass-rust, and 650 ms, 7.07 s and 20.34 s for Overpass API.">
</picture>

Under one second, overpass-rust finished **99.7%** of matching responses and Overpass API
finished **76.6%**.

### How we measured

The comparison ran from 28 November to 4 December 2026 on an AMD Ryzen 9 3900 with 128 GB of RAM
and NVMe disks. It covered overpass-rust 0.3.3 and 0.3.4 against Overpass API 0.7.62.11, with
full-planet data on both engines. overpass-rust answered each query first, then Overpass API ran the
same query. We measured the elapsed time from request start through the last byte of the response.
The Overpass API timing includes reading and hashing the replayed response. The comparison includes
successful responses that matched after normalizing generator and timestamp fields.

- **130×, ratio of the two median response times.** Divide 650 ms by 5 ms.
- **81×, median of the individual speedups.** For each query, divide its Overpass API response time
  by its overpass-rust response time. For example, 600 ms with Overpass API and 10 ms with
  overpass-rust gives 60× for that query. The middle of those ratios was 81×. Times recorded as
  0 ms counted as 1 ms for this calculation.
- **48.3×, ratio of summed response times.** Add up the individual response times for each engine,
  including requests that overlapped. The sums were 92 h 34 min for Overpass API and 1 h 55 min
  for overpass-rust.

### Benchmarks on smaller datasets

overpass-rust was also compared with Overpass API on smaller data. Each test used different
queries, so the rows can be compared only roughly.

| Data | Measure | overpass-rust faster by |
|---|---|---|
| synthetic, 640k nodes, one process per query | 17 queries, total | 2.5× |
| Luxembourg, 4.9 million elements | typical queries | 1.8× to 17× |
| Germany, 515 million elements, both in RAM | 212 queries, total (geometric mean) | 3.7× (12×) |

On small data, most of the time goes into starting a process and parsing the query, in both
programs. On large data, most of the time goes into reading indexes and data. On the planet, the
Overpass API database for current data is more than three times the size of the RAM, so many queries
on Overpass API wait for the disk.

The Germany test used the Geofabrik extract of 1 November 2026 with metadata. It ran on a Xeon
E3-1275 v5 with 8 threads, 64 GB of RAM and NVMe disks, with overpass-rust 0.1.0 and Overpass API from the Docker image `wiktorn/overpass-api:v0.7.62.11`. Both were queried
over HTTP.

| | Overpass API | overpass-rust |
|---|---|---|
| import with metadata | 90 min | 17.5 min |
| database | 28 GB | 9.8 GB |
| 60 minutely planet diffs | 97 s | 7.9 s |
| 212 hand-written queries, warm, sum of medians | 393 s | 106 s |
| 500 generated multi-statement queries (`foreach`, `for`, `make`, `if`) | 775 s | 49 s |
| throughput, 8 clients, queries under 2 s | 13.7 q/s | 56.5 q/s |

## Why it is faster

Overpass API starts a new process for each request, and that process registers with the dispatcher
(the background process of Overpass API that coordinates queries and database updates) before it
reads any data. In the planet test, the quickest answers of Overpass API took about 30 ms.
overpass-rust answers every query inside one process, `overpass serve`. The database is an LMDB
file (LMDB is an embedded key-value database), which the process reads through a memory map. Each
query sees the data as it was when the query started, while a single writer applies the diffs, so
overpass-rust does not need a dispatcher. The quickest answers of overpass-rust took less than 1 ms.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/planet-database-dark.png">
  <img src="docs/figures/planet-database.png" width="792" alt="Full-planet database size excluding history. overpass-rust uses 196 GiB and Overpass API uses 428 GiB, a 54 percent reduction.">
</picture>

The sizes include metadata and areas and exclude history. A smaller database lets more of it fit in
the operating system page cache. Element chunks are packed around a 16 KiB target and compressed
with LZ4 when it saves space. Coordinates are stored in columns, and tags share a dictionary within
each chunk. Index entries use delta encoding, which stores differences between successive values.

A **cell** is one square of the map grid. The tag index lists matching points by cell.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/query-layout-dark.png">
  <img src="docs/figures/query-layout.png" width="792" alt="Three steps for a drinking-fountain query. The tag index groups possible matches by grid square. The search box rules out cells outside it. In one kept cell, a fountain outside the dashed boundary is skipped and a fountain inside it is kept.">
</picture>

The search box in this Zürich example cuts across map cells. A green cell can still contain
nodes outside the exact box, so overpass-rust checks their coordinates before returning them.
The cells and candidates are schematic. Basemap © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright).

The tag index gives the grid square and OpenStreetMap node ID of each match. A node ID identifies
one point, such as a fountain. overpass-rust uses the square and ID to find the stored record.
Metadata is stored in separate chunks. Every way and relation stores its bounding box. For `(bbox)`, `around`,
`poly` and areas, a box wholly inside or outside the region can settle the check before loading the
node coordinates. `out center` and `out bb` are computed from the stored box.

For each statement, a planner picks where to start (ids, an input set, the tag index or the cells of
a region, whichever is cheapest) and begins with the most selective filter, the one that matches the
fewest elements. Tags are checked before the rest of an element is decoded. For an area,
overpass-rust works out which cells the area covers and reads only those. Within one query,
decoding, geometry tests, output and scans of the tag index run on up to 8 threads, while Overpass
API uses one thread per query.

The releases since the first public one made many queries faster ([CHANGELOG.md](CHANGELOG.md)).
Since 0.2.0, the cells of a large country are worked out in one pass
over the grid, which takes 0.05 s for Russia (4.6 s before), and to find the relations in an area,
overpass-rust reads only the members stored near the area. Since 0.2.1, a statement like
`node["place"]["name"~"Springfield"]`, where the key alone (`place`) matches many elements, starts
from the names that match the regular expression. This brings it from 52 s to 0.7 s on the planet.
Scans of the tag index for a regular expression run on 8 threads. Since 0.2.3, `around` and `poly`
on a set of relations start from the relations of the set, so eight such statements on two sets of
hiking routes take 0.07 s instead of 0.73 s. 0.2.8 tests the tags of an element before it decodes
the element, and reads a smaller region for an area from the database. On real planet queries,
those that took under 1 s on 0.2.7 use 1.3 times less time, slower ones 2.9 times less, and the
slowest went from 28 to 43 s down to about 5 s. Since 0.2.9, a light query does not wait behind the
parallel work of a heavy query that runs at the same time.

## Compatibility

overpass-rust follows the specifications in `docs/spec/`, which were extracted from the Overpass API
source code. Where details of that implementation show in the output, such as number formatting, quirks
of `strtod` (the C function that reads numbers), iteration order or area geometry, overpass-rust
reproduces them.

Of 1,103 test queries over 13 datasets, 899 give byte-identical output. 142 return nothing in
both programs, 80 of them because both reject the query with the same error. 12 depend on timing
(Overpass API ran into the timeout of the query when its answers were recorded). The other 50 differ
on purpose, for example where Overpass API keeps outdated geometry for ways and relations after one
of their nodes changes, or finds nothing with `around` at a pole. On the Germany extract, both
programs applied 36 hours of diffs, and the answers stayed identical except where the Overpass API
database itself became inconsistent.

A tag filter also takes several values, separated by `|`, which Overpass API answers with a parse error.
`node[place=city|town|village]` finds nodes with one of the three values,
`way[highway][highway!=footway|steps]` highways with neither of the two. The first gives the elements of
the regular expression `[place~"^(city|town|village)$"]`, but the values are plain text: `.` and `(` stand
for themselves. Values with spaces or punctuation go in quotes, one pair for each value:
`[name="Bad Ragaz"|Sargans]`.

`[!~"regex"]` finds elements without a key that matches the regular expression, also a parse error in
Overpass API: `node[amenity=recycling][!~"^recycling:"]`.

## Build and run

```sh
cargo build --release
B=target/release/overpass

$B --db data/db import region.osm.pbf          # also .osm/.osc, .gz/.bz2; bulk load scales to the planet
$B --db data/db make-areas                     # areas from multipolygon/boundary relations
$B --db data/db replicate                      # apply replication diffs, keep running
$B --db data/db query -q '[out:json];node[amenity=cafe](50.7,7.1,50.8,7.2);out;'
$B --db data/db serve --listen 0.0.0.0:8080    # /api/interpreter, /api/status, /api/timestamp
```

For a server that stays up to date, run `serve` and `replicate` at the same time, and `make-areas`
from time to time to rebuild the areas. `overpass <command> --help` lists the options of each
command.

Tests: `cargo test --release`. `tests/integration/run.py` runs more than 600 queries, most of them on an
extract of Liechtenstein, and compares the answers with recorded ones. Both run on every push and pull
request.

## Licence

overpass-rust is licensed under the GNU Affero General Public License, version 3 or later
(`LICENSE`). It is based on [Overpass API](https://github.com/drolbr/Overpass-API) by Roland
Olbricht et al. `NOTICE` lists the parts translated from the Overpass API source code. If you
run a modified version for others over a network, the licence requires you to offer them its source.
