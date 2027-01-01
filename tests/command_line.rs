//! The commands of the program: their output, their exit status and what they leave in the database.

use overpass::geo::Rect;
use overpass::model::Way;
use overpass::store::codec::{self, Pick};
use overpass::store::{Db, Kind};
use overpass::update::ElemEditor;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Output, Stdio};

fn overpass(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_overpass"));
    c.arg("--db").arg(dir.join("db")).args(args);
    c
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into(),
        String::from_utf8_lossy(&o.stderr).into(),
    )
}

/// The standard output of a command that must succeed.
fn ok(dir: &Path, args: &[&str]) -> String {
    let o = overpass(dir, args).output().unwrap();
    assert!(o.status.success(), "{args:?}: {}", text(&o).1);
    text(&o).0
}

fn with_input(dir: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut c = overpass(dir, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(input).unwrap();
    c.wait_with_output().unwrap()
}

/// Nodes 1 to `nodes` and way 100 with the first three of them.
fn data(nodes: u64) -> String {
    let mut s = String::from("<osm version=\"0.6\">");
    for i in 1..=nodes {
        s += &format!(
            "<node id=\"{i}\" version=\"1\" timestamp=\"2026-01-01T00:00:00Z\" lat=\"{:.4}\" lon=\"8.1\"><tag k=\"name\" v=\"node {i}\"/></node>\n",
            47.0 + i as f64 * 1e-4
        );
    }
    s + "<way id=\"100\" version=\"1\" timestamp=\"2026-01-01T00:00:00Z\"><nd ref=\"1\"/><nd ref=\"2\"/><nd ref=\"3\"/></way></osm>"
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("command-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A running `serve`, stopped when dropped.
struct Server {
    child: Child,
    addr: String,
    _log: BufReader<ChildStderr>,
}

impl Server {
    fn start(command: &mut Command) -> Server {
        let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap());
        let addr = log
            .by_ref()
            .lines()
            .find_map(|l| {
                l.unwrap()
                    .strip_prefix("listening on http://")
                    .map(String::from)
            })
            .unwrap();
        Server {
            child,
            addr,
            _log: log,
        }
    }

    fn answer(&self, request: &str) -> String {
        let mut client = std::net::TcpStream::connect(&self.addr).unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(60)))
            .unwrap();
        client.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        answer
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn options_from_the_environment() {
    let dir = scratch("environment");
    let file = dir.join("in.osm");
    std::fs::write(&file, data(3)).unwrap();
    ok(&dir, &["import", file.to_str().unwrap()]);

    let status = |args: &[&str]| {
        let mut c = overpass(&dir, args);
        c.env("OVERPASS_LISTEN", "127.0.0.1:0")
            .env("OVERPASS_MAX_CONCURRENT", "3");
        Server::start(&mut c).answer("GET /api/status HTTP/1.0\r\n\r\n")
    };
    let s = status(&["serve"]);
    assert!(s.contains("\n3 slots available now.\n"), "{s}");
    let s = status(&["serve", "--max-concurrent", "4"]);
    assert!(s.contains("\n4 slots available now.\n"), "{s}");

    for (command, variable, option) in [
        ("serve", "OVERPASS_MAX_TIMEOUT", "--max-timeout"),
        ("serve", "OVERPASS_MAX_MAXSIZE", "--max-maxsize"),
        ("serve", "OVERPASS_MAX_SPACE", "--max-space"),
        ("serve", "OVERPASS_MAX_QUERY_SIZE", "--max-query-size"),
        ("serve", "OVERPASS_SPOOL_MAX", "--spool-max"),
        ("replicate", "OVERPASS_REPLICATE_INTERVAL", "--interval"),
        ("replicate", "OVERPASS_REPLICATE_BATCH", "--batch"),
        ("replicate", "OVERPASS_REPLICATE_TIMEOUT", "--timeout"),
    ] {
        // a path below a file: a command that ignores the variable fails too, with another message
        let run =
            |args: &[&str]| text(&overpass(&file, args).env(variable, "10s").output().unwrap()).1;
        let invalid = format!("invalid value '10s' for '{option} ");
        let err = run(&[command]);
        assert!(err.contains(&invalid), "{variable}: {err}");
        // not read when the command line has the option
        let err = run(&[command, option, "10"]);
        assert!(!err.contains("invalid value"), "{variable}: {err}");
    }

    let o = overpass(&dir, &["replicate", "--once"])
        .env("OVERPASS_REPLICATE_URL", "http://127.0.0.1:1/minute")
        .output()
        .unwrap();
    assert!(
        text(&o).1.contains("http://127.0.0.1:1/minute"),
        "{}",
        text(&o).1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn files_and_queries_from_every_source() {
    let dir = scratch("sources");
    let bz2 = |b: &[u8]| {
        let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        e.write_all(b).unwrap();
        e.finish().unwrap()
    };
    std::fs::write(dir.join("in.osm.bz2"), bz2(data(5).as_bytes())).unwrap();
    std::fs::write(
        dir.join("query.ql"),
        "[out:csv(::type,::id;false)];way(100);>;out;",
    )
    .unwrap();
    ok(&dir, &["import", dir.join("in.osm.bz2").to_str().unwrap()]);
    let want = "node\t1\nnode\t2\nnode\t3\n";
    assert_eq!(
        ok(&dir, &["query", dir.join("query.ql").to_str().unwrap()]),
        want
    );
    assert_eq!(
        ok(
            &dir,
            &[
                "--threads",
                "1",
                "query",
                dir.join("query.ql").to_str().unwrap()
            ]
        ),
        want
    );
    assert_eq!(
        text(&with_input(
            &dir,
            &["query"],
            b"[out:csv(::type,::id;false)];way(100);>;out;"
        ))
        .0,
        want
    );

    let more = r#"<osm version="0.6"><node id="9" version="1" timestamp="2026-02-01T00:00:00Z" lat="47" lon="8"/></osm>"#;
    let o = with_input(&dir, &["import", "-"], more.as_bytes());
    assert!(o.status.success(), "{}", text(&o).1);
    assert_eq!(
        ok(&dir, &["query", "-q", "[out:csv(::id;false)];node(9);out;"]),
        "9\n"
    );

    let info = ok(&dir, &["info"]);
    for line in [
        "format: ",
        "osm_base: 2026-02-01T00:00:00Z",
        "area_base: 2026-02-01T00:00:00Z",
        "size: ",
    ] {
        assert!(info.lines().any(|l| l.starts_with(line)), "{line}\n{info}");
    }
    let o = overpass(&dir, &["import", "--since", "yesterday", "in.osm"])
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).1.contains("--since: not a date: yesterday"),
        "{}",
        text(&o).1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn index_threads_set_the_threads_of_a_scan() {
    use std::time::{Duration, Instant};

    let dir = scratch("index-threads");
    // enough values of `name` for a scan on several threads
    std::fs::write(dir.join("in.osm"), data(20_500)).unwrap();
    ok(&dir, &["import", dir.join("in.osm").to_str().unwrap()]);
    let args = "serve --listen 127.0.0.1:0 --max-concurrent 500 --index-threads 5";
    let args: Vec<&str> = args.split(' ').collect();
    let server = Server::start(&mut overpass(&dir, &args));
    let query = "[out:csv(::count;false)];node[name~\"77$\"];out count;";
    let answer = server.answer(&format!(
        "POST /api/interpreter HTTP/1.0\r\nContent-Length: {}\r\n\r\n{query}",
        query.len()
    ));
    let count = || {
        std::fs::read_dir(format!("/proc/{}/task", server.child.id()))
            .unwrap()
            .filter(|t| {
                let comm = t.as_ref().unwrap().path().join("comm");
                std::fs::read_to_string(comm).is_ok_and(|c| c.trim() == "index-read")
            })
            .count()
    };
    assert!(answer.trim_end().ends_with("\n205"), "{answer}");
    // a new thread takes its name when it first runs
    let start = Instant::now();
    while count() < 5 && start.elapsed().as_secs() < 10 {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(count(), 5);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compact_keeps_the_data() {
    let dir = scratch("compact");
    let (file, diff) = (dir.join("in.osm"), dir.join("diff.osc"));
    std::fs::write(&file, data(60_000)).unwrap();
    ok(&dir, &["import", file.to_str().unwrap()]);
    let gone: String = (1000..=60_000)
        .map(|i| format!("<node id=\"{i}\" version=\"2\" timestamp=\"2026-02-01T00:00:00Z\"/>"))
        .collect();
    std::fs::write(
        &diff,
        format!("<osmChange version=\"0.6\"><delete>{gone}</delete></osmChange>"),
    )
    .unwrap();
    ok(&dir, &["update", diff.to_str().unwrap()]);

    let size = || std::fs::metadata(dir.join("db/data.mdb")).unwrap().len();
    let all = || {
        ok(
            &dir,
            &["query", "-q", "(node(46,7,54,9);way(100););out meta;"],
        )
    };
    let (before, answer) = (size(), all());
    assert!(answer.contains("node 999") && !answer.contains("node 1000"));

    // the test run is another process that has the database open
    let db = Db::open_read(&dir.join("db"), 8, 0).unwrap();
    let o = overpass(&dir, &["compact"]).output().unwrap();
    assert!(
        !o.status.success() && text(&o).1.contains("another process uses the database"),
        "{}",
        text(&o).1
    );
    assert_eq!(size(), before);
    drop(db);

    ok(&dir, &["compact"]);
    assert!(size() < before / 2, "{} of {before} bytes", size());
    assert_eq!(all(), answer);
    // and takes diffs
    std::fs::write(&diff, "<osmChange version=\"0.6\"><delete><node id=\"999\" version=\"2\" timestamp=\"2026-02-01T00:00:00Z\"/></delete></osmChange>").unwrap();
    ok(&dir, &["update", diff.to_str().unwrap()]);
    assert!(!all().contains("node 999"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_options() {
    let dir = scratch("options");
    let node = |version: u32, month: u32, lat: u32| {
        format!(
            "<node id=\"1\" version=\"{version}\" timestamp=\"2026-{month:02}-01T00:00:00Z\" lat=\"{lat}\" lon=\"8\"/>"
        )
    };
    let file = dir.join("in.osm");
    let file = file.to_str().unwrap();
    std::fs::write(
        file,
        format!(
            "<osm version=\"0.6\">{}{}{}</osm>",
            node(1, 1, 45),
            node(2, 3, 46),
            node(3, 5, 47)
        ),
    )
    .unwrap();
    let at = |month: u32| {
        ok(
            &dir,
            &[
                "query",
                "-q",
                &format!(
                    "[out:csv(::lat;false)][date:\"2026-{month:02}-15T00:00:00Z\"];node(1);out;"
                ),
            ],
        )
    };
    let fresh = |args: &[&str]| {
        let _ = std::fs::remove_dir_all(dir.join("db"));
        ok(&dir, &[&["import", file], args].concat());
        ok(&dir, &["info"])
    };
    assert!(fresh(&["--history"]).contains("attic: 1\n"));
    assert_eq!(
        [at(1), at(3), at(5)],
        ["45.0000000\n", "46.0000000\n", "47.0000000\n"]
    );
    // version 2 was in effect on that date, version 1 no longer
    assert!(fresh(&["--since", "2026-04-01"]).contains("attic: 1\n"));
    assert_eq!([at(1), at(4), at(5)], ["", "46.0000000\n", "47.0000000\n"]);

    std::fs::write(
        file,
        format!("<osm version=\"0.6\">{}</osm>", node(3, 5, 47)),
    )
    .unwrap();
    assert!(fresh(&["--attic"]).contains("attic: 1\n"));
    let info = fresh(&["--meta", "no", "--since", ""]);
    assert!(
        info.contains("meta: no\n") && !info.contains("attic: "),
        "{info}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn import_compacts_a_sparse_database() {
    let dir = scratch("sparse");
    let (file, diff) = (dir.join("in.osm"), dir.join("diff.osc"));
    // text that does not compress: an import compacts from 16 MiB of free pages on
    let mut x = 1u64;
    let mut noise = || {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        format!("{x:016x}")
    };
    let nodes: String = (1..=60_000).map(|i| format!("<node id=\"{i}\" version=\"1\" timestamp=\"2026-01-01T00:00:00Z\" lat=\"{:.4}\" lon=\"8.1\"><tag k=\"name\" v=\"{}\"/></node>", 47.0 + i as f64 * 1e-4, (0..25).map(|_| noise()).collect::<String>())).collect();
    std::fs::write(&file, format!("<osm version=\"0.6\">{nodes}</osm>")).unwrap();
    let import = |f: &Path| {
        text(
            &overpass(&dir, &["import", f.to_str().unwrap()])
                .output()
                .unwrap(),
        )
        .1
    };
    let size = || std::fs::metadata(dir.join("db/data.mdb")).unwrap().len();
    assert!(!import(&file).contains("compacted"));
    let before = size();
    let gone: String = (1000..=60_000)
        .map(|i| format!("<node id=\"{i}\" version=\"2\" timestamp=\"2026-02-01T00:00:00Z\"/>"))
        .collect();
    std::fs::write(
        &diff,
        format!("<osmChange version=\"0.6\"><delete>{gone}</delete></osmChange>"),
    )
    .unwrap();
    let err = import(&diff);
    assert!(
        err.contains("compacted ") && size() < before / 2,
        "{} of {before} bytes: {err}",
        size()
    );
    assert_eq!(
        ok(
            &dir,
            &[
                "query",
                "-q",
                "[out:csv(::count;false)];node(46,7,54,9);out count;"
            ]
        ),
        "999\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_ways_reports_and_repairs() {
    let dir = scratch("ways");
    std::fs::write(dir.join("in.osm"), data(5)).unwrap();
    ok(&dir, &["import", dir.join("in.osm").to_str().unwrap()]);
    let sound = "1 ways checked, 0 with problems\n";
    assert_eq!(ok(&dir, &["check-ways"]), sound);

    let db = Db::open(&dir.join("db")).unwrap();
    let (cell, mut way) = {
        let s = db.snapshot().unwrap();
        let (v, want) = s.chunks_with_ids(Kind::Way, &[100]).unwrap().pop().unwrap();
        (
            s.cells_of(Kind::Way, &[100]).unwrap()[0].1,
            codec::decode_ways(v, Pick::Ids(&want), true)
                .unwrap()
                .pop()
                .unwrap(),
        )
    };
    way.bbox = Rect {
        y0: 1_000_000_000,
        x0: 3_000_000_000,
        y1: 1_000_000_100,
        x1: 3_000_000_100,
    };
    let mut t = db.write().unwrap();
    let mut ed: ElemEditor<Way> = ElemEditor::new();
    let (_, meta) = ed.remove(&mut t, cell, 100).unwrap().unwrap();
    ed.insert(&mut t, way, meta).unwrap();
    ed.flush(&mut t).unwrap();
    t.commit().unwrap();
    drop(db);

    let o = overpass(&dir, &["check-ways"]).output().unwrap();
    let out = text(&o).0;
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(
        out.starts_with("way 100: stored box ")
            && out.ends_with("1 ways checked, 1 with problems\n"),
        "{out}"
    );
    let out = ok(&dir, &["check-ways", "--repair"]);
    assert!(
        out.ends_with("1 with problems\n1 ways computed again\n"),
        "{out}"
    );
    assert_eq!(ok(&dir, &["check-ways"]), sound);
    assert_eq!(
        ok(
            &dir,
            &[
                "query",
                "-q",
                "[out:csv(::id;false)];way(47,8,47.1,8.2);out;"
            ]
        ),
        "100\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_pbf_query_has_an_exit_status() {
    let dir = std::env::temp_dir().join(format!("command-line-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("in.osm");
    std::fs::write(&f, "<osm version=\"0.6\"><node id=\"1\" lat=\"47\" lon=\"8\"><tag k=\"name\" v=\"a\"/></node></osm>").unwrap();
    let run = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_overpass"))
            .arg("--db")
            .arg(dir.join("db"))
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["import", f.to_str().unwrap()]).status.success());
    for (query, status, message) in [
        ("[out:pbf];node(1);out;", 0, ""),
        (
            "[out:pbf];node(1);out ids;",
            1,
            "does not support \"out ids\"",
        ),
        ("[ out : \"pbf\" ];node(1;out;", 1, "parse error"),
        (
            "<osm-script output=\"pbf\"><id-query type=\"node\" ref=\"1\"/><print mode=\"ids_only\"/></osm-script>",
            1,
            "does not support \"out ids\"",
        ),
        (
            "[out:pbf];node(1);out;way[!nosuchkey];out;",
            2,
            "Filters too weak",
        ),
        ("node(1;out;", 0, "parse error"),
        ("node(1);out;way[!nosuchkey];out;", 0, "Filters too weak"),
    ] {
        let o = run(&["query", "-q", query]);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(status), "{query}: {err}");
        assert!(err.contains(message), "{query}: {err}");
        let file = o.stdout.starts_with(b"\0\0\0") && o.stdout.windows(7).any(|w| w == b"OSMData");
        assert_eq!(
            file,
            query.contains("pbf") && status == 0,
            "{query}: {} bytes",
            o.stdout.len()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
