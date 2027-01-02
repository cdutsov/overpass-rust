<p align="center">
  <a href="https://overpass.ch"><img src="logo.png" alt="overpass.ch" width="209"></a>
</p>

# overpass-rust

overpass-rust is a Rust reimplementation of the
[Overpass API](https://wiki.openstreetmap.org/wiki/Overpass_API).
It answers queries on current and historical OpenStreetMap data and gives the same answers as
Overpass API 0.7.62, apart from [documented differences](#compatibility). Overpass Turbo,
QGIS, OSMnx, overpy and other clients work with it without changes. It serves the planet queries of
[overpass.ch](https://overpass.ch).

On the same hardware with full-planet data, the median response time was **5 ms with overpass-rust**
and **650 ms with Overpass API 0.7.62.11**. See the [benchmark and method](#speed-on-the-planet), or
go straight to [Build and run](#build-and-run).

The [wiki](https://github.com/cdutsov/overpass-rust/wiki) documents the query language with examples,
the output formats, the HTTP API and how to run a server.

## Supported features

overpass-rust supports the Overpass QL query language, including areas and evaluators (expressions
that compute values). Import a full-history file with `overpass import --history` to query data at
an earlier date with `[date:]` or compare dates with `[diff:]` and `[adiff:]`.

Queries in XML work too, with the same date and diff settings. `timeline`, `retro`, `compare` and
`changed` are only available in Overpass QL.

`[out:pbf]` returns an OSM PBF file, the format of planet and country extracts. The output formats
`[out:popup]` and `[out:custom]` and the `local` statement are not supported.

## Speed on the planet

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/response-times-dark.png">
  <img src="docs/figures/response-times.png" width="792" alt="Response times on a logarithmic scale. Median, p95 and p99 were 5 ms, 134 ms and 388 ms for overpass-rust, and 650 ms, 7.07 s and 20.34 s for Overpass API.">
</picture>

99.7% of matching responses finished in under one second with overpass-rust, compared with 76.6%
with Overpass API.

### How we measured

From 28 November to 4 December 2026 we compared overpass-rust 0.3.3 and 0.3.4 with Overpass API
0.7.62.11 on an AMD Ryzen 9 3900 with 128 GB of RAM and NVMe disks. Both served full-planet data.
overpass-rust served the original request and a background worker replayed it against Overpass API.

We measured from request start through the last byte of the response, deducting client wait time
for overpass-rust. The Overpass API timing includes reading and hashing the replayed response.
The figures use successful responses that matched after normalising generator and timestamp fields.

- The ratio of the two median response times was 130× (650 ms divided by 5 ms).
- The median speedup across individual queries was 81×. For each query we divided the Overpass API
  time by the overpass-rust time. For example, 600 ms divided by 10 ms gives 60×. Times recorded as
  0 ms counted as 1 ms for this calculation.
- The ratio of summed response times was 48.3×. Overpass API accumulated 92 h 34 min of response
  time and overpass-rust accumulated 1 h 55 min, including overlapping requests.

See the [comparison on overpass.ch](https://overpass.ch/guides/overpass-api-speed) for more on the
measurements.

### Benchmarks on smaller datasets

overpass-rust was also compared with Overpass API on smaller data. Each test used different queries,
so the rows are only roughly comparable.

| Data | Measure | overpass-rust faster by |
|---|---|---|
| synthetic, 640k nodes, one process per query | 17 queries, total | 2.5× |
| Luxembourg, 4.9 million elements | typical queries | 1.8× to 17× |
| Germany, 515 million elements, both in RAM | 212 queries, total (geometric mean) | 3.7× (12×) |

On small data, both programs spend most of the time starting a process and parsing the query. On
large data, most of the time goes into reading indexes and data. The Overpass API
database for current planet data is more than three times the size of the RAM on the test server,
so many Overpass API queries wait for the disk.

The Germany benchmark used the Geofabrik extract of 1 November 2026 with metadata. It ran on a Xeon
E3-1275 v5 with 8 threads, 64 GB of RAM and NVMe disks. It compared overpass-rust 0.1.0 with
Overpass API from the Docker image `wiktorn/overpass-api:v0.7.62.11` over HTTP.

| | Overpass API | overpass-rust |
|---|---|---|
| import with metadata, without areas | 90 min | 17.5 min |
| database | 28 GB | 9.8 GB |
| 60 minutely planet diffs | 97 s | 7.9 s |
| 212 hand-written queries, warm, sum of medians | 393 s | 106 s |
| 500 generated multi-statement queries (`foreach`, `for`, `make`, `if`) | 775 s | 49 s |
| throughput, 8 clients, queries under 2 s | 13.7 q/s | 56.5 q/s |

## Why it is faster

[CHANGELOG.md](CHANGELOG.md) lists what became faster in each release.

### Finding elements

Both programs index elements by tag and location. A cell is one square of the map grid. The
overpass-rust tag index stores cell and element ID together, so a lookup can be limited to the cells
of the query.

To find drinking fountains in a rectangle in Zürich, overpass-rust looks up the cell and
OpenStreetMap node ID of each point in the tag index.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/query-layout-dark.png">
  <img src="docs/figures/query-layout.png" width="792" alt="Three steps for a drinking-fountain query. The tag index groups possible matches by grid square. The search box rules out cells outside it. In one kept cell, a fountain outside the dashed boundary is skipped and a fountain inside it is kept.">
</picture>

A green cell can cross the edge of the box. overpass-rust reads each candidate node by cell and ID
and returns only those with coordinates inside the box.
The cells and candidates are schematic. Basemap © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright).

For each statement, the planner chooses where to start based on estimated cost. It can start from
IDs, a set from an earlier statement, the tag index or the cells of a region. With several tag
filters it can start from the one expected to match the fewest elements. For an area query,
overpass-rust works out which cells the area covers and reads only those.

### Storage and decoding

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/planet-database-dark.png">
  <img src="docs/figures/planet-database.png" width="792" alt="Full-planet database size excluding history. overpass-rust uses 196 GiB and Overpass API uses 428 GiB, a 54 percent reduction.">
</picture>

Both database sizes include metadata and areas and exclude history. A smaller database lets a
larger share fit in the page cache, where the operating system keeps recently accessed file data
in RAM.

overpass-rust stores elements in an LMDB file. LMDB is a key-value database embedded in the server
process. Elements are packed into chunks (groups of records) with a target size of 16 KiB and
compressed with LZ4 when it saves space.

Coordinates are stored in columns and tags share a dictionary within each chunk. Index entries
store differences between successive values (delta encoding).

Tags can be checked before the rest of an element is decoded. Metadata is stored in separate chunks
and read when needed.

### Geometry checks

overpass-rust stores a bounding box with each way and relation, the smallest rectangle around its
geometry. When that box lies entirely inside or outside the region of a `(bbox)`, `around`, `poly` or
area filter, it can settle whether the element matches before the node coordinates are read.
`out center` and `out bb` are computed from the stored box.

### Request startup and parallel execution

Overpass API starts a process for each request. Before it reads any data, that process registers with
the dispatcher, a background process that coordinates queries and database updates. In the planet
test, the quickest answers of Overpass API took about 30 ms.

overpass-rust answers queries in one persistent HTTP server process (`overpass serve`). It reads
the LMDB file through a memory map, with the operating system loading pages into RAM as needed.
Each query sees the data as it was when the query started, while a single writer applies the diffs,
so overpass-rust does not need a dispatcher. Its quickest answers took less than 1 ms.

Overpass API runs concurrent queries in separate processes, with one thread per query. In
overpass-rust, decoding, geometry checks and output formatting can use a shared pool of up to 8
worker threads by default. Larger batches use the pool when CPU capacity is available. Small batches
run on the query thread. A second pool of 16 threads (`--index-threads`) helps the queries to read
indexes that are not in memory.

## Compatibility

overpass-rust keeps the query language and the output formats of Overpass API 0.7.62. Queries and
clients written for it get the same elements, number formatting and error messages, apart from the
differences named below. `docs/spec/` describes the behaviour of Overpass API, extracted from its
source code. Details of that code that queries and clients do not depend on can differ.

Of 1,854 test queries over 20 datasets, 1,465 give byte-identical output and 193 return nothing in
either program, including 146 rejected by both with an error. 12 depend on timing (Overpass
API reached the timeout of the query when its answers were recorded). The other 184 differ on
purpose. For example, Overpass API can keep outdated geometry for ways and relations after one of
their nodes changes, or leave out the geometry of a way when one of its nodes is missing from the
data.

On the Germany extract, both programs applied 36 hours of diffs. The answers stayed identical
except where the Overpass API database itself became inconsistent.

Areas change together with the data, while Overpass API builds them in a separate loop. An area
is removed when its relation is deleted or its tags no longer make it an area. Overpass API keeps
such areas forever.

`[name=""]` finds elements with an empty name; Overpass API ignores this filter.

Case-insensitive filters (`,i`) follow the case rules of Unicode: `ß` also finds `ẞ`, and the Turkish `ı` does not
match `i` or `I`, as it does on Overpass API. With `ia` it matches both.

Expressions, `[timeout:]` and `[maxsize:]` read `010` as 10; Overpass API reads it as the octal
number 8.

`poly()` and `hull()` add fewer points on long edges. Outer rings run counterclockwise and
holes clockwise. A ring around the south pole has the pole inside. When three or more points lie
on one line, `hull()` gives the line between its ends. If the lines enclose nothing, `poly()`
leaves the element without a geometry.

A word in place of a coordinate, as in `node(around:50,LAT,LON)`, is a parse error; Overpass API
reads it as 0.

The memory limit is 2 GiB by default. If a query gives a `[maxsize:]`, the limit is that value
plus 10%. Tags and node lists count towards the limit. Overpass API counts 8 bytes for a node
and 128 for a way.

`out` sorts by id in both programs. `out qt`, `foreach` and `convert` go through the elements by their
place on the map, and ways, relations and areas come in a different order than in Overpass API.

`[diff:]`, `[adiff:]` and `compare()` match elements made by `convert` or `make` by id and content first,
then by content, and list them by id. Overpass API matches them by content only and can report different ids.

When a node of a way is missing from the data, as at the edge of an extract, `out geom`, `out bb` and
`out center` use the nodes that exist. Overpass API leaves out the geometry of some of these ways and
puts the missing nodes of others at latitude -91.

### Extensions to Overpass QL

Overpass API returns a parse error for the following three extensions.

A tag filter can take several values separated by `|`. `node[place=city|town|village]` finds
nodes with one of the three values. `way[highway][highway!=footway|steps]` finds highways with
neither value. The first filter gives the same results as `[place~"^(city|town|village)$"]`.
The values in a list are plain text, so `.` and `(` stand for themselves. Values with spaces or
punctuation go in quotes, one pair for each value (`[name="Bad Ragaz"|Sargans]`).

`[!~"regex"]` finds elements without a key that matches the regular expression. For example,
`node[amenity=recycling][!~"^recycling:"]` finds recycling facilities without a key starting with
`recycling:`.

The flag `a` after a regular expression ignores accents, and `ia` ignores accents and case.
`[name~"zurich",ia]` finds "Zürich" and `[name~"^lodz$",ia]` finds "Łódź". `ø` counts as `o`, `ı` as
`i`, `ß` as `ss` and `æ` as `ae`, as in the table Latin-ASCII of Unicode. `ue` does not find `ü`.

## Build and run

```sh
cargo build --release
B=target/release/overpass

$B --db data/db import region.osm.pbf          # also .osm/.osc, .gz/.bz2; bulk load scales to the planet
$B --db data/db replicate                      # apply replication diffs with their areas, keep running
$B --db data/db query -q '[out:json];node[amenity=cafe](50.7,7.1,50.8,7.2);out;'
$B --db data/db serve --listen 0.0.0.0:8080    # /api/interpreter, /api/status, /api/timestamp
```

For a server that stays up to date, run `serve` and `replicate` at the same time. `replicate` downloads
new diffs and applies them. `update` applies diff files you already have.

`import` ends with building the areas of multipolygon and boundary relations, and `replicate` and `update`
change them together with the data. When a new version builds areas differently, the next `replicate`,
`update` or `import` builds all of them again. For the planet this takes about 30 minutes, and much longer
on a machine with little memory. If your database does not receive diffs, run `update` without files after
an upgrade.

If an import stops while it builds the areas, the data is complete. The next `replicate`, or `update`
without files, builds the areas, with temporary files in the database directory. If you used `--tmp`, delete
the files that the import left there. `overpass <command> --help` lists the options of each command.

Tests: `cargo test --release`. `tests/integration/run.py` runs more than 600 queries, most of them on an
extract of Liechtenstein, and compares the answers with recorded ones. Both run on every push and pull
request.

### Docker

In a directory with [`compose.yaml`](compose.yaml):

```sh
echo OVERPASS_VERSION=0.5 > .env      # a release, 0.5.1 or later
echo "UID=$(id -u)" >> .env
echo "GID=$(id -g)" >> .env
mkdir -p data
docker compose run --rm -v ".:/import:ro" overpass import /import/region.osm.pbf
docker compose up -d                  # serve on port 8080 and replicate
```

Without a database the server restarts over and over. Run `docker compose down` then, import and start again.

There is no tag `latest`, because the database format can change in a new minor version, and the data then has to
be converted or imported again. The images are for amd64 only. To update to the newest image of the version in
`.env`, run `docker compose pull` and `docker compose up -d`.

The database is in `data/db` next to `compose.yaml`. To keep it elsewhere, for example on a larger disk, replace
`./data` in `compose.yaml` for both services. The containers run as the user in `.env`, or as root when `UID` and
`GID` are missing there.

To convert a database of version 0.4, put it in `data/db` and run this before `docker compose up -d`:

```sh
docker compose run --rm --entrypoint migrate overpass data/db data/db-new &&
mv data/db data/db-0.4 &&
mv data/db-new data/db
```

With `pid: host` in `compose.yaml`, the containers can see the processes of the host. On an SELinux host, or a
host without AppArmor, they can also access those of the same user, or all of them when running as root. Ubuntu
and Debian have AppArmor by default. Without `pid: host`, both programs are process 1 in their containers, and the
second one fails with `Resource temporarily unavailable`.

To give other options to `serve`, add a `command` to the service `overpass` and repeat the default ones:
`command: serve --listen 0.0.0.0:8080 --max-timeout 300`. If the imported file does not name a server
with new diffs, add `--url` and the address to the `command` of `replicate`.

## Licence

overpass-rust is licensed under the GNU Affero General Public License, version 3 or later
(`LICENSE`). It is based on [Overpass API](https://github.com/drolbr/Overpass-API) by Roland
Olbricht et al. `NOTICE` lists the parts translated from the Overpass API source code. If you
run a modified version for others over a network, the licence requires you to offer them its source.
