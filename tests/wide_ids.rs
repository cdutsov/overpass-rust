//! Ways and relations with ids of 2^32 and above, which Overpass API cannot store.

use overpass::exec::{RunOptions, run};
use overpass::import::{
    ImportOptions, ImportReport, import_file_with, set_base_timestamp, update_files,
};
use overpass::store::Db;
use std::path::PathBuf;

// A query reads its ids as doubles, which are exact below 2^53.
const IDS: [u64; 4] = [4_294_967_295, 4_294_967_296, 1 << 40, (1 << 53) - 1];

fn parent(id: u64) -> u64 {
    id - 1_000_000
}

// In the order of a history file: by type, then by id.
fn elements(time: &str) -> String {
    let mut nodes = String::new();
    let mut ways = Vec::new();
    let mut rels = Vec::new();
    let at = format!("version=\"1\" timestamp=\"{time}\"");
    for (i, id) in IDS.iter().chain(&[5]).enumerate() {
        let (n, lat) = (10 * i + 1, 10.0 + i as f64);
        for (k, (y, x)) in [(0.0, 0.0), (0.0, 0.01), (0.01, 0.01), (0.01, 0.0)]
            .iter()
            .enumerate()
        {
            nodes += &format!(
                "<node id=\"{}\" {at} lat=\"{:.7}\" lon=\"{:.7}\"/>\n",
                n + k,
                lat + y,
                7.0 + x
            );
        }
        ways.push((*id, format!("<way id=\"{id}\" {at}><nd ref=\"{n}\"/><nd ref=\"{}\"/><nd ref=\"{}\"/><nd ref=\"{}\"/><nd ref=\"{n}\"/><tag k=\"building\" v=\"yes\"/></way>\n", n + 1, n + 2, n + 3)));
        rels.push((*id, format!("<relation id=\"{id}\" {at}><member type=\"way\" ref=\"{id}\" role=\"outer\"/><tag k=\"type\" v=\"site\"/></relation>\n")));
        if *id > 5 {
            rels.push((parent(*id), format!("<relation id=\"{}\" {at}><member type=\"relation\" ref=\"{id}\" role=\"\"/></relation>\n", parent(*id))));
        }
    }
    ways.sort();
    rels.sort();
    nodes
        + &ways
            .into_iter()
            .chain(rels)
            .map(|e| e.1)
            .collect::<String>()
}

fn fresh(name: &str, history: bool, updated: bool) -> (Db, PathBuf) {
    let dir = std::env::temp_dir().join(format!("wide-ids-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::open(&dir.join("db")).unwrap();
    let other =
        "<node id=\"99\" version=\"1\" timestamp=\"2024-01-01T00:00:00Z\" lat=\"1\" lon=\"1\"/>\n"
            .to_string();
    let f = dir.join("in.osm");
    std::fs::write(
        &f,
        format!(
            "<osm version=\"0.6\">\n{}</osm>\n",
            if updated {
                other
            } else {
                elements("2024-01-01T00:00:00Z")
            }
        ),
    )
    .unwrap();
    let mut r = ImportReport::default();
    import_file_with(
        &db,
        &f,
        &ImportOptions {
            attic: history,
            history,
            ..Default::default()
        },
        &mut r,
    )
    .unwrap();
    set_base_timestamp(&db, Some("2024-01-02T00:00:00Z"), &r).unwrap();
    if updated {
        update(
            &db,
            &dir,
            "create",
            &elements("2024-01-03T00:00:00Z"),
            "2024-01-04T00:00:00Z",
        );
    }
    (db, dir)
}

fn update(db: &Db, dir: &std::path::Path, action: &str, body: &str, base: &str) {
    let f = dir.join(format!("{action}.osc"));
    std::fs::write(
        &f,
        format!("<osmChange version=\"0.6\">\n<{action}>\n{body}</{action}>\n</osmChange>\n"),
    )
    .unwrap();
    let mut r = ImportReport::default();
    update_files(db, &[f], None, &mut r).unwrap();
    set_base_timestamp(db, Some(base), &r).unwrap();
}

fn databases(test: &str) -> Vec<(String, Db, PathBuf)> {
    [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .map(|(history, updated)| {
            let name = format!(
                "{test}-{}-{}",
                if history { "history" } else { "current" },
                if updated { "diff" } else { "import" }
            );
            let (db, dir) = fresh(&name, history, updated);
            (name, db, dir)
        })
        .collect()
}

fn text(db: &Db, q: &str) -> String {
    let p =
        run(db, q, Vec::new(), &RunOptions::default()).unwrap_or_else(|(_, e)| panic!("{q}: {e}"));
    String::from_utf8(p.w).unwrap()
}

fn found(db: &Db, settings: &str, q: &str) -> String {
    let out = text(
        db,
        &format!("[out:csv(::type,::id;false)]{settings};{q}out ids;"),
    );
    let mut v: Vec<(usize, u64)> = out
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (t, id) = l.split_once('\t').unwrap();
            (
                ["node", "way", "relation", "area"]
                    .iter()
                    .position(|k| *k == t)
                    .unwrap(),
                id.parse().unwrap(),
            )
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|(t, id)| format!("{}{id}", ["n", "w", "r", "a"][*t]))
        .collect::<Vec<_>>()
        .join(" ")
}

fn check(test: &str, settings: &str, queries: &[(String, String)]) {
    let mut wrong = Vec::new();
    for (name, db, dir) in databases(test) {
        for (q, want) in queries {
            let got = found(&db, settings, q);
            if got != *want {
                wrong.push(format!("{name}: {q} gives [{got}], not [{want}]"));
            }
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
    assert!(
        wrong.is_empty(),
        "{} wrong answers:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

fn per_id(make: impl Fn(usize, u64) -> Vec<(String, String)>) -> Vec<(String, String)> {
    IDS.iter()
        .enumerate()
        .flat_map(|(i, id)| make(i, *id))
        .collect()
}

fn list(ids: &[u64], prefix: &str, sep: &str) -> String {
    ids.iter()
        .map(|id| format!("{prefix}{id}"))
        .collect::<Vec<_>>()
        .join(sep)
}

#[test]
fn by_id() {
    let mut q = per_id(|_, id| {
        vec![
            (format!("way({id});"), format!("w{id}")),
            (format!("rel({id});"), format!("r{id}")),
            (format!("nwr({id});"), format!("w{id} r{id}")),
            (format!("way(id:5,{id});"), format!("w5 w{id}")),
            (format!("rel(id:{id},5);"), format!("r5 r{id}")),
            (format!("way({id})({id});"), format!("w{id}")),
            (format!("way({id})(5);"), String::new()),
            (
                format!("way({});", id - 1),
                if id == IDS[1] {
                    format!("w{}", IDS[0])
                } else {
                    String::new()
                },
            ),
            (format!("rel({});", id + (1 << 32)), String::new()),
        ]
    });
    let all = list(&IDS, "", ",");
    q.push((format!("way(id:{all});"), list(&IDS, "w", " ")));
    q.push((format!("rel(id:{all});"), list(&IDS, "r", " ")));
    q.push(("way(4294967301);".into(), String::new()));
    check("by-id", "", &q);
}

#[test]
fn by_id_with_other_filters() {
    let q = per_id(|i, id| {
        let near = format!("({0},6.9,{0}.5,7.1)", 10 + i);
        vec![
            (format!("way({id})[building];"), format!("w{id}")),
            (format!("way({id})[highway];"), String::new()),
            (format!("rel({id})[type=site];"), format!("r{id}")),
            (format!("rel({id})[!type];"), String::new()),
            (format!("way({id}){near};"), format!("w{id}")),
            (format!("rel({id}){near};"), format!("r{id}")),
            (format!("way({id})(50,6.9,51,7.1);"), String::new()),
            (format!("way{near};way._({id});"), format!("w{id}")),
            (
                format!("way({id})(around:100,{}.005,7);", 10 + i),
                format!("w{id}"),
            ),
            (format!("way({id})(if:id()=={id});"), format!("w{id}")),
            (
                format!("node({});way(bn)({id});", 10 * i + 1),
                format!("w{id}"),
            ),
        ]
    });
    check("filters", "", &q);
}

#[test]
fn recursion() {
    let q = per_id(|i, id| {
        let n = 10 * i + 1;
        let nodes = format!("n{} n{} n{} n{}", n, n + 1, n + 2, n + 3);
        let up = parent(id);
        vec![
            (format!("way({id});>;"), nodes.clone()),
            (format!("way({id});node(w);"), nodes.clone()),
            (format!("way({id});<;"), format!("r{id}")),
            (format!("way({id});<<;"), format!("r{up} r{id}")),
            (format!("way({id});rel(bw);"), format!("r{id}")),
            (format!("rel({id});>;"), format!("{nodes} w{id}")),
            (format!("rel({id});way(r:outer);"), format!("w{id}")),
            (format!("rel({id});<<;"), format!("r{up} r{id}")),
            (format!("rel({id});rel(br);"), format!("r{up}")),
            (
                format!("rel({up});>>;"),
                format!("{nodes} w{id} r{up} r{id}"),
            ),
            (format!("rel({up});rel(r);"), format!("r{id}")),
            (format!("node({n});<;"), format!("w{id} r{id}")),
            (
                format!("node({n});way(bn);rel(bw);rel(br);"),
                format!("r{up}"),
            ),
        ]
    });
    check("recursion", "", &q);
}

#[test]
fn output_and_closed_ways() {
    for (name, db, dir) in databases("output") {
        for (i, id) in IDS.iter().enumerate() {
            let json = text(
                &db,
                &format!("[out:json];rel({id});out geom;way({id});out meta;"),
            );
            for want in [
                format!("\"type\": \"relation\",\n  \"id\": {id},"),
                format!("\"ref\": {id},"),
                format!("\"type\": \"way\",\n  \"id\": {id},"),
            ] {
                assert!(json.contains(&want), "{name}: {want} is not in {json}");
            }
            let xml = text(
                &db,
                &format!("<osm-script><id-query type=\"way\" ref=\"{id}\"/><print/></osm-script>"),
            );
            assert!(xml.contains(&format!("<way id=\"{id}\">")), "{name}: {xml}");
            assert_eq!(
                found(&db, "", &format!("is_in({}.005,7.005);", 10 + i)),
                format!("w{id}"),
                "{name}"
            );
            assert_eq!(
                found(&db, "", &format!("way({id});map_to_area;")),
                format!("w{id}"),
                "{name}"
            );
            let nodes = (1..=4)
                .map(|k| format!("n{}", 10 * i + k))
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                found(&db, "", &format!("way({id});node(area);")),
                nodes,
                "{name}"
            );
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn past_states() {
    let (db, dir) = fresh("past", true, true);
    let mut gone = String::new();
    for (tag, ids) in [
        (
            "relation",
            IDS.iter()
                .map(|id| parent(*id))
                .chain(IDS)
                .collect::<Vec<_>>(),
        ),
        ("way", IDS.to_vec()),
    ] {
        for id in ids {
            gone +=
                &format!("<{tag} id=\"{id}\" version=\"2\" timestamp=\"2024-01-05T00:00:00Z\"/>\n");
        }
    }
    update(&db, &dir, "delete", &gone, "2024-01-06T00:00:00Z");
    let (before, then) = (
        "[date:\"2024-01-02T12:00:00Z\"]",
        "[date:\"2024-01-04T00:00:00Z\"]",
    );
    let mut wrong = Vec::new();
    let mut expect = |settings: &str, q: String, want: String| {
        let got = found(&db, settings, &q);
        if got != want {
            wrong.push(format!("{settings}{q} gives [{got}], not [{want}]"));
        }
    };
    for (i, id) in IDS.iter().enumerate() {
        let nodes = (1..=4)
            .map(|k| format!("n{}", 10 * i + k))
            .collect::<Vec<_>>()
            .join(" ");
        for settings in ["", before] {
            expect(settings, format!("way({id});"), String::new());
            expect(settings, format!("rel({id});"), String::new());
        }
        expect(then, format!("way({id});"), format!("w{id}"));
        expect(then, format!("rel({id});"), format!("r{id}"));
        expect(
            then,
            format!("way(id:5,{id})[building];"),
            format!("w5 w{id}"),
        );
        expect(
            then,
            format!("way({id})({0},6.9,{0}.5,7.1);", 10 + i),
            format!("w{id}"),
        );
        expect(then, format!("way({id});>;"), nodes.clone());
        expect(
            then,
            format!("way({id});<<;"),
            format!("r{} r{id}", parent(*id)),
        );
        expect(
            then,
            format!("rel({});>>;", parent(*id)),
            format!("{nodes} w{id} r{} r{id}", parent(*id)),
        );
    }
    assert!(
        wrong.is_empty(),
        "{} wrong answers:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    for id in IDS {
        for (kind, tag) in [("way", "way"), ("rel", "relation")] {
            let adiff = text(
                &db,
                &format!("[adiff:\"2024-01-04T00:00:00Z\"];{kind}({id});out ids;"),
            );
            assert!(
                adiff.contains("<action type=\"delete\">")
                    && adiff.contains(&format!("<{tag} id=\"{id}\"")),
                "{adiff}"
            );
        }
        let versions = text(
            &db,
            &format!("[out:csv(ref,refversion;false)];timeline(way,{id});out;"),
        );
        assert!(versions.starts_with(&format!("{id}\t1\n")), "{versions}");
    }
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
