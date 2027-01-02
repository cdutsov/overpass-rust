//! Logical dump of a database, for comparing import paths and loaders.
//!
//! `dbdump <db>`: every record and index entry, decoded, sorted.
//! `dbdump --digest <db>`: per kind of line, the count and an order-free hash.
//! `dbdump --grep TEXT <db>`: the sorted lines containing TEXT.
//! `dbdump --sizes <db>`: bytes and entries of every table.
use rustc_hash::FxHasher;
use std::collections::BTreeMap;
use std::hash::Hasher;
use std::io::Write;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let grep = args
        .iter()
        .position(|a| a == "--grep")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let path = args
        .last()
        .ok_or_else(|| anyhow::anyhow!("usage: dbdump [--digest|--sizes|--grep TEXT] <db dir>"))?;
    let db = overpass::store::Db::open_read(std::path::Path::new(path), 8, 0)?;
    let out = std::io::stdout();
    let mut w = std::io::BufWriter::new(out.lock());
    if flag("--sizes") {
        let t = db.table_sizes()?;
        let total: u64 = t.iter().map(|x| x.1).sum();
        for (name, bytes, entries) in t {
            writeln!(
                w,
                "{name:14} {:10.1} MB {:5.1}% {entries:12} entries",
                bytes as f64 / 1e6,
                bytes as f64 * 100.0 / total.max(1) as f64
            )?;
        }
        writeln!(w, "{:14} {:10.1} MB", "total", total as f64 / 1e6)?;
    } else if flag("--digest") {
        let mut d: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
        db.dump_lines(&mut |l| {
            let kind: String = l.split(' ').take(2).collect::<Vec<_>>().join(" ");
            let mut h1 = FxHasher::default();
            h1.write(l.as_bytes());
            let mut h2 = FxHasher::default();
            h2.write_u64(0x9e37_79b9_7f4a_7c15);
            h2.write(l.as_bytes());
            let e = d.entry(kind).or_default();
            e.0 += 1;
            e.1 = e.1.wrapping_add(h1.finish());
            e.2 = e.2.wrapping_add(h2.finish().rotate_left(17));
        })?;
        for (k, (n, a, b)) in d {
            writeln!(w, "{k:16} {n:12} {a:016x}{b:016x}")?;
        }
    } else if let Some(g) = grep {
        let mut lines = Vec::new();
        db.dump_lines(&mut |l| {
            if l.contains(g.as_str()) {
                lines.push(l)
            }
        })?;
        lines.sort_unstable();
        for l in lines {
            writeln!(w, "{l}")?;
        }
    } else {
        db.dump_logical(&mut w)?;
    }
    w.flush()?;
    Ok(())
}
