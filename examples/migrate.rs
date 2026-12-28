//! Converts a database of version 0.4 for version 0.5: `migrate <old directory> <new directory>`.
//!
//! The old format holds a number per way, relation and area that the new one does not have, the index
//! of the C++ database. The script cuts it out and copies everything else. It reads one snapshot, so
//! the old database can be served and updated meanwhile; `replicate` on the copy goes on from the diff
//! it holds.
//!
//! The old database grows with each diff during the conversion, because LMDB keeps the pages of the
//! snapshot. Later diffs use that space again. If the script is killed, run `overpass info` on the old
//! database: until something opens it, LMDB can take the snapshot for one in use. Delete the
//! unfinished copy; the engine refuses it.

use anyhow::{Context, Result, bail, ensure};
use heed::types::Bytes;
use heed::{Database, EnvOpenOptions, PutFlags, RoIter};
use overpass::store::IMPORT_RUNNING;
use overpass::store::codec::{Reader, Writer, payload};
use rayon::prelude::*;
use std::borrow::Cow;
use std::path::Path;

/// Entries converted at a time (values up to 16 KiB).
const BATCH: usize = 4096;
/// Bytes written before a commit.
const COMMIT_BYTES: usize = 1 << 30;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [old, new] = args.as_slice() else {
        bail!("usage: migrate <old directory> <new directory>")
    };
    migrate(old.as_ref(), new.as_ref())
}

pub fn migrate(from: &Path, to: &Path) -> Result<()> {
    ensure!(
        from.join("data.mdb").exists(),
        "no database at {}",
        from.display()
    );
    ensure!(
        !to.join("data.mdb").exists(),
        "there is a database at {} already",
        to.display()
    );
    // SAFETY: both files are changed through LMDB only, with its locks.
    let open = |path: &Path| unsafe {
        EnvOpenOptions::new()
            .map_size(1 << 40)
            .max_dbs(48)
            .max_readers(1022)
            .open(path)
    };
    let old = open(from)?;
    old.clear_stale_readers()?;
    // Before the snapshot: this opens the tables in a transaction of its own, and beside
    // another one that opens tables LMDB mixes them up.
    let used = old.non_free_pages_size()?;

    let read = old.read_txn()?;
    let table = |name: &str| {
        old.open_database::<Bytes, Bytes>(&read, Some(name))?
            .with_context(|| format!("no table {name}"))
    };
    let info = table("info")?;
    let format: &[u8] = match info.get(&read, b"format")? {
        Some(b"2") => b"7",
        Some(b"4") => b"8",
        _ => bail!("{} is not a database of version 0.4", from.display()),
    };
    let running = IMPORT_RUNNING.as_bytes();
    ensure!(
        info.get(&read, running)?.is_none(),
        "the import into {} did not finish",
        from.display()
    );

    // Only now: a database that cannot be converted leaves nothing behind.
    std::fs::create_dir_all(to)?;
    enough_space(used, free_space(to)?)?;
    let new = open(to)?;
    // The engine refuses the copy until it is complete.
    let mut write = new.write_txn()?;
    let target: Database<Bytes, Bytes> = new.create_database(&mut write, Some("info"))?;
    target.put(&mut write, b"format", format)?;
    target.put(&mut write, running, b"1")?;
    write.commit()?;

    let start = std::time::Instant::now();
    let names = old
        .open_database::<Bytes, Bytes>(&read, None)?
        .context("no tables")?;
    for item in names.iter(&read)? {
        let name = std::str::from_utf8(item?.0)?;
        if name != "info" {
            copy(name, table(name)?.iter(&read)?, &new)
                .with_context(|| format!("copying the table {name}"))?;
            eprintln!("{name} done ({:.0?})", start.elapsed());
        }
    }
    let mut write = new.write_txn()?;
    for item in info.iter(&read)? {
        let (key, value) = item?;
        target.put(
            &mut write,
            key,
            if key == b"format" { format } else { value },
        )?;
    }
    target.delete(&mut write, running)?;
    Ok(write.commit()?)
}

/// Bytes that are free on the disk of a directory.
fn free_space(dir: &Path) -> Result<u64> {
    let disk = rustix::fs::statvfs(dir)?;
    Ok(disk.f_bavail * disk.f_frsize)
}

/// The copy is not larger than what the old database uses of its file.
pub fn enough_space(needed: u64, free: u64) -> Result<()> {
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    ensure!(
        free >= needed,
        "the copy needs up to {:.1} GiB, {:.1} GiB are free",
        gib(needed),
        gib(free)
    );
    Ok(())
}

fn copy(name: &str, mut items: RoIter<Bytes, Bytes>, new: &heed::Env) -> Result<()> {
    let convert: fn(&[u8]) -> Result<Cow<[u8]>> = match name {
        "w_data" => |v| without_index(v, ways),
        "r_data" => |v| without_index(v, relations),
        "a_data" => |v| without_index(v, ways),
        "w_adata" => |v| without_index(v, |c| states(c, false)),
        "r_adata" => |v| without_index(v, |c| states(c, true)),
        _ => |v| Ok(v.into()),
    };
    let mut write = new.write_txn()?;
    let target: Database<Bytes, Bytes> = new.create_database(&mut write, Some(name))?;
    let mut written = 0;
    loop {
        let batch: Vec<(&[u8], &[u8])> = items.by_ref().take(BATCH).collect::<Result<_, _>>()?;
        if batch.is_empty() {
            break;
        }
        let values: Vec<Cow<[u8]>> = batch
            .par_iter()
            .map(|(key, value)| convert(value).with_context(|| format!("the entry {key:x?}")))
            .collect::<Result<_>>()?;
        for ((key, _), value) in batch.iter().zip(&values) {
            target.put_with_flags(&mut write, PutFlags::APPEND, key, value)?;
            written += key.len() + value.len();
        }
        if written >= COMMIT_BYTES {
            write.commit()?;
            write = new.write_txn()?;
            written = 0;
        }
    }
    Ok(write.commit()?)
}

/// Copies a chunk but for the numbers dropped on the way.
struct Cut<'a> {
    data: &'a [u8],
    r: Reader<'a>,
    copied: usize,
    out: Writer,
}

impl<'a> Cut<'a> {
    fn new(data: &'a [u8]) -> Self {
        Cut {
            data,
            r: Reader::new(data),
            copied: 0,
            out: Writer::new(),
        }
    }

    fn copy_read(&mut self) {
        let at = self.data.len() - self.r.remaining();
        self.out.buf.extend_from_slice(&self.data[self.copied..at]);
        self.copied = at;
    }

    fn drop_number(&mut self) -> Result<()> {
        self.copy_read();
        self.r.varint()?;
        self.copied = self.data.len() - self.r.remaining();
        Ok(())
    }

    fn finish(mut self) -> Writer {
        self.out.buf.extend_from_slice(&self.data[self.copied..]);
        self.out
    }
}

fn without_index(value: &[u8], cut: impl Fn(&mut Cut) -> Result<()>) -> Result<Cow<'_, [u8]>> {
    let data = payload(value)?;
    let mut c = Cut::new(&data);
    cut(&mut c)?;
    Ok(c.finish().finish().into())
}

/// Reads the head of a chunk: the cells and ids of its elements.
fn head(r: &mut Reader) -> Result<usize> {
    let elements = r.count()?;
    let cells = r.count()?;
    r.skip_varints(2 * cells + elements)?;
    Ok(elements)
}

/// Per element: its box, the index, and a list with `numbers` per entry.
fn elements(c: &mut Cut, n: usize, numbers: usize) -> Result<()> {
    for _ in 0..n {
        if c.r.varint()? & 1 != 0 {
            c.r.skip_varints(4)?;
        }
        c.drop_number()?;
        let entries = c.r.count()?;
        c.r.skip_varints(numbers * entries)?;
    }
    Ok(())
}

/// Areas have the same form, with tiles in place of nodes.
fn ways(c: &mut Cut) -> Result<()> {
    let n = head(&mut c.r)?;
    elements(c, n, 1)
}

fn relations(c: &mut Cut) -> Result<()> {
    let n = head(&mut c.r)?;
    for _ in 0..c.r.count()? {
        c.r.bytes_ref()?; // a role
    }
    elements(c, n, 2)
}

/// Past states: per record their number, the length in bytes and the states.
fn states(c: &mut Cut, relation: bool) -> Result<()> {
    for _ in 0..head(&mut c.r)? {
        let n = c.r.count()?;
        c.copy_read();
        let mut record = Cut::new(c.r.bytes_ref()?);
        for _ in 0..n {
            state(&mut record, relation)?;
        }
        ensure!(record.r.at_end(), "a record is longer than its states");
        let record = record.finish().buf;
        c.out.varint(record.len() as u64);
        c.out.buf.extend_from_slice(&record);
        c.copied = c.data.len() - c.r.remaining();
    }
    Ok(())
}

fn state(c: &mut Cut, relation: bool) -> Result<()> {
    const ELEMENT: u64 = 1;
    const SAME_META: u64 = 4;
    const TIME_AT_START: u64 = 16;
    let flags = c.r.varint()?;
    let meta = match (flags & SAME_META != 0, flags & TIME_AT_START != 0) {
        (true, _) => 0,
        (false, true) => 3,
        (false, false) => 4,
    };
    c.r.skip_varints(2 + meta)?;
    if flags & ELEMENT == 0 {
        return Ok(());
    }
    c.r.skip_varints(4)?; // the box
    c.drop_number()?;
    c.r.varint()?;
    let entries = match c.r.varint()? {
        0 => 0,
        1 => {
            c.r.skip_varints(2)?;
            c.r.varint()?
        }
        2 => c.r.varint()?,
        _ => bail!("corrupt attic list"),
    };
    for _ in 0..entries {
        if relation {
            // type, id and role of a member
            c.r.byte()?;
            c.r.varint()?;
            c.r.bytes_ref()?;
        } else {
            c.r.varint()?;
        }
    }
    Ok(())
}
