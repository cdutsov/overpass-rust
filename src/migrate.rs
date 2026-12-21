//! `overpass migrate`: converts a database of storage format 1 to storage
//! format 2.
//!
//! Format 2 differs from format 1 in the meta tables: the meta chunk with
//! key K holds the meta data of the elements of the data chunk K (format 1:
//! meta chunks had bounds of their own), with the latest timestamp among
//! them in a header. Every other table is copied as it is, the attic tables
//! included. The new database is written in a directory of its own (by
//! default `migrate-tmp` inside the database directory) in key order, and
//! then replaces the old one.

use crate::model::*;
use crate::store::codec::{self, MetaRec, Pick};
use crate::store::{Db, Kind, Raw, Table, WriteTxn};
use anyhow::{Context, Result, bail};
use std::path::Path;

/// Bytes written between two commits.
const COMMIT_BYTES: u64 = 256 << 20;

/// What a migration did.
#[derive(Default, Debug)]
pub struct MigrateReport {
    /// Records copied as they are.
    pub copied: u64,
    /// Meta records stored again, and the meta chunks they went into.
    pub metas: u64,
    pub meta_chunks: u64,
    /// Meta records of format 1 without their element, left out.
    pub orphans: u64,
}

/// Convert the database at `path` (storage format 1) to storage format 2:
/// into `out` when given (a new directory), else in place.
pub fn migrate(path: &Path, out: Option<&Path>) -> Result<MigrateReport> {
    let (src, version) = Db::open_read_any(path)?;
    if version != 1 {
        bail!("database at {} has storage format 2 already", path.display());
    }
    let in_place = out.is_none();
    let dest = match out {
        Some(o) => {
            if o.join("data.mdb").exists() {
                bail!("{} holds a database already", o.display());
            }
            o.to_path_buf()
        }
        None => {
            let tmp = path.join("migrate-tmp");
            // left by a migration that did not finish
            if tmp.exists() {
                std::fs::remove_dir_all(&tmp).with_context(|| format!("removing {}", tmp.display()))?;
            }
            tmp
        }
    };
    let (report, commits) = {
        let dst = Db::open(&dest)?;
        dst.begin_import()?;
        let unsynced = dst.unsynced()?;
        let mut txn = dst.write()?;
        let snap = src.snapshot()?;
        let commits = snap.info("commits")?;
        let mut report = MigrateReport::default();
        let mut written = 0u64;
        let attic = snap.has_attic_tables();
        let mut tables: Vec<Raw> = Vec::new();
        for kind in Kind::ALL {
            tables.extend([Raw::Chunks(Table::Data(kind)), Raw::Ids(kind), Raw::Tags(kind)]);
            if attic && kind != Kind::Area {
                tables.extend([Raw::Chunks(Table::Attic(kind)), Raw::AtticIds(kind), Raw::AtticTags(kind), Raw::Changes(kind)]);
            }
        }
        tables.extend([Raw::RelMembers, Raw::Pending, Raw::AreaBlocks]);
        if attic {
            tables.push(Raw::AtticRelMembers);
        }
        for t in tables {
            let before = report.copied;
            for e in snap.raw_iter(t)? {
                let (k, v) = e?;
                txn.append(t, k, v)?;
                report.copied += 1;
                written += (k.len() + v.len()) as u64;
                if written >= COMMIT_BYTES {
                    txn = txn.checkpoint()?;
                    written = 0;
                }
            }
            say!("{t:?}: {} records copied", report.copied - before);
        }
        for kind in Kind::ALL {
            txn = realign_meta(&snap, txn, kind, &mut report, &mut written)?;
        }
        let (info, users) = snap.info_and_users()?;
        for (k, v) in &info {
            let (k, v) = (String::from_utf8_lossy(k), String::from_utf8_lossy(v));
            if k != "format" && k != "commits" {
                txn.set_info(&k, &v)?;
            }
        }
        if txn.has_attic()? {
            txn.enable_attic()?;
        }
        for (k, v) in &users {
            let uid = u32::from_be_bytes(k.as_slice().try_into().context("bad user key")?);
            txn.set_user(uid, &String::from_utf8_lossy(v))?;
        }
        txn.commit()?;
        unsynced.sync()?;
        dst.end_import()?;
        (report, commits)
    };
    // A writer of an older version (which does not refuse format 1) may
    // have committed while the copy was made: the copy would lack that.
    if src.snapshot()?.info("commits")? != commits {
        bail!("the database at {} changed during the migration: stop its writers, then run the migration again ({} is not used)", path.display(), dest.display());
    }
    if in_place {
        if src.used_by_others()? {
            bail!("another process uses the database at {}: stop it, then run the migration again ({} is left behind)", path.display(), dest.display());
        }
        drop(src);
        std::fs::rename(dest.join("data.mdb"), path.join("data.mdb")).with_context(|| format!("replacing {}", path.join("data.mdb").display()))?;
        // The lock file holds the transaction id of the old file (as in
        // `Db::compact`).
        let _ = std::fs::remove_file(path.join("lock.mdb"));
        std::fs::remove_dir_all(&dest).with_context(|| format!("removing {}", dest.display()))?;
    }
    Ok(report)
}

/// The meta chunks of format 2 of a kind: for each data chunk, the meta
/// records of its elements under its key, from the meta records of format
/// 1, which come in the same (cell, id) order. Commits on the way (the
/// snapshot reads the old database, not this transaction).
fn realign_meta<'e>(snap: &crate::store::Snapshot, mut txn: WriteTxn<'e>, kind: Kind, report: &mut MigrateReport, written: &mut u64) -> Result<WriteTxn<'e>> {
    let order = |cell: crate::geo::Cell, id: Id| (codec::cell_value(cell), id);
    let mut old = snap.raw_iter(Raw::Chunks(Table::Meta(kind)))?;
    // the decoded records of the current meta chunk of format 1, and the next one
    let mut recs: Vec<MetaRec> = Vec::new();
    let mut at = 0;
    let mut next = |recs: &mut Vec<MetaRec>, at: &mut usize| -> Result<bool> {
        while *at >= recs.len() {
            let Some(e) = old.next() else { return Ok(false) };
            let (_, v) = e?;
            *recs = codec::decode_meta(v, Pick::All)?;
            *at = 0;
        }
        Ok(true)
    };
    let (metas, chunks, orphans) = (report.metas, report.meta_chunks, report.orphans);
    let mut stored: Vec<MetaRec> = Vec::new();
    for e in snap.raw_iter(Raw::Chunks(Table::Data(kind)))? {
        let (k, v) = e?;
        stored.clear();
        for (cell, id) in codec::decode_keys(v, Pick::All)? {
            let want = order(cell, id);
            while next(&mut recs, &mut at)? {
                let m = &recs[at];
                let have = order(m.cell, m.id);
                if have > want {
                    break;
                }
                if have == want {
                    stored.push(m.clone());
                } else {
                    report.orphans += 1;
                }
                at += 1;
            }
        }
        if stored.is_empty() {
            continue;
        }
        let value = codec::encode_meta(&stored.iter().collect::<Vec<_>>());
        txn.append(Raw::Chunks(Table::Meta(kind)), k, &value)?;
        report.metas += stored.len() as u64;
        report.meta_chunks += 1;
        *written += (k.len() + value.len()) as u64;
        if *written >= COMMIT_BYTES {
            txn = txn.checkpoint()?;
            *written = 0;
        }
    }
    while next(&mut recs, &mut at)? {
        report.orphans += 1;
        at += 1;
    }
    say!("{kind:?} meta: {} records in {} chunks ({} without their element left out)", report.metas - metas, report.meta_chunks - chunks, report.orphans - orphans);
    Ok(txn)
}

/// Check that every meta chunk of the element kinds holds meta data of the
/// data chunk with its key only, and that its header gives their latest
/// timestamp (tests, and `migrate` callers that want to verify).
pub fn check_aligned(db: &Db) -> Result<()> {
    let snap = db.snapshot()?;
    for kind in Kind::ALL {
        let mut data = snap.raw_iter(Raw::Chunks(Table::Data(kind)))?.peekable();
        for e in snap.raw_iter(Raw::Chunks(Table::Meta(kind)))? {
            let (k, v) = e?;
            let held = loop {
                let Some(d) = data.next() else { bail!("{kind:?} meta chunk without a data chunk") };
                let (dk, dv) = d?;
                if dk == k {
                    break codec::decode_keys(dv, Pick::All)?;
                }
                if dk > k {
                    bail!("{kind:?} meta chunk without a data chunk");
                }
            };
            let recs = codec::decode_meta(v, Pick::All)?;
            if recs.is_empty() || recs.iter().any(|m| held.binary_search(&(m.cell, m.id)).is_err()) {
                bail!("{kind:?} meta chunk with records of another data chunk");
            }
            if codec::meta_max_time(v)? != recs.iter().map(|m| m.meta.timestamp).max() {
                bail!("{kind:?} meta chunk with a wrong header");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::Pt;
    use crate::store::chunk_key;
    use crate::update::{Change, Elem, apply};

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("overpass-migrate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn meta(i: u64) -> Option<Meta> {
        (i % 7 != 0).then(|| Meta { version: (i % 4) as u32 + 1, timestamp: 1_600_000_000 + (i * 7919 % 100_000) as i64, changeset: 1000 + i / 10, uid: (i % 50) as u32 })
    }

    fn changes() -> Vec<Change> {
        let mut out = Vec::new();
        for i in 0..4000u64 {
            let tags = if i % 5 == 0 { Tags::from_pairs([("amenity", format!("a{}", i % 9))]) } else { Tags::new() };
            let n = Node { id: i * 3 + 1, pos: Pt::from_ll(48.0 + (i % 97) as f64 * 0.001, 9.0 + (i / 97) as f64 * 0.001), tags, expires: NOW };
            out.push(Change { elem: Elem::Node(n), delete: false, meta: meta(i), user: None });
        }
        for i in 0..400u64 {
            let nodes = (0..2 + i % 9).map(|j| ((i * 10 + j) % 4000) * 3 + 1).collect();
            let w = Way { id: i + 1, nodes, tags: Tags::from_pairs([("highway", "path")]), bbox: crate::geo::Rect::EMPTY, idx: 0, missing: false, expires: NOW };
            out.push(Change { elem: Elem::Way(w), delete: false, meta: meta(i + 1), user: None });
        }
        for i in 0..20u64 {
            let members = (0..3).map(|j| Member { mtype: ElemType::Way, id: i * 3 + j + 1, role: "outer".into() }).collect();
            let r = Relation { id: i + 1, members, tags: Tags::from_pairs([("type", "multipolygon")]), bbox: crate::geo::Rect::EMPTY, idx: 0, spatial: false, expires: NOW };
            out.push(Change { elem: Elem::Relation(r), delete: false, meta: meta(i + 3), user: None });
        }
        out
    }

    /// The dump of a database without the lines that tell the format.
    fn dump(db: &Db) -> String {
        let mut out = Vec::new();
        db.dump_logical(&mut out).unwrap();
        String::from_utf8(out).unwrap().lines().filter(|l| !l.starts_with("info format ") && !l.starts_with("info commits ")).collect::<Vec<_>>().join("\n")
    }

    /// A database of format 1 made from one of format 2: its meta chunks
    /// rewritten with bounds of their own (`every` records each) and no
    /// header.
    fn to_v1(path: &Path, every: usize) {
        let db = Db::open(path).unwrap();
        let mut txn = db.write().unwrap();
        for kind in [Kind::Node, Kind::Way, Kind::Relation] {
            let t = Raw::Chunks(Table::Meta(kind));
            let mut recs = Vec::new();
            txn.visit(t, |_, v| {
                recs.extend(codec::decode_meta(v, Pick::All)?);
                Ok(())
            })
            .unwrap();
            txn.clear(t).unwrap();
            for part in recs.chunks(every) {
                txn.append(t, &chunk_key(part[0].cell, part[0].id), &codec::encode_meta_v1(&part.iter().collect::<Vec<_>>())).unwrap();
            }
        }
        txn.set_info("format", "2").unwrap();
        txn.commit().unwrap();
    }

    /// A database of format 1 is refused with a hint at `migrate`; after
    /// the migration (in place, or into a new directory) it holds what it
    /// held, with aligned meta chunks, and takes updates.
    #[test]
    fn migration_keeps_the_content() {
        let dir = test_dir("content");
        let orig = dir.join("orig");
        let want = {
            let db = Db::open(&orig).unwrap();
            let mut txn = db.write().unwrap();
            apply(&mut txn, changes()).unwrap();
            txn.commit().unwrap();
            check_aligned(&db).unwrap();
            dump(&db)
        };
        for (every, into) in [(37, false), (1000, true), (1, false)] {
            let v1 = dir.join(format!("v1-{every}"));
            std::fs::create_dir_all(&v1).unwrap();
            std::fs::copy(orig.join("data.mdb"), v1.join("data.mdb")).unwrap();
            to_v1(&v1, every);
            let e = Db::open_read(&v1, 1).err().unwrap().to_string();
            assert!(e.contains("storage format 1") && e.contains("migrate"), "{e}");
            assert!(Db::open(&v1).is_err());
            let at = if into {
                let out = dir.join(format!("out-{every}"));
                let r = migrate(&v1, Some(&out)).unwrap();
                assert!(r.orphans == 0 && r.metas > 0, "{r:?}");
                out
            } else {
                migrate(&v1, None).unwrap();
                assert!(!v1.join("migrate-tmp").exists());
                v1.clone()
            };
            let db = Db::open(&at).unwrap();
            check_aligned(&db).unwrap();
            assert!(dump(&db) == want, "every {every}");
            // an update keeps the meta chunks aligned
            let mut txn = db.write().unwrap();
            let mut more: Vec<Change> = changes().into_iter().step_by(3).collect();
            for c in more.iter_mut() {
                c.meta = c.meta.map(|m| Meta { version: m.version + 1, timestamp: m.timestamp + 50, ..m });
                if let Elem::Node(n) = &mut c.elem {
                    n.pos = Pt::from_ll(47.5 + (n.id % 13) as f64 * 0.01, 9.5);
                }
            }
            apply(&mut txn, more).unwrap();
            txn.commit().unwrap();
            check_aligned(&db).unwrap();
            drop(db);
            assert!(migrate(&at, None).err().unwrap().to_string().contains("format 2 already"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
