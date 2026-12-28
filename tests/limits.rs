//! Queries that crashed or held the server (review 2026-11-22): limits on
//! expression height and on the loops of the evaluators.

use overpass::exec::{RunError, RunOptions, run};
use overpass::import::{ImportReport, import_file, set_base_timestamp};
use overpass::store::Db;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Way 100 with 300 nodes, relation 200 with the way and its nodes.
fn fresh(name: &str) -> (Db, PathBuf) {
    let dir = std::env::temp_dir().join(format!("limits-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = String::from("<osm version=\"0.6\">\n");
    for i in 1..=300u64 {
        s += &format!(
            "<node id=\"{i}\" version=\"1\" lat=\"{:.4}\" lon=\"{:.4}\"><tag k=\"n\" v=\"{i}\"/></node>\n",
            46.0 + (i % 20) as f64 * 0.001,
            7.0 + (i / 20) as f64 * 0.001
        );
    }
    s += "<way id=\"100\" version=\"1\">";
    for i in 1..=300u64 {
        s += &format!("<nd ref=\"{i}\"/>");
    }
    s += "<tag k=\"highway\" v=\"path\"/></way>\n<relation id=\"200\" version=\"1\"><member type=\"way\" ref=\"100\" role=\"\"/>";
    for i in 1..=300u64 {
        s += &format!("<member type=\"node\" ref=\"{i}\" role=\"stop\"/>");
    }
    s += "</relation>\n</osm>\n";
    let f = dir.join("in.osm");
    std::fs::write(&f, s).unwrap();
    let db = Db::open(&dir.join("db")).unwrap();
    let mut r = ImportReport::default();
    import_file(&db, &f, &mut r).unwrap();
    set_base_timestamp(&db, Some("2026-11-22T00:00:00Z"), &r).unwrap();
    (db, dir)
}

/// The output and the runtime error of a query.
fn query(db: &Db, q: &str) -> (String, Option<String>) {
    match run(db, q, Vec::new(), &RunOptions::default()) {
        Ok(p) => (String::from_utf8(p.w).unwrap(), None),
        Err((Some(p), RunError::Runtime(m))) => (String::from_utf8(p.w).unwrap(), Some(m)),
        Err((_, e)) => panic!("{q}: {e}"),
    }
}

/// On a thread with the stack of a query thread of the server.
fn on_query_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

/// The tallest expression the parser takes evaluates, is cloned (`(if:)`)
/// and dropped on a thread with an eighth of the stack of a query thread.
#[test]
fn tallest_expression_runs() {
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            let (db, dir) = fresh("tall");
            let chain = format!("1{}", "+1".repeat(1022));
            let (out, err) = query(
                &db,
                &format!("[out:csv(v)];make x v={chain};out;node(1)(if:{chain}==1023);out count;"),
            );
            assert_eq!(err, None);
            assert!(out.contains("\n1023\n"), "{out}");
            let (out, err) = query(
                &db,
                &format!("[out:csv(::id)];node(1)(if:{chain}==1023);out;"),
            );
            assert_eq!((out.as_str(), err), ("@id\n1\n", None));
            assert!(matches!(
                run(
                    &db,
                    &format!("make x v={chain}+1+1;out;"),
                    Vec::new(),
                    &RunOptions::default()
                ),
                Err((None, RunError::Rejected(_)))
            ));
            let _ = std::fs::remove_dir_all(dir);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// `per_member` in `per_member` multiplies: four levels on 300 nodes are
/// 8 x 10^9 values. The loops check the timeout (before: no check, and
/// the values were held without a limit).
#[test]
fn nested_member_loops_stop_at_the_timeout() {
    on_query_thread(|| {
        let (db, dir) = fresh("members");
        // two levels: 90,000 values, as before
        let (out, err) = query(
            &db,
            "[out:csv(n)];way(100);convert x n=count_members(),v=per_member(per_member(ref()));out;",
        );
        assert_eq!((out.as_str(), err), ("n\n300\n", None));
        for q in [
            "[timeout:1];way(100);convert x v=per_member(per_member(per_member(per_member(ref()))));out;",
            "[timeout:1];rel(200);convert x v=per_member(per_member(per_member(per_member(role()))));out;",
            "[timeout:1];way(100);convert x v=per_vertex(per_member(per_vertex(per_member(pos()))));out;",
            "[timeout:1];way(100)(if:per_member(per_member(per_member(per_member(ref()))))!=\"\");out;",
            "[timeout:1];way(100);make x v=set(per_member(per_member(per_member(per_member(ref())))));out;",
            "[timeout:1];way(100);for (per_member(per_member(per_member(per_member(ref()))))) { out; }",
            "[timeout:1];way(100);if (u(per_member(per_member(per_member(per_member(ref()))))) == 1) { out; }",
        ] {
            let start = Instant::now();
            let (_, err) = query(&db, q);
            let err = err.unwrap_or_else(|| panic!("{q}: no error"));
            assert!(err.contains("Query timed out in"), "{q}: {err}");
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{q}: {:?}",
                start.elapsed()
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    });
}

/// Values held by an evaluator loop count against the memory limit and
/// are given back when the loop ends.
#[test]
fn evaluator_lists_count_as_memory() {
    use overpass::exec::fetch::MemBudget;
    let b = MemBudget::new(5000);
    b.reset(100);
    assert!(b.add(4000).is_ok());
    assert!(b.add(1000).is_err());
    b.release(5000);
    assert!(b.add(4900).is_ok());
    b.release(1 << 40);
    assert!(b.add(5000).is_ok());
}

/// A union held every part until its end, and its merge copied all of
/// them: `(.a; .a; ...)` with 3000 parts of 50,000 nodes took 3 GB and
/// more. Parts are merged early when they are many or large, and a set that
/// follows itself counts once.
#[test]
fn union_of_many_parts() {
    on_query_thread(|| {
        let (db, dir) = fresh("union");
        let count = |out: &str| out.lines().nth(1).unwrap_or("").to_string();
        // the result is the same with early merges
        let parts = |n: usize| {
            (0..n)
                .map(|i| format!("node({});way(100);.a;.b;.a;", i % 300 + 1))
                .collect::<String>()
        };
        for n in [1, 3, 20, 70, 500] {
            let (out, err) = query(
                &db,
                &format!(
                    "[out:csv(::count)];node(id:1,2,3)->.a;node(id:3,4)->.b;({});out count;",
                    parts(n)
                ),
            );
            assert_eq!(
                (count(&out), err),
                ((n.clamp(4, 300) + 1).to_string(), None),
                "{n}"
            );
        }
        // derived elements with one id: the last part wins, as before
        let (out, err) = query(
            &db,
            &format!(
                "[out:csv(v)];make x ::id=1,v=1->.a;make x ::id=1,v=2->.b;({}.a;.b;.b;);out;",
                ".a;.b;".repeat(200)
            ),
        );
        assert_eq!((out.as_str(), err), ("v\n2\n", None));
        // 200,000 parts: one copy of the set, not 200,000
        let start = Instant::now();
        let (out, err) = query(
            &db,
            &format!(
                "[out:csv(::count)];node(46,7,47,8)->.a;({});out count;",
                ".a;".repeat(200_000)
            ),
        );
        assert_eq!((count(&out), err), ("300".to_string(), None));
        let (out, err) = query(
            &db,
            &format!(
                "[out:csv(::count)];node(46,7,47,8)->.a;node(id:1,2)->.b;({});out count;",
                ".a;.b;".repeat(100_000)
            ),
        );
        assert_eq!((count(&out), err), ("300".to_string(), None));
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{:?}",
            start.elapsed()
        );
        // early merges keep the order of the parts for derived elements
        let q = format!(
            "[out:csv(v)];node(46,7,47,8)->.a;(.a; - node(1);)->.c;make x ::id=1,v=1->.d;make x ::id=1,v=2->.e;({});derived._;out;",
            ".a;.d;.c;.e;".repeat(1000)
        );
        let (out, err) = query(&db, &q);
        assert_eq!((out.as_str(), err), ("v\n2\n", None));
        let (out, err) = query(&db, &q.replace(".c;.e;", ".c;.e;.d;"));
        assert_eq!((out.as_str(), err), ("v\n1\n", None));
        let _ = std::fs::remove_dir_all(dir);
    });
}

/// What a scope counted is given back when it ends (lookups for one batch
/// of a geometry test or one print window).
#[test]
fn memory_scope_gives_back() {
    use overpass::exec::fetch::{Limits, MemBudget};
    let mem = std::sync::Arc::new(MemBudget::new(5000));
    let limits = Limits {
        deadline: None,
        cancel: None,
        mem: Some(mem.clone()),
    };
    mem.add(1000).unwrap();
    for _ in 0..10 {
        let _scope = limits.mem_scope();
        mem.add(3000).unwrap();
    }
    assert!(mem.add(4000).is_ok());
    {
        let _scope = limits.mem_scope();
        assert!(mem.add(1).is_err());
    }
    // a scope never raises the estimate
    let scope = limits.mem_scope();
    mem.reset(0);
    drop(scope);
    assert!(mem.add(5000).is_ok());
}

/// An edge of a polygon from a pole to the equator gets 4,500 points, and a
/// ring can have thousands of them. The points count against the memory
/// limit of the query.
#[test]
fn polygon_edges_through_a_pole_count_as_memory() {
    on_query_thread(|| {
        let (db, dir) = fresh("pole");
        let ring = |n: usize| {
            (1..=n)
                .map(|i| format!("pt(90,0),pt(0,{})", i as f64 / 50.0))
                .collect::<Vec<_>>()
                .join(",")
        };
        for q in [
            "make x ::geom=poly(lstr({}));out geom;",
            "make x ::geom=hull(poly(lstr({})));out geom;",
            "node(1);convert x ::geom=poly(lstr({}));out geom;",
        ] {
            let q = format!(
                "[timeout:20][maxsize:1000];{}",
                q.replace("{}", &ring(6000))
            );
            let start = Instant::now();
            let (_, err) = query(&db, &q);
            assert!(
                err.as_deref()
                    .is_some_and(|e| e.starts_with("runtime error: Query run out of memory")),
                "{}: {err:?}",
                &q[..60]
            );
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "{:?}",
                start.elapsed()
            );
        }
        // an edge near a pole
        let (out, err) = query(
            &db,
            "[out:csv(n)];make x ::geom=poly(lstr(pt(89,0),pt(89,120),pt(89,-120))),n=1;out geom;",
        );
        assert_eq!((out.as_str(), err), ("n\n1\n", None));
        let _ = std::fs::remove_dir_all(dir);
    });
}
