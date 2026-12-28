//! Import: history files, their PBF form, the files it refuses, and diffs that arrive out of order.

use overpass::exec::{RunOptions, run};
use overpass::import::{ImportOptions, ImportReport, import_file_with, import_files, update_files};
use overpass::model::*;
use overpass::store::Db;
use overpass::update::{Change, Elem};
use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("import-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn made_up() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/integration/made-up.osh")
}

fn history() -> ImportOptions {
    ImportOptions {
        attic: true,
        history: true,
        ..Default::default()
    }
}

fn load(dir: &Path, file: &Path, opts: &ImportOptions) -> Db {
    let db = Db::open(dir).unwrap();
    import_files(
        &db,
        &[file.to_path_buf()],
        Some("2024-01-01T00:00:00Z"),
        opts,
        &mut ImportReport::default(),
    )
    .unwrap();
    db
}

fn dump(db: &Db) -> String {
    let mut out = Vec::new();
    db.dump_logical(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn answer(db: &Db, q: &str) -> String {
    let p =
        run(db, q, Vec::new(), &RunOptions::default()).unwrap_or_else(|(_, e)| panic!("{q}: {e}"));
    String::from_utf8(p.w).unwrap()
}

fn same(got: &str, want: &str, what: &str) {
    if let Some((i, (g, w))) = got
        .lines()
        .zip(want.lines())
        .enumerate()
        .find(|(_, (g, w))| g != w)
    {
        let before: Vec<&str> = want.lines().take(i).skip(i.saturating_sub(4)).collect();
        panic!(
            "{what}, line {i}, after\n{}\ngot  {g}\nwant {w}",
            before.join("\n")
        );
    }
    assert_eq!(got.lines().count(), want.lines().count(), "{what}");
}

/// Every element at a date, with its geometry and meta data.
fn world(db: &Db, date: &str) -> String {
    answer(
        db,
        &format!(
            "[date:\"{date}\"];(node(-90,-180,90,180);way(-90,-180,90,180);rel(-90,-180,90,180););out meta geom;"
        ),
    )
}

#[test]
fn dump_lines_keeps_past_states_and_deletions_in_order() {
    let dir = scratch("dump-lines");
    let db = load(&dir, &made_up(), &history());
    let mut states = Vec::new();
    db.dump_lines(&mut |line| {
        if line.starts_with("n attic 3 ") {
            states.push(line);
        }
    })
    .unwrap();
    assert_eq!(states.len(), 2);
    assert!(states[0].contains("version: 1") && states[0].contains("elem: Some(Node"));
    assert!(states[1].contains("version: 2") && states[1].contains("elem: None"));
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A PBF writer for history files: one block per element type, the nodes dense or one by one.
mod pbf {
    use super::*;

    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v > 127 {
            out.push(v as u8 | 128);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn zigzag(v: i64) -> u64 {
        (v << 1 ^ v >> 63) as u64
    }

    fn number(field: u64, v: u64, out: &mut Vec<u8>) {
        varint(field << 3, out);
        varint(v, out);
    }

    fn bytes(field: u64, b: &[u8], out: &mut Vec<u8>) {
        varint(field << 3 | 2, out);
        varint(b.len() as u64, out);
        out.extend_from_slice(b);
    }

    fn packed(field: u64, values: impl IntoIterator<Item = u64>, out: &mut Vec<u8>) {
        let mut b = Vec::new();
        values.into_iter().for_each(|v| varint(v, &mut b));
        bytes(field, &b, out);
    }

    fn deltas(values: impl IntoIterator<Item = i64>) -> Vec<u64> {
        let mut last = 0;
        values
            .into_iter()
            .map(|v| zigzag(v - std::mem::replace(&mut last, v)))
            .collect()
    }

    struct Strings(Vec<String>);

    impl Strings {
        fn of(&mut self, s: &str) -> u64 {
            let i = self.0.iter().position(|t| t == s).unwrap_or_else(|| {
                self.0.push(s.into());
                self.0.len() - 1
            });
            i as u64
        }

        fn tags(&mut self, t: &Tags, out: &mut Vec<u8>) {
            packed(
                2,
                t.iter().map(|(k, _)| self.of(k)).collect::<Vec<_>>(),
                out,
            );
            packed(
                3,
                t.iter().map(|(_, v)| self.of(v)).collect::<Vec<_>>(),
                out,
            );
        }

        fn info(&mut self, c: &Change, out: &mut Vec<u8>) {
            let (m, mut b) = (c.meta.unwrap(), Vec::new());
            for (field, v) in [
                (1, m.version as u64),
                (2, m.timestamp as u64),
                (3, m.changeset),
                (4, m.uid as u64),
                (5, self.of(c.user.as_deref().unwrap())),
                (6, !c.delete as u64),
            ] {
                number(field, v, &mut b);
            }
            bytes(4, &b, out);
        }
    }

    fn at(n: &Node, deleted: bool) -> (i64, i64) {
        if deleted {
            (0, 0)
        } else {
            (
                (n.pos.lat() * 1e7).round() as i64,
                (n.pos.lon() * 1e7).round() as i64,
            )
        }
    }

    fn group(changes: &[&Change], dense_nodes: bool, s: &mut Strings) -> Vec<u8> {
        let mut out = Vec::new();
        let mut dense = Vec::new();
        for c in changes {
            let mut b = Vec::new();
            let field = match &c.elem {
                Elem::Node(n) if dense_nodes => {
                    dense.push((*c, n));
                    continue;
                }
                Elem::Node(n) => {
                    number(1, zigzag(n.id as i64), &mut b);
                    s.tags(&n.tags, &mut b);
                    s.info(c, &mut b);
                    let (lat, lon) = at(n, c.delete);
                    number(8, zigzag(lat), &mut b);
                    number(9, zigzag(lon), &mut b);
                    1
                }
                Elem::Way(w) => {
                    number(1, w.id, &mut b);
                    s.tags(&w.tags, &mut b);
                    s.info(c, &mut b);
                    packed(8, deltas(w.nodes.iter().map(|n| *n as i64)), &mut b);
                    3
                }
                Elem::Relation(r) => {
                    number(1, r.id, &mut b);
                    s.tags(&r.tags, &mut b);
                    s.info(c, &mut b);
                    packed(
                        8,
                        r.members.iter().map(|m| s.of(&m.role)).collect::<Vec<_>>(),
                        &mut b,
                    );
                    packed(9, deltas(r.members.iter().map(|m| m.id as i64)), &mut b);
                    packed(10, r.members.iter().map(|m| m.mtype as u64), &mut b);
                    4
                }
            };
            bytes(field, &b, &mut out);
        }
        if !dense.is_empty() {
            let metas: Vec<Meta> = dense.iter().map(|(c, _)| c.meta.unwrap()).collect();
            let (mut info, mut b) = (Vec::new(), Vec::new());
            packed(1, metas.iter().map(|m| m.version as u64), &mut info);
            packed(2, deltas(metas.iter().map(|m| m.timestamp)), &mut info);
            packed(
                3,
                deltas(metas.iter().map(|m| m.changeset as i64)),
                &mut info,
            );
            packed(4, deltas(metas.iter().map(|m| m.uid as i64)), &mut info);
            packed(
                5,
                deltas(
                    dense
                        .iter()
                        .map(|(c, _)| s.of(c.user.as_deref().unwrap()) as i64)
                        .collect::<Vec<_>>(),
                ),
                &mut info,
            );
            packed(6, dense.iter().map(|(c, _)| !c.delete as u64), &mut info);
            packed(1, deltas(dense.iter().map(|(_, n)| n.id as i64)), &mut b);
            bytes(5, &info, &mut b);
            packed(
                8,
                deltas(dense.iter().map(|(c, n)| at(n, c.delete).0)),
                &mut b,
            );
            packed(
                9,
                deltas(dense.iter().map(|(c, n)| at(n, c.delete).1)),
                &mut b,
            );
            let mut tags = Vec::new();
            for (_, n) in &dense {
                n.tags
                    .iter()
                    .for_each(|(k, v)| tags.extend([s.of(k), s.of(v)]));
                tags.push(0);
            }
            packed(10, tags, &mut b);
            bytes(2, &b, &mut out);
        }
        out
    }

    fn blob(kind: &str, data: &[u8], out: &mut Vec<u8>) {
        let (mut b, mut head) = (Vec::new(), Vec::new());
        bytes(1, data, &mut b);
        bytes(1, kind.as_bytes(), &mut head);
        number(3, b.len() as u64, &mut head);
        out.extend((head.len() as u32).to_be_bytes());
        out.extend(head);
        out.extend(b);
    }

    pub fn write(changes: &[Change], dense_nodes: bool) -> Vec<u8> {
        let mut head = Vec::new();
        for f in ["OsmSchema-V0.6", "DenseNodes", "HistoricalInformation"] {
            bytes(4, f.as_bytes(), &mut head);
        }
        number(32, 1_704_067_200, &mut head);
        number(33, 4711, &mut head);
        bytes(34, b"https://example.org/minute", &mut head);
        let mut out = Vec::new();
        blob("OSMHeader", &head, &mut out);
        for kind in 0..3 {
            let of_kind: Vec<&Change> = changes
                .iter()
                .filter(|c| {
                    kind == match c.elem {
                        Elem::Node(_) => 0,
                        Elem::Way(_) => 1,
                        Elem::Relation(_) => 2,
                    }
                })
                .collect();
            let mut s = Strings(vec![String::new()]);
            let g = group(&of_kind, dense_nodes, &mut s);
            let (mut table, mut block) = (Vec::new(), Vec::new());
            s.0.iter().for_each(|t| bytes(1, t.as_bytes(), &mut table));
            bytes(1, &table, &mut block);
            bytes(2, &g, &mut block);
            blob("OSMData", &block, &mut out);
        }
        out
    }
}

fn versions(file: &Path) -> Vec<Change> {
    let mut v = Vec::new();
    overpass::update::osm_xml::read_history(
        std::io::BufReader::new(std::fs::File::open(file).unwrap()),
        |c| {
            v.push(c);
            Ok(())
        },
    )
    .unwrap();
    v
}

#[test]
fn history_pbf_gives_the_database_of_the_same_xml() {
    let dir = scratch("pbf");
    let xml = load(&dir.join("xml"), &made_up(), &history());
    assert!(
        world(&xml, DATES[0]).contains("Old Bakery")
            && !world(&xml, DATES[1]).contains("Old Bakery")
    );
    let file = dir.join("made-up.osh.pbf");
    let versions = versions(&made_up());
    for dense in [true, false] {
        std::fs::write(&file, pbf::write(&versions, dense)).unwrap();
        let db = load(
            &dir.join(dense.to_string()),
            &file,
            &ImportOptions::default(),
        );
        let elements: String = dump(&db)
            .lines()
            .filter(|l| !l.starts_with("info replication_"))
            .map(|l| format!("{l}\n"))
            .collect();
        same(
            &elements,
            &dump(&xml),
            if dense { "dense nodes" } else { "plain nodes" },
        );
        let s = db.snapshot().unwrap();
        assert_eq!(
            s.info("replication_sequence").unwrap().as_deref(),
            Some("4711")
        );
        assert_eq!(
            s.info("replication_url").unwrap().as_deref(),
            Some("https://example.org/minute")
        );
        assert_eq!(
            s.info("replication_timestamp").unwrap().as_deref(),
            Some("2024-01-01T00:00:00Z")
        );

        let mut bad = versions[..1].to_vec();
        let Elem::Node(n) = &mut bad[0].elem else {
            panic!()
        };
        n.id = -5i64 as u64;
        std::fs::write(&file, pbf::write(&bad, dense)).unwrap();
        let e = import_file_with(
            &Db::open(&dir.join("bad")).unwrap(),
            &file,
            &history(),
            &mut ImportReport::default(),
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("negative id -5"), "{e:#}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

const DATES: [&str; 6] = [
    "2020-06-01T00:00:00Z",
    "2021-02-01T00:00:00Z",
    "2021-06-01T00:00:00Z",
    "2022-01-15T00:00:00Z",
    "2022-07-01T00:00:00Z",
    "2023-06-01T00:00:00Z",
];

/// `--since` keeps the version in effect at that date and all later ones.
#[test]
fn history_since_a_date_answers_like_the_whole_history() {
    let dir = scratch("since");
    let all = load(&dir.join("all"), &made_up(), &history());
    for since in DATES {
        let db = load(
            &dir.join(&since[..10]),
            &made_up(),
            &ImportOptions {
                since: parse_timestamp(since),
                ..history()
            },
        );
        for date in DATES.iter().filter(|d| **d >= since) {
            same(
                &world(&db, date),
                &world(&all, date),
                &format!("since {since}, at {date}"),
            );
        }
        if since == "2021-06-01T00:00:00Z" {
            let v = answer(&db, "timeline(node,1);out;");
            assert!(!v.contains("2020-01-01") && v.contains("2021-01-01"), "{v}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The loader for a whole history and the path in batches, with a batch and a commit every few versions.
#[test]
fn history_in_batches_gives_the_same_answers() {
    let dir = scratch("batches");
    let all = load(&dir.join("all"), &made_up(), &history());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_overpass"));
    cmd.arg("--db")
        .arg(dir.join("batches"))
        .arg("import")
        .arg(made_up())
        .args(["--timestamp", "2024-01-01T00:00:00Z"]);
    let o = cmd
        .env("OVERPASS_HISTORY_BATCHED", "1")
        .env("OVERPASS_BATCH", "3")
        .env("OVERPASS_COMMIT_CHANGES", "10")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        o.status.success() && err.contains("versions applied"),
        "{err}"
    );
    let batches = Db::open(&dir.join("batches")).unwrap();
    for date in DATES {
        same(&world(&batches, date), &world(&all, date), date);
    }
    let now = "(node(-90,-180,90,180);way(-90,-180,90,180);rel(-90,-180,90,180););out meta geom;";
    same(&answer(&batches, now), &answer(&all, now), "now");
    std::fs::remove_dir_all(&dir).unwrap();
}

fn node(id: i64, version: u32, date: &str, rest: &str) -> String {
    format!(
        "<node id=\"{id}\" version=\"{version}\" timestamp=\"{date}T00:00:00Z\" changeset=\"1\" uid=\"1\" user=\"a\" lat=\"47.{id}\" lon=\"8.{version}\" {rest}/>"
    )
}

fn way(id: u64, version: u32, date: &str, nodes: &[u64], tag: &str) -> String {
    let nds: String = nodes.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
    format!(
        "<way id=\"{id}\" version=\"{version}\" timestamp=\"{date}T00:00:00Z\" changeset=\"1\" uid=\"1\" user=\"a\">{nds}<tag k=\"highway\" v=\"{tag}\"/></way>"
    )
}

fn relation(id: u64, version: u32, date: &str, members: &[(&str, u64)]) -> String {
    let ms: String = members
        .iter()
        .map(|(t, m)| format!("<member type=\"{t}\" ref=\"{m}\" role=\"\"/>"))
        .collect();
    format!(
        "<relation id=\"{id}\" version=\"{version}\" timestamp=\"{date}T00:00:00Z\" changeset=\"1\" uid=\"1\" user=\"a\">{ms}<tag k=\"type\" v=\"site\"/></relation>"
    )
}

fn osm(body: &[String]) -> String {
    format!("<osm version=\"0.6\">{}</osm>", body.join("\n"))
}

#[test]
fn files_that_cannot_be_imported() {
    let dir = scratch("refused");
    let d = "2020-01-01";
    let plain = ImportOptions::default;
    let attic = || ImportOptions {
        attic: true,
        ..Default::default()
    };
    for (i, (body, opts, message)) in [
        (
            vec![node(1, 1, d, ""), node(1, 2, d, "")],
            plain(),
            "node 1 occurs twice",
        ),
        (
            vec![way(1, 1, d, &[1], "a"), node(1, 1, d, "")],
            plain(),
            "node 1 follows elements of a later type",
        ),
        (
            vec![relation(1, 1, d, &[]), way(1, 1, d, &[1], "a")],
            plain(),
            "way 1 follows elements of a later type",
        ),
        (
            vec![node(1, 1, d, "")],
            ImportOptions {
                meta: false,
                ..attic()
            },
            "--attic and --meta no exclude each other",
        ),
        (
            vec![node(2, 1, d, ""), node(1, 1, d, "")],
            history(),
            "node 1 follows node 2",
        ),
        (
            vec![way(2, 1, d, &[1], "a"), node(3, 1, d, "")],
            history(),
            "node 3 follows way 2",
        ),
        (
            vec![relation(2, 1, d, &[]), way(3, 1, d, &[1], "a")],
            history(),
            "way 3 follows relation 2",
        ),
        (
            vec!["<node id=\"1\" version=\"1\" lat=\"47\" lon=\"8\"/>".into()],
            history(),
            "element 1 does not have a timestamp",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let file = dir.join("in.osm");
        std::fs::write(&file, osm(&body)).unwrap();
        let db = Db::open(&dir.join(i.to_string())).unwrap();
        let e = format!(
            "{:#}",
            import_file_with(&db, &file, &opts, &mut ImportReport::default()).expect_err(message)
        );
        assert!(e.contains(message), "{e} instead of {message}");
    }

    let file = dir.join("in.osm");
    std::fs::write(&file, osm(&[node(1, 1, d, "")])).unwrap();
    let db = load(&dir.join("without"), &file, &plain());
    let e = import_file_with(&db, &file, &attic(), &mut ImportReport::default())
        .unwrap_err()
        .to_string();
    assert!(e.contains("does not keep attic data"), "{e}");
    let db = load(&dir.join("with"), &file, &attic());
    let diff = dir.join("diff.osc");
    std::fs::write(&diff, "<osmChange version=\"0.6\"><modify><node id=\"1\" version=\"2\" lat=\"1\" lon=\"1\"/></modify></osmChange>").unwrap();
    let e = format!(
        "{:#}",
        update_files(&db, &[diff], None, &mut ImportReport::default()).unwrap_err()
    );
    assert!(e.contains("element 1 does not have a timestamp"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `--meta no` holds for the import, of a data file and of a change file, and for later diffs.
#[test]
fn without_meta_data() {
    let dir = scratch("meta");
    let nodes = [node(1, 1, "2020-01-01", ""), node(2, 1, "2020-01-01", "")].join("");
    let (data, changes, diff) = (
        dir.join("data.osm"),
        dir.join("changes.osc"),
        dir.join("diff.osc"),
    );
    std::fs::write(&data, format!("<osm version=\"0.6\">{nodes}</osm>")).unwrap();
    std::fs::write(
        &changes,
        format!("<osmChange version=\"0.6\"><create>{nodes}</create></osmChange>"),
    )
    .unwrap();
    std::fs::write(
        &diff,
        format!(
            "<osmChange version=\"0.6\"><modify>{}</modify></osmChange>",
            node(2, 5, "2020-02-01", "")
        ),
    )
    .unwrap();
    for (name, file) in [("data", data), ("changes", changes)] {
        let db = load(
            &dir.join(name),
            &file,
            &ImportOptions {
                meta: false,
                ..Default::default()
            },
        );
        update_files(
            &db,
            std::slice::from_ref(&diff),
            None,
            &mut ImportReport::default(),
        )
        .unwrap();
        let a = answer(
            &db,
            "[out:csv(::id,::lon,::version,::timestamp,::user;false)];node(id:1,2);out meta;",
        );
        assert_eq!(a, "1\t8.1000000\t\t\t\n2\t8.5000000\t\t\t\n", "{name}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A version that arrives after a later change of its nodes or members takes back what the old version claimed meanwhile.
#[test]
fn a_late_diff_gives_the_history_of_diffs_in_order() {
    let dir = scratch("late");
    let start = osm(&[
        node(1, 1, "2020-01-01", ""),
        node(2, 1, "2020-01-01", ""),
        node(3, 1, "2020-01-01", ""),
        way(10, 1, "2020-01-01", &[1, 2], "path"),
        way(11, 1, "2020-01-01", &[2, 3], "path"),
        relation(20, 1, "2020-01-01", &[("way", 10), ("node", 3)]),
        relation(21, 1, "2020-01-01", &[("way", 11)]),
    ]);
    let change =
        |body: &str| format!("<osmChange version=\"0.6\"><modify>{body}</modify></osmChange>");
    let moved = change(&node(1, 2, "2020-05-01", ""));
    for (name, late) in [
        ("way-tags", way(10, 2, "2020-03-01", &[1, 2], "track")),
        ("way-nodes", way(10, 2, "2020-03-01", &[1, 2, 3], "path")),
        (
            "way-without-the-moved-node",
            way(10, 2, "2020-03-01", &[2, 3], "path"),
        ),
        (
            "relation-members",
            relation(20, 2, "2020-03-01", &[("way", 10), ("way", 11)]),
        ),
        (
            "relation-without-the-way",
            relation(20, 2, "2020-03-01", &[("node", 3)]),
        ),
        (
            "both",
            way(10, 2, "2020-03-01", &[1, 3], "track")
                + &relation(20, 2, "2020-04-01", &[("way", 10)]),
        ),
    ] {
        let answers: Vec<String> = [
            [change(&late), moved.clone()],
            [moved.clone(), change(&late)],
        ]
        .into_iter()
        .enumerate()
        .map(|(i, diffs)| {
            let (file, diff) = (dir.join("in.osm"), dir.join("diff.osc"));
            std::fs::write(&file, &start).unwrap();
            let db = load(
                &dir.join(format!("{name}-{i}")),
                &file,
                &ImportOptions {
                    attic: true,
                    ..Default::default()
                },
            );
            for d in diffs {
                std::fs::write(&diff, d).unwrap();
                update_files(
                    &db,
                    std::slice::from_ref(&diff),
                    Some("2024-01-01T00:00:00Z"),
                    &mut ImportReport::default(),
                )
                .unwrap();
            }
            let dates = [
                "2020-02-01",
                "2020-03-15",
                "2020-04-15",
                "2020-05-15",
                "2020-07-01",
            ];
            dates
                .map(|d| format!("{d}\n{}", world(&db, &format!("{d}T00:00:00Z"))))
                .join("\n")
                + &world(&db, "2024-01-01T00:00:00Z")
        })
        .collect();
        same(&answers[1], &answers[0], name);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
