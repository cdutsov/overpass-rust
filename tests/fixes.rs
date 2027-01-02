//! Applying diffs, replication and the checks of the stored ways: cases that went wrong once.

use overpass::geo::Rect;
use overpass::import::{ImportReport, apply_reader, import_file, set_base_timestamp};
use overpass::model::*;
use overpass::replicate::{
    Beating, ReplicateOptions, STALL_LIMIT, STATUS_FILE, backoff, guarded, last_beat, run, stalled,
    step,
};
use overpass::store::codec::{self, Pick};
use overpass::store::{Db, Kind};
use overpass::update::ElemEditor;
use overpass::update::check::{check_ways, repair_ways};
use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn fresh(name: &str) -> (Db, PathBuf) {
    let dir = std::env::temp_dir().join(format!("fix-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = String::from("<osm version=\"0.6\">\n");
    for i in 1..=40u64 {
        s += &format!(
            "<node id=\"{i}\" version=\"1\" lat=\"{:.4}\" lon=\"{:.4}\"/>\n",
            -6.14 + (i % 8) as f64 * 0.001,
            35.93 + (i / 8) as f64 * 0.001
        );
    }
    s += "<way id=\"100\" version=\"1\"><nd ref=\"1\"/><nd ref=\"2\"/><nd ref=\"3\"/><nd ref=\"4\"/><tag k=\"landuse\" v=\"residential\"/></way>\n";
    s += "<way id=\"101\" version=\"1\"><nd ref=\"8\"/><nd ref=\"9\"/><nd ref=\"10\"/></way>\n";
    s += "<relation id=\"200\" version=\"1\"><member type=\"way\" ref=\"100\" role=\"\"/></relation>\n</osm>\n";
    let f = dir.join("in.osm");
    std::fs::write(&f, s).unwrap();
    let db = Db::open(&dir.join("db")).unwrap();
    let mut r = ImportReport::default();
    import_file(&db, &f, &mut r).unwrap();
    set_base_timestamp(&db, Some("2026-11-17T22:00:00Z"), &r).unwrap();
    let mut t = db.write().unwrap();
    t.set_info("replication_sequence", "100").unwrap();
    t.commit().unwrap();
    (db, dir)
}

fn osc(body: &str) -> Vec<u8> {
    format!("<osmChange version=\"0.6\">\n{body}</osmChange>\n").into_bytes()
}

fn apply(db: &Db, b: &[u8]) -> anyhow::Result<ImportReport> {
    let mut t = db.write()?;
    let mut r = ImportReport::default();
    apply_reader(&mut t, BufReader::new(b), &mut r)?;
    t.commit()?;
    Ok(r)
}

fn node(db: &Db, id: Id) -> Option<(Node, Option<Meta>)> {
    let s = db.snapshot().unwrap();
    let m = s.metas(Kind::Node, &[id]).unwrap().pop().map(|x| x.1);
    for (v, want) in s.chunks_with_ids(Kind::Node, &[id]).unwrap() {
        if let Some(n) = codec::decode_nodes(v, Pick::Ids(&want), true)
            .unwrap()
            .pop()
        {
            return Some((n, m));
        }
    }
    None
}

fn way(db: &Db, id: Id) -> Way {
    let s = db.snapshot().unwrap();
    let (v, want) = s.chunks_with_ids(Kind::Way, &[id]).unwrap().pop().unwrap();
    codec::decode_ways(v, Pick::Ids(&want), true)
        .unwrap()
        .pop()
        .unwrap()
}

#[test]
fn bad_element_is_left_out() {
    let (db, _d) = fresh("skip");
    let r = apply(&db, &osc("<modify>\n<node id=\"5\" version=\"2\" lat=\"91\" lon=\"1\"/>\n<node id=\"6\" version=\"2\" lat=\"-6.2\" lon=\"35.8\"/>\n<way id=\"101\" version=\"2\"><nd ref=\"x\"/></way>\n<relation id=\"200\" version=\"2\"><member type=\"area\" ref=\"1\" role=\"\"/></relation>\n</modify>\n<delete>\n<node id=\"7\" version=\"2\"/>\n</delete>\n")).unwrap();
    assert_eq!(r.skipped.len(), 3, "{:?}", r.skipped);
    assert!(r.skipped[0].contains("node 5"), "{:?}", r.skipped);
    assert!((node(&db, 6).unwrap().0.pos.lat() + 6.2).abs() < 1e-7);
    assert!(
        node(&db, 7).is_none(),
        "a delete without lat/lon is applied"
    );
    assert_eq!(
        node(&db, 5).unwrap().1.unwrap().version,
        1,
        "node 5 kept as it was"
    );
}

#[test]
fn incomplete_or_foreign_diff_fails() {
    let (db, _d) = fresh("strict");
    let full = String::from_utf8(osc(
        "<modify>\n<node id=\"6\" version=\"2\" lat=\"-6.2\" lon=\"35.8\"/>\n</modify>\n",
    ))
    .unwrap();
    for (name, b) in [
        ("cut", full[..full.len() - 14].to_string()),
        ("empty", String::new()),
        ("html", "<html><body>error</body></html>".into()),
        (
            "osm",
            "<osm version=\"0.6\"><node id=\"6\" lat=\"1\" lon=\"1\"/></osm>".into(),
        ),
    ] {
        assert!(apply(&db, b.as_bytes()).is_err(), "{name}");
    }
    assert_eq!(node(&db, 6).unwrap().1.unwrap().version, 1);
    assert!(apply(&db, full.as_bytes()).is_ok());
    assert!(
        apply(&db, b"<osmChange version=\"0.6\"/>").is_ok(),
        "an empty diff is a diff"
    );
}

#[test]
fn higher_version_wins_in_one_diff() {
    let (db, _d) = fresh("version");
    apply(&db, &osc("<modify>\n<node id=\"20\" version=\"4\" lat=\"-6.12\" lon=\"35.92\"/>\n<node id=\"20\" version=\"3\" lat=\"-6.11\" lon=\"35.91\"/>\n</modify>\n")).unwrap();
    assert_eq!(node(&db, 20).unwrap().1.unwrap().version, 4);
    apply(&db, &osc("<modify>\n<node id=\"21\" version=\"2\" lat=\"-6.12\" lon=\"35.92\"/>\n<node id=\"21\" version=\"3\" lat=\"-6.11\" lon=\"35.91\"/>\n</modify>\n")).unwrap();
    assert_eq!(node(&db, 21).unwrap().1.unwrap().version, 3);
}

#[test]
fn check_and_repair_ways() {
    let (db, _d) = fresh("check");
    assert!(check_ways(&db, 0, 1).unwrap().1.is_empty());
    // a stale box, a wrong missing flag
    for (id, bbox, missing) in [
        (
            100u64,
            Some(Rect {
                y0: 1_000_000_000,
                x0: 3_000_000_000,
                y1: 1_000_000_100,
                x1: 3_000_000_100,
            }),
            false,
        ),
        (101, None, true),
    ] {
        let mut w = way(&db, id);
        if let Some(b) = bbox {
            w.bbox = b;
        }
        w.missing = missing;
        let s = db.snapshot().unwrap();
        let cell = s.cells_of(Kind::Way, &[id]).unwrap()[0].1;
        drop(s);
        let mut t = db.write().unwrap();
        let mut ed: ElemEditor<Way> = ElemEditor::new();
        let (_, m) = ed.remove(&mut t, cell, id).unwrap().unwrap();
        ed.insert(&mut t, w, m).unwrap();
        ed.flush(&mut t).unwrap();
        t.commit().unwrap();
    }
    let (n, p) = check_ways(&db, 0, 1).unwrap();
    assert_eq!(n, 2);
    assert_eq!(p.len(), 2, "{p:?}");
    let ids: Vec<u64> = p.iter().map(|x| x.way).collect();
    repair_ways(&db, &ids).unwrap();
    assert!(check_ways(&db, 0, 1).unwrap().1.is_empty());
    assert!(!way(&db, 101).missing);
    // the sample mode reads some buckets
    assert_eq!(check_ways(&db, 3, 7).unwrap().0, 2);
}

#[test]
fn panic_becomes_an_error() {
    let r: anyhow::Result<()> = guarded(|| panic!("boom"));
    assert!(format!("{:#}", r.unwrap_err()).contains("boom"));
    assert_eq!(backoff(Duration::from_secs(30), 1), Duration::from_secs(30));
    assert_eq!(
        backoff(Duration::from_secs(30), 3),
        Duration::from_secs(120)
    );
    assert_eq!(
        backoff(Duration::from_secs(30), 50),
        Duration::from_secs(600)
    );
}

// --- the replication loop against a local feed

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

fn feed() -> (String, Files) {
    let files: Files = Arc::new(Mutex::new(HashMap::new()));
    let f = files.clone();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let path = String::from_utf8_lossy(&buf[..n])
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let _ = match f.lock().unwrap().get(&path).cloned() {
                Some(b) => write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    b.len()
                )
                .and_then(|_| s.write_all(&b)),
                None => s.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            };
        }
    });
    (format!("http://{addr}/minute"), files)
}

fn gz(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

fn status(dir: &std::path::Path) -> HashMap<String, String> {
    std::fs::read_to_string(dir.join(STATUS_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let t = std::time::Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn loop_keeps_progress_counts_failures_and_recovers() {
    let (url, files) = feed();
    let (db, dir) = fresh("loop");
    let db = Arc::new(db);
    let put = |seq: u64, ext: &str, b: Vec<u8>| {
        files
            .lock()
            .unwrap()
            .insert(format!("/minute/000/000/{seq:03}.{ext}"), b);
    };
    let st = |seq: u64| {
        format!(
            "sequenceNumber={seq}\ntimestamp=2026-11-17T22\\:{:02}\\:00Z\n",
            seq - 100
        )
        .into_bytes()
    };
    let good = |id: u64| {
        gz(&osc(&format!(
            "<modify>\n<node id=\"{id}\" version=\"2\" lat=\"-6.2\" lon=\"35.8\"/>\n</modify>\n"
        )))
    };
    put(101, "osc.gz", good(11));
    put(102, "osc.gz", gz(b"<osmChange version=\"0.6\">\n<modify>\n<node id=\"12\" version=\"2\" lat=\"-6.2\" lon=\"35.8\"/>\n"));
    put(103, "osc.gz", good(13));
    put(103, "state.txt", st(103));
    // no state files for 101 and 102: only the state of the last diff of a batch is read
    files
        .lock()
        .unwrap()
        .insert("/minute/state.txt".into(), st(103));
    let opts = ReplicateOptions {
        url: Some(url.clone()),
        sequence: None,
        once: false,
        interval: Duration::from_millis(50),
        batch: 60,
        timeout: Duration::from_secs(10),
    };
    let db2 = db.clone();
    std::thread::spawn(move || {
        let _ = run(&db2, &opts);
    });
    let seq = |db: &Db| {
        db.snapshot()
            .unwrap()
            .info("replication_sequence")
            .unwrap()
            .unwrap_or_default()
    };
    assert!(
        wait_for(10, || status(&dir.join("db"))
            .get("failures")
            .is_some_and(|f| f.parse::<u32>().unwrap_or(0) >= 3)),
        "{:?}",
        status(&dir.join("db"))
    );
    let s = status(&dir.join("db"));
    assert_eq!(seq(&db), "101", "the diff before the failing one is kept");
    assert!(
        s["error"].contains("sequence 102") && s["error"].contains("</osmChange>"),
        "{s:?}"
    );
    // the feed serves the whole file again
    put(102, "osc.gz", good(12));
    put(102, "state.txt", st(102));
    assert!(
        wait_for(10, || seq(&db) == "103"),
        "{:?}",
        status(&dir.join("db"))
    );
    assert!(wait_for(5, || status(&dir.join("db"))
        .get("failures")
        .is_some_and(|f| f == "0")));
    assert_eq!(node(&db, 12).unwrap().1.unwrap().version, 2);
}

/// A feed of one diff a minute, `seqs`, with sequence 100 at 22:00. Diff `n` makes version `n` of node 30.
fn minutes(files: &Files, seqs: impl Iterator<Item = u64>) {
    let mut f = files.lock().unwrap();
    for seq in seqs {
        let at = format_timestamp(
            parse_timestamp("2026-11-17T22:00:00Z").unwrap() + 60 * (seq as i64 - 100),
        );
        let state = format!(
            "sequenceNumber={seq}\ntimestamp={}\n",
            at.replace(':', "\\:")
        )
        .into_bytes();
        let path = format!("/minute/000/{:03}/{:03}", seq / 1000, seq % 1000);
        f.insert(format!("{path}.osc.gz"), gz(&osc(&format!("<modify>\n<node id=\"30\" version=\"{seq}\" lat=\"-6.2\" lon=\"35.8\"/>\n</modify>\n"))));
        f.insert(format!("{path}.state.txt"), state.clone());
        f.insert("/minute/state.txt".into(), state);
    }
}

fn once(url: &str) -> ReplicateOptions {
    ReplicateOptions {
        url: Some(url.into()),
        sequence: None,
        once: true,
        interval: Duration::from_millis(50),
        batch: 1,
        timeout: Duration::from_secs(10),
    }
}

/// With a feed other than the recorded one, the diffs start an hour before the data timestamp, 22:00.
#[test]
fn another_feed_starts_from_the_data_timestamp() {
    for (name, seqs, missing, first) in [
        ("whole", 1..=400, None, 41),
        ("begins-later", 30..=400, None, 41),
        ("one-old-state-missing", 1..=400, Some(39), 41),
        ("ends-soon", 1..=45, None, 41),
    ] {
        let (url, files) = feed();
        let (db, dir) = fresh(name);
        let mut t = db.write().unwrap();
        t.set_info("replication_url", "http://127.0.0.1:1/another")
            .unwrap();
        t.commit().unwrap();
        minutes(&files, seqs);
        if let Some(seq) = missing {
            files
                .lock()
                .unwrap()
                .remove(&format!("/minute/000/000/{seq:03}.state.txt"));
        }
        assert_eq!(step(&db, &once(&url)).unwrap(), 1, "{name}");
        assert_eq!(node(&db, 30).unwrap().1.unwrap().version, first, "{name}");
        let s = db.snapshot().unwrap();
        assert_eq!(
            s.info("replication_sequence").unwrap(),
            Some(first.to_string()),
            "{name}"
        );
        assert_eq!(s.info("replication_url").unwrap(), Some(url), "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn failed_batch_keeps_the_previous_sequence_and_data() {
    let (url, files) = feed();
    let (db, dir) = fresh("batch-rollback");
    minutes(&files, 101..=102);
    files
        .lock()
        .unwrap()
        .insert("/minute/000/000/102.osc.gz".into(), gz(b"<osmChange>"));
    let opts = ReplicateOptions {
        batch: 2,
        ..once(&url)
    };
    let err = step(&db, &opts).unwrap_err();
    assert!(err.to_string().contains("sequence 102"), "{err:#}");
    assert_eq!(
        db.snapshot()
            .unwrap()
            .info("replication_sequence")
            .unwrap()
            .as_deref(),
        Some("100")
    );
    assert_eq!(node(&db, 30).unwrap().1.unwrap().version, 1);
    minutes(&files, 102..=102);
    assert_eq!(step(&db, &opts).unwrap(), 2);
    assert_eq!(node(&db, 30).unwrap().1.unwrap().version, 102);
    assert_eq!(step(&db, &opts).unwrap(), 0);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A batch ends at 256 MB of downloads. That is not the end of the feed.
#[test]
fn replicate_once_goes_on_after_a_batch_of_large_diffs() {
    let (url, files) = feed();
    let (db, dir) = fresh("large-diffs");
    minutes(&files, 101..=103);
    let blank = " ".repeat(1 << 20) + "<!-- -->";
    let mut large = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
    large.write_all(&osc(&blank.repeat(256))).unwrap();
    files
        .lock()
        .unwrap()
        .insert("/minute/000/000/101.osc.gz".into(), large.finish().unwrap());
    let opts = ReplicateOptions {
        batch: 60,
        timeout: Duration::from_secs(60),
        ..once(&url)
    };
    run(&db, &opts).unwrap();
    assert_eq!(
        db.snapshot()
            .unwrap()
            .info("replication_sequence")
            .unwrap()
            .as_deref(),
        Some("103")
    );
    assert_eq!(node(&db, 30).unwrap().1.unwrap().version, 103);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replicate_once_from_a_given_sequence() {
    let (url, files) = feed();
    let (db, dir) = fresh("command");
    drop(db);
    minutes(&files, 1..=205);
    let bad = "<modify>\n<node id=\"31\" version=\"2\" lat=\"97\" lon=\"35.8\"/>\n<node id=\"32\" version=\"2\" lat=\"-6.2\" lon=\"35.8\"/>\n</modify>\n";
    files
        .lock()
        .unwrap()
        .insert("/minute/000/000/203.osc.gz".into(), gz(&osc(bad)));
    let replicate = |args: &[&str]| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_overpass"))
            .arg("--db")
            .arg(dir.join("db"))
            .args(["replicate", "--once"])
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };
    let (ok, err) = replicate(&[]);
    assert!(
        !ok && err.contains("no replication URL: pass --url"),
        "{err}"
    );
    let (ok, err) = replicate(&["--url", &url, "--sequence", "200", "--batch", "2"]);
    assert!(ok, "{err}");
    let db = Db::open(&dir.join("db")).unwrap();
    let info = |k: &str| db.snapshot().unwrap().info(k).unwrap().unwrap_or_default();
    assert_eq!(
        (
            info("replication_sequence").as_str(),
            info("replication_url"),
            info("osm_base").as_str()
        ),
        ("205", url.clone(), "2026-11-17T23:45:00Z")
    );
    assert_eq!(
        (
            node(&db, 30).unwrap().1.unwrap().version,
            node(&db, 32).unwrap().1.unwrap().version
        ),
        (205, 2)
    );
    // the node with a wrong latitude keeps its old version
    assert_eq!(node(&db, 31).unwrap().1.unwrap().version, 1);
    assert_eq!(info("replicate_skipped"), "1");
    assert!(
        info("replicate_last_skipped").starts_with("sequence 203: ")
            && info("replicate_last_skipped").contains("31"),
        "{}",
        info("replicate_last_skipped")
    );
    assert_eq!(status(&dir.join("db"))["skipped"], "1");

    let e = run(
        &db,
        &ReplicateOptions {
            sequence: Some(300),
            ..once(&url)
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("is at sequence 205, behind the database (300)"),
        "{e}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `replicate` builds all areas of a database without them, then those that a
/// diff changes, in the transaction of the diff.
#[test]
fn areas_follow_the_diffs() {
    let (url, files) = feed();
    let (db, _d) = fresh("areas");
    apply(&db, &osc("<modify>\n<way id=\"100\" version=\"2\"><nd ref=\"1\"/><nd ref=\"2\"/><nd ref=\"10\"/><nd ref=\"9\"/><nd ref=\"1\"/></way>\n<relation id=\"200\" version=\"2\"><member type=\"way\" ref=\"100\" role=\"\"/><tag k=\"postal_code\" v=\"1\"/></relation>\n</modify>\n")).unwrap();
    let put = |seq: u64, id: u64, lat: &str, lon: &str| {
        let mut f = files.lock().unwrap();
        let st = format!(
            "sequenceNumber={seq}\ntimestamp=2026-11-17T22\\:{:02}\\:00Z\n",
            seq - 100
        )
        .into_bytes();
        f.insert(format!("/minute/000/000/{seq:03}.osc.gz"), gz(&osc(&format!("<modify>\n<node id=\"{id}\" version=\"2\" lat=\"{lat}\" lon=\"{lon}\"/>\n</modify>\n"))));
        f.insert(format!("/minute/000/000/{seq:03}.state.txt"), st.clone());
        f.insert("/minute/state.txt".into(), st);
    };
    let in_area = |lat: &str| {
        let p = overpass::exec::run(
            &db,
            &format!("[out:csv(::id;false)];is_in({lat},35.9305);out ids;"),
            Vec::new(),
            &Default::default(),
        )
        .map_err(|(_, e)| e)
        .unwrap();
        String::from_utf8(p.w)
            .unwrap()
            .lines()
            .any(|id| id == "3600000200")
    };
    let commits = || {
        db.snapshot()
            .unwrap()
            .info("commits")
            .unwrap()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let opts = ReplicateOptions {
        url: Some(url),
        sequence: None,
        once: true,
        interval: Duration::from_millis(50),
        batch: 60,
        timeout: Duration::from_secs(10),
    };
    put(101, 30, "-6.2", "35.8");
    assert!(!in_area("-6.1385"));
    assert_eq!(step(&db, &opts).unwrap(), 1);
    assert_eq!(
        (in_area("-6.1385"), in_area("-6.145")),
        (true, false),
        "the first run builds all areas"
    );
    put(102, 1, "-6.16", "35.93");
    let before = commits();
    assert_eq!(step(&db, &opts).unwrap(), 1);
    assert!(in_area("-6.145"), "a corner of the area moved");
    assert_eq!(commits() - before, 1, "one transaction");
    let s = db.snapshot().unwrap();
    assert_eq!(s.info("area_base").unwrap(), s.info("osm_base").unwrap());
}

#[test]
fn one_command_changes_the_data_at_a_time() {
    let (db, _d) = fresh("lock");
    let lock = Db::lock_updates(db.path()).unwrap();
    assert!(format!("{:#}", Db::lock_updates(db.path()).unwrap_err()).contains("another command"));
    drop(lock);
    Db::lock_updates(db.path()).unwrap();
}

#[test]
fn a_running_import_is_not_reported_as_unfinished() {
    let (db, _d) = fresh("import-mark");
    let mut txn = db.write().unwrap();
    txn.set_info(overpass::store::IMPORT_RUNNING, "1").unwrap();
    txn.commit().unwrap();
    let path = db.path().to_path_buf();
    drop(db);
    let message = || format!("{:#}", Db::open_read(&path, 8, 0).err().unwrap());
    let lock = Db::lock_updates(&path).unwrap();
    assert!(message().contains("is running"), "{}", message());
    drop(lock);
    assert!(message().contains("did not finish"), "{}", message());
}

/// A feed that answers state files (sequence 101) and stalls on diffs: with
/// `trickle` it sends the headers and then a byte a second, so that only the
/// time limit of the whole request ends it; else it sends nothing.
fn stalling_feed(trickle: bool) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let path = String::from_utf8_lossy(&buf[..n])
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                if path.ends_with("state.txt") {
                    let st = b"sequenceNumber=101\ntimestamp=2026-11-17T22\\:01\\:00Z\n";
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        st.len()
                    )
                    .and_then(|_| s.write_all(st));
                    return;
                }
                if trickle {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n",
                    );
                    for _ in 0..60 {
                        std::thread::sleep(Duration::from_secs(1));
                        if s.write_all(b"x").is_err() {
                            return;
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_secs(60));
                }
            });
        }
    });
    format!("http://{addr}/minute")
}

#[test]
fn stalled_download_fails_within_the_timeout() {
    for trickle in [false, true] {
        let (db, _) = fresh(&format!("stall-{trickle}"));
        let opts = ReplicateOptions {
            url: Some(stalling_feed(trickle)),
            sequence: None,
            once: true,
            interval: Duration::from_millis(50),
            batch: 60,
            timeout: Duration::from_secs(3),
        };
        let t = std::time::Instant::now();
        let r = step(&db, &opts);
        assert!(r.is_err(), "trickle {trickle}: {r:?}");
        assert!(
            t.elapsed() < Duration::from_secs(8),
            "trickle {trickle}: took {:?}",
            t.elapsed()
        );
        assert_eq!(
            db.snapshot()
                .unwrap()
                .info("replication_sequence")
                .unwrap()
                .as_deref(),
            Some("100")
        );
    }
}

/// A daily diff takes longer to apply than the watchdog limit on a slow
/// host: reading it must count as progress, not only a finished diff.
#[test]
fn reading_a_diff_is_progress() {
    struct Slow(usize);
    impl std::io::Read for Slow {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Ok(0);
            }
            self.0 -= 1;
            std::thread::sleep(Duration::from_millis(600));
            buf[0] = b'x';
            Ok(1)
        }
    }
    let mut out = Vec::new();
    let mut r = Beating(Slow(3));
    let mut last = 0;
    for _ in 0..4 {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let mut b = [0u8; 8];
        let n = std::io::Read::read(&mut r, &mut b).unwrap();
        out.extend_from_slice(&b[..n]);
        assert!(last_beat() >= before, "each read marks progress");
        assert!(last_beat() >= last);
        last = last_beat();
    }
    assert_eq!(out, b"xxx");
}

#[test]
fn watchdog_limit() {
    assert!(!stalled(0, 10_000, STALL_LIMIT), "before the first beat");
    assert!(!stalled(10_000, 10_900, STALL_LIMIT));
    assert!(stalled(10_000, 10_901, STALL_LIMIT));
    // the loop waits up to 10 minutes after failures: that is no stall
    assert!(backoff(Duration::from_secs(30), 99) < STALL_LIMIT);
}
