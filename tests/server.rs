//! The HTTP server: clients that read slowly or stop reading (spool.rs), and PBF answers.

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
            "<node id=\"{i}\" version=\"1\" timestamp=\"2026-11-01T00:00:00Z\" changeset=\"{}\" uid=\"7\" user=\"u\" lat=\"{:.5}\" lon=\"{:.5}\"><tag k=\"note\" v=\"{pad}\"/></node>\n",
            // does not compress well
            i.pow(3) % 169_999_999,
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
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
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
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The body of an HTTP/1.0 answer.
fn body(answer: Vec<u8>) -> String {
    let s = String::from_utf8(answer).unwrap();
    let (head, body) = s.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.0 200") || head.starts_with("HTTP/1.1 200"),
        "{head}"
    );
    body.to_string()
}

fn free_slots(addr: SocketAddr) -> usize {
    let mut c = TcpStream::connect(addr).unwrap();
    write!(c, "GET /api/status HTTP/1.0\r\n\r\n").unwrap();
    let mut s = String::new();
    c.read_to_string(&mut s).unwrap();
    let line = s
        .lines()
        .find(|l| l.ends_with("slots available now."))
        .unwrap();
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
    let addr = start(
        db,
        ServerConfig {
            max_concurrent: 2,
            ..Default::default()
        },
    );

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
    assert!(
        !slow.contains("runtime error"),
        "{}",
        &slow[slow.len().saturating_sub(300)..]
    );
    assert_eq!(slow.len(), fast.len());
    assert!(slow == fast);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stalled_client_loses_the_answer() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("stall");
    let cfg = ServerConfig {
        max_concurrent: 2,
        client_stall: Duration::from_secs(2),
        ..Default::default()
    };
    let addr = start(db, cfg);
    let mut c = post(addr, QUERY);
    let t = Instant::now();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(free_slots(addr), 2);
    let mut out = Vec::new();
    let _ = c.read_to_end(&mut out);
    let s = String::from_utf8_lossy(&out);
    assert!(
        !s.trim_end().ends_with("</osm>"),
        "the answer must not look complete ({} bytes)",
        out.len()
    );
    assert!(t.elapsed() < Duration::from_secs(30));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_spool_the_query_waits_for_the_client() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    // --spool-max 0: the old behaviour, the time spent waiting counts against [timeout:]
    let (db, dir) = big_db("nospool");
    let addr = start(
        db,
        ServerConfig {
            max_concurrent: 2,
            spool_max: 0,
            ..Default::default()
        },
    );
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
    let cfg = ServerConfig {
        max_concurrent: 2,
        spool_max: 0,
        client_grace: Duration::from_secs(1),
        ..Default::default()
    };
    let addr = start(db, cfg);
    let body = format!(
        "data={}",
        form_encode("[timeout:1];node(46,7,48,9);out meta;")
    );
    let mut c = TcpStream::connect(addr).unwrap();
    write!(c, "POST /api/interpreter HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(free_slots(addr), 2, "the query thread has given up");
    let mut out = Vec::new();
    let _ = c.read_to_end(&mut out);
    let s = String::from_utf8_lossy(&out);
    assert!(
        s.to_ascii_lowercase()
            .contains("transfer-encoding: chunked"),
        "{}",
        &s[..s.len().min(300)]
    );
    assert!(
        out.len() > 1 << 20 && !s.contains("</osm>"),
        "{} bytes",
        out.len()
    );
    // the last chunk of a complete chunked body
    assert!(
        !s.ends_with("\r\n0\r\n\r\n"),
        "a cut answer ({} bytes) ends like a complete one",
        out.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_that_goes_away_stops_its_query() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("gone");
    let addr = start(
        db,
        ServerConfig {
            max_concurrent: 2,
            ..Default::default()
        },
    );
    // a query that computes for minutes before its first output
    let c = post(
        addr,
        "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;",
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(free_slots(addr), 1, "the query runs");
    drop(c);
    let t = Instant::now();
    while free_slots(addr) != 2 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the query of a client that went away still holds its slot"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // also while it waits for a slot: two queries take the slots, a third waits and goes away
    let a = post(
        addr,
        "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;",
    );
    let b = post(
        addr,
        "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;",
    );
    std::thread::sleep(Duration::from_millis(500));
    let waiting = post(
        addr,
        "[timeout:120];node(46,7,48,9);foreach{node(around:5000);}out count;",
    );
    std::thread::sleep(Duration::from_millis(500));
    drop(waiting);
    std::thread::sleep(Duration::from_millis(500));
    drop(a);
    drop(b);
    let t = Instant::now();
    while free_slots(addr) != 2 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "a query whose client went away while it waited for a slot runs"
        );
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
    assert!(
        plain.starts_with("HTTP/1.0 200") && plain.contains("\"id\": 1"),
        "{plain}"
    );
    // the C++ server reads the body of a POST and not its query string
    for path in [
        "/api/interpreter?x=1",
        "/api/interpreter?data=out%3Bfoo",
        "/api/interpreter?",
    ] {
        let a = ask(path, &body);
        assert!(
            a.starts_with("HTTP/1.0 200") && a.contains("\"id\": 1"),
            "{path}: {}",
            &a[..a.len().min(600)]
        );
    }
    // without a body, the query of the query string runs
    let a = ask(
        "/api/interpreter?data=%5Bout%3Ajson%5D%3Bnode(1)%3Bout%20ids%3B",
        "",
    );
    assert!(
        a.starts_with("HTTP/1.0 200") && a.contains("\"id\": 1"),
        "{}",
        &a[..a.len().min(600)]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The body is `None` when the transfer breaks off.
fn ask(addr: SocketAddr, method: &str, query: &str) -> (String, Option<Vec<u8>>) {
    let body = format!("data={}", form_encode(query));
    let mut c = TcpStream::connect(addr).unwrap();
    let request = match method {
        "HEAD" => {
            format!("HEAD /api/interpreter?{body} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        }
        _ => format!(
            "POST /api/interpreter HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    };
    c.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = c.read_to_end(&mut raw);
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("an answer without a head")
        + 4;
    let head = String::from_utf8(raw[..end].to_vec())
        .unwrap()
        .to_ascii_lowercase();
    let mut rest = &raw[end..];
    if !head.contains("transfer-encoding: chunked") {
        return (head, Some(rest.to_vec()));
    }
    let mut out = Vec::new();
    while let Some(n) = rest.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(std::str::from_utf8(&rest[..n]).unwrap(), 16).unwrap();
        if size == 0 {
            return (head, Some(out));
        }
        if rest.len() < n + 2 + size + 2 {
            break;
        }
        out.extend_from_slice(&rest[n + 2..n + 2 + size]);
        rest = &rest[n + 2 + size + 2..];
    }
    (head, None)
}

const SLOW: &str = "node(46,7,48,9);foreach{node(around:5000);}";

#[test]
fn pbf_answer_has_the_elements_of_the_xml_answer() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("pbf");
    let addr = start(db, ServerConfig::default());
    let (head, pbf) = ask(addr, "POST", "[out:pbf];node(46,7,48,9);out meta;");
    assert!(
        head.starts_with("http/1.1 200")
            && head.contains("content-type: application/octet-stream\r\n"),
        "{head}"
    );
    let f = dir.join("answer.osm.pbf");
    std::fs::write(&f, pbf.expect("a complete answer")).unwrap();
    let mut got = Vec::new();
    overpass::update::pbf::read(&f, false, |c| {
        got.push(format!("{c:?}"));
        Ok(())
    })
    .unwrap();
    let (_, xml) = ask(addr, "POST", QUERY);
    let mut want = Vec::new();
    overpass::update::osm_xml::read(&xml.unwrap()[..], |c| {
        want.push(format!("{c:?}"));
        Ok(())
    })
    .unwrap();
    assert_eq!(want.len(), 60_000);
    assert!(
        got == want,
        "{} elements, the first is {:?} and not {:?}",
        got.len(),
        got.first(),
        want.first()
    );

    let (head, body) = ask(addr, "HEAD", "[out:pbf];node(1);out;");
    assert!(
        head.starts_with("http/1.1 200")
            && head.contains("content-type: application/octet-stream\r\n")
            && body == Some(vec![]),
        "{head}"
    );
    let (head, body) = ask(addr, "POST", "[out:pbf];node(1);out ids;");
    let body = String::from_utf8(body.unwrap()).unwrap();
    assert!(
        head.starts_with("http/1.1 400")
            && body.contains(
                "static error: The selected output format does not support &quot;out ids&quot;"
            ),
        "{head}{body}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_query_does_not_give_a_complete_pbf_file() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("pbffail");
    let addr = start(
        db,
        ServerConfig {
            max_concurrent: 2,
            ..Default::default()
        },
    );
    for (query, why) in [
        (
            format!("[out:pbf][timeout:1];{SLOW}out;"),
            "Query timed out in",
        ),
        (
            format!("[out:pbf][timeout:1];node(1);out;{SLOW}out;"),
            "Query timed out in",
        ),
    ] {
        let (head, body) = ask(addr, "POST", &query);
        let body = String::from_utf8(body.expect("a complete error page")).unwrap();
        assert!(
            head.starts_with("http/1.1 400") && head.contains("content-type: text/html"),
            "{query}: {head}"
        );
        assert!(
            body.contains(&format!("Error</strong>: runtime error: {why}")),
            "{query}: {body}"
        );
    }
    let outs = "out meta;".repeat(10);
    let (head, body) = ask(
        addr,
        "POST",
        &format!("[out:pbf][timeout:3];node(46,7,48,9);{outs}{SLOW}out;"),
    );
    assert!(
        head.starts_with("http/1.1 200")
            && head.contains("content-type: application/octet-stream\r\n"),
        "{head}"
    );
    assert!(body.is_none(), "a cut file ends like a complete one");
    let (_, body) = ask(
        addr,
        "POST",
        &format!("[out:pbf][timeout:30];node(46,7,48,9);{outs}"),
    );
    assert!(body.is_some_and(|b| b.len() > 1 << 20));
    assert_eq!(free_slots(addr), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pbf_file_without_its_last_block_is_not_complete() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = std::env::temp_dir().join(format!("server-pbflarge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = String::from("<osm version=\"0.6\"><relation id=\"1\" version=\"1\">");
    let role = "r".repeat(1100);
    (0..32_000)
        .for_each(|i| s += &format!("<member type=\"node\" ref=\"{i}\" role=\"{i}{role}\"/>\n"));
    s += "</relation></osm>";
    let f = dir.join("in.osm");
    std::fs::write(&f, s).unwrap();
    let db = Db::open(&dir.join("db")).unwrap();
    import_file(&db, &f, &mut ImportReport::default()).unwrap();
    let addr = start(Arc::new(db), ServerConfig::default());
    let (head, body) = ask(addr, "POST", "[out:pbf];rel(1);out;");
    let body = String::from_utf8(body.unwrap()).unwrap();
    assert!(
        head.starts_with("http/1.1 400")
            && body.contains("more than a block of a PBF file can hold"),
        "{head}{body}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_that_goes_away_stops_its_pbf_query() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("pbfgone");
    let addr = start(
        db,
        ServerConfig {
            max_concurrent: 2,
            ..Default::default()
        },
    );
    let outs = "out meta;".repeat(10);
    for (query, sent) in [
        (format!("[out:pbf][timeout:120];{SLOW}out;"), false),
        (
            format!("[out:pbf][timeout:120];node(46,7,48,9);{outs}{SLOW}out;"),
            true,
        ),
    ] {
        let mut c = post(addr, &query);
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(free_slots(addr), 1, "the query runs");
        c.set_nonblocking(true).unwrap();
        let got = c.read(&mut [0; 100]);
        assert_eq!(got.is_ok(), sent, "{got:?}");
        drop(c);
        let t = Instant::now();
        while free_slots(addr) != 2 {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the query of a client that went away still holds its slot"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn wait_for_slots(addr: SocketAddr, free: usize) {
    let t = Instant::now();
    while free_slots(addr) != free {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{} slots are free",
            free_slots(addr)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn full_server_turns_queries_away() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("full");
    let busy = |head: &str, body: Option<Vec<u8>>| {
        let body = String::from_utf8(body.unwrap()).unwrap();
        assert!(
            head.starts_with("http/1.1 504")
                && body.contains("The server is probably too busy to handle your request."),
            "{head}{body}"
        );
    };
    let small = "[maxsize:1048576];node(1);out ids;";

    // one slot
    let addr = start(
        db.clone(),
        ServerConfig {
            max_concurrent: 1,
            queue_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    );
    let running = post(addr, &format!("[timeout:60];{SLOW}out;"));
    wait_for_slots(addr, 0);
    let (head, body) = ask(addr, "POST", small);
    busy(&head, body);
    drop(running);

    // slots enough, but room for 768 MB of [maxsize:] only
    let addr = start(
        db,
        ServerConfig {
            max_concurrent: 4,
            max_space: Some(768 << 20),
            queue_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    );
    let half = post(addr, &format!("[timeout:60][maxsize:536870912];{SLOW}out;"));
    wait_for_slots(addr, 3);
    let (head, _) = ask(addr, "POST", small);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    // a query without [maxsize:] asks for 512 MB
    let (head, body) = ask(addr, "POST", "node(1);out ids;");
    busy(&head, body);
    let (head, _) = ask(addr, "HEAD", "node(1);out ids;");
    assert!(
        head.starts_with("http/1.1 200"),
        "HEAD does not run the query: {head}"
    );
    drop(half);
    wait_for_slots(addr, 4);
    let (head, body) = ask(addr, "POST", "node(1);out ids;");
    assert!(
        head.starts_with("http/1.1 200")
            && String::from_utf8(body.unwrap())
                .unwrap()
                .contains("<node id=\"1\"/>"),
        "{head}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn requests_without_a_usable_query() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("unusable");
    let addr = start(
        db,
        ServerConfig {
            max_query_len: 100,
            ..Default::default()
        },
    );
    let long = format!("node(1);out;{}", " ".repeat(100));
    for (query, message) in [
        (long.as_str(), "Input Input too long (length: 112)."),
        ("", "parse error"),
    ] {
        let (head, body) = ask(addr, "POST", query);
        let body = String::from_utf8(body.unwrap()).unwrap();
        assert!(
            head.starts_with("http/1.1 400") && body.contains(message),
            "{query}: {head}{body}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An error after the start of an answer: a remark in XML and JSON, and the answer stays well-formed.
#[test]
fn errors_while_the_answer_is_sent() {
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, dir) = big_db("remark");
    let addr = start(db, ServerConfig::default());
    let text = |query: String| {
        let (head, body) = ask(addr, "POST", &query);
        assert!(head.starts_with("http/1.1 200"), "{query}: {head}");
        String::from_utf8(body.unwrap()).unwrap()
    };
    let json = text(format!("[out:json][timeout:1];node(1);out ids;{SLOW}out;"));
    let v: serde_json::Value =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(v["elements"][0]["id"], 1);
    assert!(
        v["remark"]
            .as_str()
            .unwrap()
            .starts_with("runtime error: Query timed out in "),
        "{json}"
    );
    let xml = text(format!("[timeout:1];node(1);out ids;{SLOW}out;"));
    let doc = roxmltree::Document::parse(&xml).unwrap_or_else(|e| panic!("{e}: {xml}"));
    let remark = doc
        .descendants()
        .find(|n| n.has_tag_name("remark"))
        .unwrap()
        .text()
        .unwrap();
    assert!(
        remark.starts_with(" runtime error: Query timed out in "),
        "{xml}"
    );
    let csv = text(format!(
        "[out:csv(::id;false)][timeout:1];node(1);out;{SLOW}out;"
    ));
    assert_eq!(csv, "1\n");
    let _ = std::fs::remove_dir_all(&dir);
}
