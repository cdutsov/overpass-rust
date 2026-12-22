//! The HTTP server with clients that read slowly or stop reading (spool.rs).

use overpass::import::{ImportReport, import_file, set_base_timestamp};
use overpass::server::{ServerConfig, router};
use overpass::store::Db;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The tests time their server: one at a time, also on a machine with few cores.
static ONE: Mutex<()> = Mutex::new(());

/// A database whose `out meta` answer is about 35 MB: more than the socket
/// buffers of a loopback connection hold, so the server sees a slow client.
fn big_db(name: &str) -> (Arc<Db>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("server-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pad = "x".repeat(500);
    let mut s = String::from("<osm version=\"0.6\">\n");
    for i in 1..=60_000u64 {
        s += &format!(
            "<node id=\"{i}\" version=\"1\" timestamp=\"2026-11-01T00:00:00Z\" changeset=\"1\" uid=\"7\" user=\"u\" lat=\"{:.5}\" lon=\"{:.5}\"><tag k=\"note\" v=\"{pad}\"/></node>\n",
            47.0 + (i % 300) as f64 * 0.0001,
            8.0 + (i / 300) as f64 * 0.0001
        );
    }
    s += "</osm>\n";
    let f = dir.join("in.osm");
    std::fs::write(&f, s).unwrap();
    let db = Db::open(&dir.join("db")).unwrap();
    let mut r = ImportReport::default();
    import_file(&db, &f, &mut r).unwrap();
    set_base_timestamp(&db, Some("2026-11-18T12:00:00Z"), &r).unwrap();
    (Arc::new(db), dir)
}

fn start(db: Arc<Db>, cfg: ServerConfig) -> SocketAddr {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(l.local_addr().unwrap()).unwrap();
            axum::serve(l, router(db, cfg)).await.unwrap();
        });
    });
    rx.recv().unwrap()
}

const QUERY: &str = "[timeout:2];node(46,7,48,9);out meta;";

fn post(addr: SocketAddr, query: &str) -> TcpStream {
    let body = format!("data={}", form_encode(query));
    let mut c = TcpStream::connect(addr).unwrap();
    write!(c, "POST /api/interpreter HTTP/1.0\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    c
}

fn form_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The body of an HTTP/1.0 answer.
fn body(answer: Vec<u8>) -> String {
    let s = String::from_utf8(answer).unwrap();
    let (head, body) = s.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.0 200") || head.starts_with("HTTP/1.1 200"), "{head}");
    body.to_string()
}

fn free_slots(addr: SocketAddr) -> usize {
    let mut c = TcpStream::connect(addr).unwrap();
    write!(c, "GET /api/status HTTP/1.0\r\n\r\n").unwrap();
    let mut s = String::new();
    c.read_to_string(&mut s).unwrap();
    let line = s.lines().find(|l| l.ends_with("slots available now.")).unwrap();
    line.split(' ').next().unwrap().parse().unwrap()
}

/// Reads a little, then waits, a few times; then the rest.
fn read_slowly(c: &mut TcpStream, pause: Duration, rounds: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0; 64 << 10];
    for _ in 0..rounds {
        let n = c.read(&mut buf).unwrap();
        out.extend_from_slice(&buf[..n]);
        std::thread::sleep(pause);
    }
    let _ = c.read_to_end(&mut out);
    out
}

#[test]
fn slow_client_gets_the_whole_answer_and_does_not_hold_the_query() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("slow");
    let addr = start(db, ServerConfig { max_concurrent: 2, ..Default::default() });

    // a client that reads fast: the reference answer
    let mut fast = Vec::new();
    post(addr, QUERY).read_to_end(&mut fast).unwrap();
    let fast = body(fast);
    assert!(fast.len() > 30 << 20, "answer of {} bytes", fast.len());
    assert!(fast.trim_end().ends_with("</osm>") && !fast.contains("runtime error"));

    // a client that pauses: 4 s in all, beyond the [timeout:2] of the query
    let mut c = post(addr, QUERY);
    std::thread::sleep(Duration::from_millis(2500));
    // the query has finished and given its slot back, although the client has read nothing
    assert_eq!(free_slots(addr), 2);
    let slow = body(read_slowly(&mut c, Duration::from_millis(300), 5));
    assert!(!slow.contains("runtime error"), "{}", &slow[slow.len().saturating_sub(300)..]);
    assert_eq!(slow.len(), fast.len());
    assert!(slow == fast);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stalled_client_loses_the_answer() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("stall");
    let cfg = ServerConfig { max_concurrent: 2, client_stall: Duration::from_secs(2), ..Default::default() };
    let addr = start(db, cfg);
    let mut c = post(addr, QUERY);
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(free_slots(addr), 2);
    let mut out = Vec::new();
    let _ = c.read_to_end(&mut out);
    let s = String::from_utf8_lossy(&out);
    assert!(!s.trim_end().ends_with("</osm>"), "the answer must not look complete ({} bytes)", out.len());
    assert!(t.elapsed() < Duration::from_secs(30));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_spool_the_query_waits_for_the_client() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // --spool-max 0: the old behaviour, the time spent waiting counts against [timeout:]
    let (db, dir) = big_db("nospool");
    let addr = start(db, ServerConfig { max_concurrent: 2, spool_max: 0, ..Default::default() });
    let mut c = post(addr, QUERY);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(free_slots(addr), 1, "the query still holds its slot");
    let out = read_slowly(&mut c, Duration::from_millis(100), 3);
    let s = String::from_utf8_lossy(&out);
    assert!(s.contains("runtime error: Query timed out"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn query_that_gives_up_on_its_client_does_not_end_the_answer_regularly() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // without a spool, a client that reads nothing until the query thread stops waiting
    // for it ([timeout:1] and 1 s more), then reads what there is
    let (db, dir) = big_db("giveup");
    let cfg = ServerConfig { max_concurrent: 2, spool_max: 0, client_grace: Duration::from_secs(1), ..Default::default() };
    let addr = start(db, cfg);
    let body = format!("data={}", form_encode("[timeout:1];node(46,7,48,9);out meta;"));
    let mut c = TcpStream::connect(addr).unwrap();
    write!(c, "POST /api/interpreter HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(free_slots(addr), 2, "the query thread has given up");
    let mut out = Vec::new();
    let _ = c.read_to_end(&mut out);
    let s = String::from_utf8_lossy(&out);
    assert!(s.to_ascii_lowercase().contains("transfer-encoding: chunked"), "{}", &s[..s.len().min(300)]);
    assert!(out.len() > 1 << 20 && !s.contains("</osm>"), "{} bytes", out.len());
    // the last chunk of a complete chunked body
    assert!(!s.ends_with("\r\n0\r\n\r\n"), "a cut answer ({} bytes) ends like a complete one", out.len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_that_goes_away_stops_its_query() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("gone");
    let addr = start(db, ServerConfig { max_concurrent: 2, ..Default::default() });
    // a query that computes for minutes before its first output
    let c = post(addr, "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(free_slots(addr), 1, "the query runs");
    drop(c);
    let t = Instant::now();
    while free_slots(addr) != 2 {
        assert!(t.elapsed() < Duration::from_secs(10), "the query of a client that went away still holds its slot");
        std::thread::sleep(Duration::from_millis(100));
    }
    // also while it waits for a slot: two queries take the slots, a third waits and goes away
    let a = post(addr, "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;");
    let b = post(addr, "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;");
    std::thread::sleep(Duration::from_millis(500));
    let waiting = post(addr, "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;");
    std::thread::sleep(Duration::from_millis(500));
    drop(waiting);
    std::thread::sleep(Duration::from_millis(500));
    drop(a);
    drop(b);
    let t = Instant::now();
    while free_slots(addr) != 2 {
        assert!(t.elapsed() < Duration::from_secs(10), "a query whose client went away while it waited for a slot runs");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(free_slots(addr), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn post_with_a_query_string_runs_its_body() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("postqs");
    let addr = start(db, ServerConfig::default());
    let ask = |path: &str, body: &str| {
        let mut c = TcpStream::connect(addr).unwrap();
        write!(c, "POST {path} HTTP/1.0\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut s = String::new();
        c.read_to_string(&mut s).unwrap();
        s
    };
    let body = format!("data={}", form_encode("[out:json];node(1);out ids;"));
    let plain = ask("/api/interpreter", &body);
    assert!(plain.starts_with("HTTP/1.0 200") && plain.contains("\"id\": 1"), "{plain}");
    // the C++ server reads the body of a POST and not its query string
    for path in ["/api/interpreter?x=1", "/api/interpreter?data=out%3Bfoo", "/api/interpreter?"] {
        let a = ask(path, &body);
        assert!(a.starts_with("HTTP/1.0 200") && a.contains("\"id\": 1"), "{path}: {}", &a[..a.len().min(600)]);
    }
    // without a body, the query of the query string runs
    let a = ask("/api/interpreter?data=%5Bout%3Ajson%5D%3Bnode(1)%3Bout%20ids%3B", "");
    assert!(a.starts_with("HTTP/1.0 200") && a.contains("\"id\": 1"), "{}", &a[..a.len().min(600)]);
    let _ = std::fs::remove_dir_all(&dir);
}
