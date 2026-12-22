//! The exit status and the output of `overpass query`.

use std::process::{Command, Output};

#[test]
fn failed_pbf_query_has_an_exit_status() {
    let dir = std::env::temp_dir().join(format!("command-line-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("in.osm");
    std::fs::write(&f, "<osm version=\"0.6\"><node id=\"1\" lat=\"47\" lon=\"8\"><tag k=\"name\" v=\"a\"/></node></osm>").unwrap();
    let run = |args: &[&str]| -> Output { Command::new(env!("CARGO_BIN_EXE_overpass")).arg("--db").arg(dir.join("db")).args(args).output().unwrap() };
    assert!(run(&["import", f.to_str().unwrap()]).status.success());
    for (query, status, message) in [
        ("[out:pbf];node(1);out;", 0, ""),
        // refused before it runs
        ("[out:pbf];node(1);out ids;", 1, "does not support \"out ids\""),
        ("[ out : \"pbf\" ];node(1;out;", 1, "parse error"),
        ("<osm-script output=\"pbf\"><id-query type=\"node\" ref=\"1\"/><print mode=\"ids_only\"/></osm-script>", 1, "does not support \"out ids\""),
        // a message for which XML has a remark
        ("[out:pbf];node(1);out;way[!nosuchkey];out;", 2, "Filters too weak"),
        // the other formats as in Overpass API
        ("node(1;out;", 0, "parse error"),
        ("node(1);out;way[!nosuchkey];out;", 0, "Filters too weak"),
    ] {
        let o = run(&["query", "-q", query]);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(status), "{query}: {err}");
        assert!(err.contains(message), "{query}: {err}");
        let file = o.stdout.starts_with(b"\0\0\0") && o.stdout.windows(7).any(|w| w == b"OSMData");
        assert_eq!(file, query.contains("pbf") && status == 0, "{query}: {} bytes", o.stdout.len());
    }
    let _ = std::fs::remove_dir_all(&dir);
}
