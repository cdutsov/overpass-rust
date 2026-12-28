//! Ways along the edge of a box (GitHub issue #5): the box tests of C++
//! 0.7.62.4 and later take a way whose stored latitude, read back as a
//! double, lies a hair outside the edge (0.1 reads back as
//! 0.09999999999999432).

use overpass::exec::{RunOptions, run};
use overpass::geo::{ilat, lat_of};
use overpass::import::{ImportReport, import_file, set_base_timestamp};
use overpass::store::Db;
use std::path::PathBuf;

/// A one-decimal latitude north of 10 that reads back above its value.
fn above() -> f64 {
    (100..900)
        .map(|i| i as f64 / 10.0)
        .find(|&l| lat_of(ilat(l)) > l)
        .unwrap()
}

/// Way 10 along latitude 0.1 (reads back below) from lon 0 to 1; way 11 the
/// same along `above()`; way 12 one grid unit south of way 10; relation 20
/// with way 10; way 13 along latitude 0.1 across the antimeridian.
fn fresh() -> (Db, PathBuf) {
    let dir = std::env::temp_dir().join(format!("box-edges-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = above();
    let nodes = [
        (1, 0.1, 0.0),
        (2, 0.1, 1.0),
        (3, a, 0.0),
        (4, a, 1.0),
        (5, 0.0999999, 0.0),
        (6, 0.0999999, 1.0),
        (7, 0.1, 179.0),
        (8, 0.1, -179.0),
    ];
    let mut s = String::from("<osm version=\"0.6\">\n");
    for (id, lat, lon) in nodes {
        s += &format!(
            "<node id=\"{id}\" version=\"1\" lat=\"{lat:.7}\" lon=\"{lon:.7}\" timestamp=\"2024-01-01T00:00:00Z\"/>\n"
        );
    }
    for (id, a, b) in [(10, 1, 2), (11, 3, 4), (12, 5, 6), (13, 7, 8)] {
        s += &format!(
            "<way id=\"{id}\" version=\"1\" timestamp=\"2024-01-01T00:00:00Z\"><nd ref=\"{a}\"/><nd ref=\"{b}\"/></way>\n"
        );
    }
    s += "<relation id=\"20\" version=\"1\" timestamp=\"2024-01-01T00:00:00Z\"><member type=\"way\" ref=\"10\" role=\"\"/></relation>\n</osm>\n";
    let f = dir.join("in.osm");
    std::fs::write(&f, s).unwrap();
    let db = Db::open(&dir.join("db")).unwrap();
    let mut r = ImportReport::default();
    import_file(&db, &f, &mut r).unwrap();
    set_base_timestamp(&db, Some("2024-01-02T00:00:00Z"), &r).unwrap();
    (db, dir)
}

fn ids(db: &Db, q: &str) -> Vec<String> {
    // settings go together: [out:csv(...)][bbox:...];
    let sep = if q.starts_with('[') { "" } else { ";" };
    let p = run(
        db,
        &format!("[out:csv(::type,::id;false)]{sep}{q}"),
        Vec::new(),
        &RunOptions::default(),
    )
    .unwrap_or_else(|(_, e)| panic!("{q}: {e}"));
    let out = String::from_utf8(p.w).unwrap();
    let mut v: Vec<String> = out
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.replace('\t', " "))
        .collect();
    v.sort();
    v
}

#[test]
fn ways_along_box_edges() {
    let (db, dir) = fresh();
    let a = above();
    // the query of the issue: south edge
    assert_eq!(ids(&db, "way(0.1,0.4,0.2,0.6);out ids;"), ["way 10"]);
    assert_eq!(ids(&db, "[bbox:0.1,0.4,0.2,0.6];way;out ids;"), ["way 10"]);
    // north edge
    assert_eq!(
        ids(&db, "way(0.0,0.4,0.1,0.6);out ids;"),
        ["way 10", "way 12"]
    );
    assert_eq!(
        ids(&db, &format!("way({},0.4,{a},0.6);out ids;", a - 0.1)),
        ["way 11"]
    );
    assert_eq!(
        ids(&db, &format!("way({a},0.4,{},0.6);out ids;", a + 0.1)),
        ["way 11"]
    );
    // one grid unit off the edge stays outside; a box of zero height on the way
    assert_eq!(
        ids(&db, "way(0.1000001,0.4,0.2,0.6);out ids;"),
        Vec::<String>::new()
    );
    assert_eq!(ids(&db, "way(0.1,0.4,0.1,0.6);out ids;"), ["way 10"]);
    // a relation through its member way
    assert_eq!(ids(&db, "rel(0.1,0.4,0.2,0.6);out ids;"), ["relation 20"]);
    // across the antimeridian
    assert_eq!(ids(&db, "way(0.1,179.5,0.2,-179.5);out ids;"), ["way 13"]);
    // out geom with a box keeps both ends of the segment along the edge
    let p = run(
        &db,
        "[out:json];way(10);out geom(0.1,0.4,0.2,0.6);",
        Vec::new(),
        &RunOptions::default(),
    )
    .unwrap_or_else(|(_, e)| panic!("{e}"));
    let out = String::from_utf8(p.w).unwrap();
    assert!(
        out.contains("\"lon\": 0.0000000") && out.contains("\"lon\": 1.0000000"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
