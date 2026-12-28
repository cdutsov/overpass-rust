//! External merge sort of (key, value) byte records, for imports larger
//! than memory. Records are buffered up to a memory limit, sorted by key and
//! written to compressed run files (keys as the difference to the key before),
//! which are merged on reading.

use anyhow::{Context, Result};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// Runs merged at once; more are first merged in groups of runs of one
/// level, so a record is rewritten once per level and never again with
/// each later group.
const MAX_MERGE: usize = 128;

pub struct Sorter {
    dir: PathBuf,
    name: String,
    data: Vec<u8>,
    /// (offset, key length, value length) into `data`.
    recs: Vec<(u64, u32, u32)>,
    limit: usize,
    /// Run files and their levels: a run of level n holds MAX_MERGE^n spills.
    runs: Vec<(PathBuf, u32)>,
    next_run: usize,
    count: u64,
    /// Records written again by group merges (for tests).
    rewritten: u64,
    max_merge: usize,
}

impl Sorter {
    /// `dir` holds the run files; `limit` is the memory budget in bytes.
    pub fn new(dir: &Path, name: &str, limit: usize) -> Sorter {
        Sorter {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            data: Vec::new(),
            recs: Vec::new(),
            limit: limit.max(1 << 20),
            runs: Vec::new(),
            next_run: 0,
            count: 0,
            rewritten: 0,
            max_merge: MAX_MERGE,
        }
    }

    pub fn push(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.recs
            .push((self.data.len() as u64, key.len() as u32, value.len() as u32));
        self.data.extend_from_slice(key);
        self.data.extend_from_slice(value);
        self.count += 1;
        if self.data.len() + self.recs.len() * 16 >= self.limit {
            self.spill()?;
        }
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn sort_buffer(&mut self) {
        let data = &self.data;
        let key = |r: &(u64, u32, u32)| &data[r.0 as usize..r.0 as usize + r.1 as usize];
        self.recs.par_sort_unstable_by(|a, b| key(a).cmp(key(b)));
    }

    fn run_path(&mut self) -> PathBuf {
        self.next_run += 1;
        self.dir
            .join(format!("{}.{}.run", self.name, self.next_run))
    }

    fn spill(&mut self) -> Result<()> {
        if self.recs.is_empty() {
            return Ok(());
        }
        self.sort_buffer();
        let path = self.run_path();
        let mut w = RunWriter::create(&path)?;
        for &(off, kl, vl) in &self.recs {
            let o = off as usize;
            w.write(
                &self.data[o..o + kl as usize],
                &self.data[o + kl as usize..o + kl as usize + vl as usize],
            )?;
        }
        w.finish()?;
        self.runs.push((path, 0));
        self.data.clear();
        self.recs.clear();
        // Keep the number of runs mergeable in one pass: MAX_MERGE runs of
        // one level become one run of the next level.
        let mut level = 0;
        while self.runs.iter().filter(|r| r.1 == level).count() >= self.max_merge {
            self.merge_group(|r| r.1 == level, level + 1)?;
            level += 1;
        }
        Ok(())
    }

    /// Merges the runs `pick` selects into one run of `level`.
    fn merge_group(&mut self, pick: impl Fn(&(PathBuf, u32)) -> bool, level: u32) -> Result<()> {
        let (group, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.runs)
            .into_iter()
            .partition(|r| pick(r));
        self.runs = rest;
        let path = self.run_path();
        let mut m = Merged::runs(group.into_iter().map(|r| r.0).collect())?;
        let mut w = RunWriter::create(&path)?;
        while let Some((k, v)) = m.next()? {
            w.write(k, v)?;
            self.rewritten += 1;
        }
        w.finish()?;
        self.runs.push((path, level));
        Ok(())
    }

    /// All records in key order (equal keys in no particular order).
    pub fn finish(mut self) -> Result<Merged> {
        if self.runs.is_empty() {
            self.sort_buffer();
            return Ok(Merged(Inner::Memory {
                data: std::mem::take(&mut self.data),
                recs: std::mem::take(&mut self.recs),
                pos: 0,
            }));
        }
        self.spill()?;
        // Up to MAX_MERGE - 1 runs per level are left: merge the runs of the
        // lowest levels until one pass takes them all.
        while self.runs.len() > self.max_merge {
            let take = (self.runs.len() - self.max_merge + 1).min(self.max_merge);
            let mut order: Vec<usize> = (0..self.runs.len()).collect();
            order.sort_by_key(|&i| self.runs[i].1);
            let level = self.runs[order[take - 1]].1 + 1;
            let ids: std::collections::HashSet<PathBuf> = order[..take]
                .iter()
                .map(|&i| self.runs[i].0.clone())
                .collect();
            self.merge_group(|r| ids.contains(&r.0), level)?;
        }
        Merged::runs(
            std::mem::take(&mut self.runs)
                .into_iter()
                .map(|r| r.0)
                .collect(),
        )
    }
}

/// Raw bytes of records per compressed segment of a run.
const SEGMENT_BYTES: usize = 1 << 20;
/// Segments compressed at once, in parallel.
const SEGMENTS_AT_ONCE: usize = 16;
/// Zstd level of the runs: level 3 takes more CPU time and hardly less space.
const LEVEL: i32 = 1;

/// A run file: segments of `varint(compressed length) varint(length)` and
/// the records packed with zstd. A record is `varint(bytes shared with the key
/// before) varint(rest of the key) varint(value length)`, the rest of the
/// key and the value.
struct RunWriter {
    f: BufWriter<File>,
    seg: Vec<u8>,
    ready: Vec<Vec<u8>>,
    last: Vec<u8>,
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

impl RunWriter {
    fn create(path: &Path) -> Result<RunWriter> {
        let f = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        Ok(RunWriter {
            f: BufWriter::with_capacity(1 << 20, f),
            seg: Vec::with_capacity(SEGMENT_BYTES + (1 << 16)),
            ready: Vec::new(),
            last: Vec::new(),
        })
    }

    fn write(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let shared = key
            .iter()
            .zip(&self.last)
            .take_while(|(a, b)| a == b)
            .count();
        put_varint(&mut self.seg, shared as u64);
        put_varint(&mut self.seg, (key.len() - shared) as u64);
        put_varint(&mut self.seg, value.len() as u64);
        self.seg.extend_from_slice(&key[shared..]);
        self.seg.extend_from_slice(value);
        self.last.clear();
        self.last.extend_from_slice(key);
        if self.seg.len() >= SEGMENT_BYTES {
            let full =
                std::mem::replace(&mut self.seg, Vec::with_capacity(SEGMENT_BYTES + (1 << 16)));
            self.ready.push(full);
            if self.ready.len() >= SEGMENTS_AT_ONCE {
                self.write_ready()?;
            }
        }
        Ok(())
    }

    fn write_ready(&mut self) -> Result<()> {
        let packed: Vec<std::io::Result<Vec<u8>>> = self
            .ready
            .par_iter()
            .map(|raw| zstd::bulk::compress(raw, LEVEL))
            .collect();
        let mut head = Vec::with_capacity(20);
        for (raw, c) in self.ready.drain(..).zip(packed) {
            let c = c?;
            head.clear();
            put_varint(&mut head, c.len() as u64);
            put_varint(&mut head, raw.len() as u64);
            self.f.write_all(&head)?;
            self.f.write_all(&c)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if !self.seg.is_empty() {
            let last = std::mem::take(&mut self.seg);
            self.ready.push(last);
        }
        self.write_ready()?;
        // Not synced: after a crash the import starts again without the runs.
        Ok(self.f.flush()?)
    }
}

/// Next varint, or `None` at a clean end of input.
fn read_varint(r: &mut impl Read) -> Result<Option<u64>> {
    let mut v = 0u64;
    let mut shift = 0;
    let mut b = [0u8; 1];
    loop {
        if r.read(&mut b)? == 0 {
            if shift == 0 {
                return Ok(None);
            }
            anyhow::bail!("truncated sort run");
        }
        v |= ((b[0] & 0x7f) as u64) << shift;
        if b[0] < 0x80 {
            return Ok(Some(v));
        }
        shift += 7;
        if shift > 63 {
            anyhow::bail!("corrupt sort run");
        }
    }
}

/// A varint of a segment at `*pos`.
fn seg_varint(seg: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = *seg.get(*pos).context("truncated sort run")?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b < 0x80 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            anyhow::bail!("corrupt sort run");
        }
    }
}

/// A run file read once from start to end: the part read is punched out of
/// the file as the reading goes on, so a table written from sorted runs does
/// not take its space twice. Where the file system cannot punch holes, the
/// file stays whole until it is deleted.
struct Releasing {
    f: File,
    pos: u64,
    released: u64,
}

impl Read for Releasing {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.f.read(buf)?;
        self.pos += n as u64;
        if self.pos - self.released >= RELEASE_BYTES {
            let end = self.pos & !4095;
            let punched = crate::spool::punch_hole(&self.f, self.released, end - self.released);
            // Without support, try again only after much more was read.
            self.released = if punched { end } else { self.pos };
        }
        Ok(n)
    }
}

/// Bytes read from a run file before the part read is given back to the
/// file system.
const RELEASE_BYTES: u64 = 64 << 20;

struct RunReader {
    r: BufReader<Releasing>,
    path: PathBuf,
    packed: Vec<u8>,
    seg: Vec<u8>,
    pos: usize,
    /// The key read last, which the next one shares bytes with.
    last: Vec<u8>,
    key: Vec<u8>,
    val: Vec<u8>,
}

impl RunReader {
    fn open(path: PathBuf) -> Result<RunReader> {
        let f = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let f = Releasing {
            f,
            pos: 0,
            released: 0,
        };
        Ok(RunReader {
            r: BufReader::with_capacity(1 << 16, f),
            path,
            packed: Vec::new(),
            seg: Vec::new(),
            pos: 0,
            last: Vec::new(),
            key: Vec::new(),
            val: Vec::new(),
        })
    }

    /// Load the next segment; false at the end of the file.
    fn load(&mut self) -> Result<bool> {
        let Some(clen) = read_varint(&mut self.r)? else {
            return Ok(false);
        };
        let len = read_varint(&mut self.r)?.context("truncated sort run")?;
        self.packed.resize(clen as usize, 0);
        self.r.read_exact(&mut self.packed)?;
        self.seg.resize(len as usize, 0);
        let n = zstd::bulk::decompress_to_buffer(&self.packed, &mut self.seg[..])
            .context("corrupt sort run")?;
        if n != self.seg.len() {
            anyhow::bail!("corrupt sort run");
        }
        self.pos = 0;
        Ok(true)
    }

    /// Read the next record into `key`/`val`; false at the end.
    fn advance(&mut self) -> Result<bool> {
        while self.pos >= self.seg.len() {
            if !self.load()? {
                return Ok(false);
            }
        }
        let shared = seg_varint(&self.seg, &mut self.pos)? as usize;
        let rest = seg_varint(&self.seg, &mut self.pos)? as usize;
        let vl = seg_varint(&self.seg, &mut self.pos)? as usize;
        let (k_end, v_end) = (self.pos + rest, self.pos + rest + vl);
        if shared > self.last.len() || v_end > self.seg.len() {
            anyhow::bail!("corrupt sort run");
        }
        self.last.truncate(shared);
        self.last.extend_from_slice(&self.seg[self.pos..k_end]);
        self.key.clear();
        self.key.extend_from_slice(&self.last);
        self.val.clear();
        self.val.extend_from_slice(&self.seg[k_end..v_end]);
        self.pos = v_end;
        Ok(true)
    }
}

impl Drop for RunReader {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Sorted records of a finished sorter.
pub struct Merged(Inner);

enum Inner {
    Memory {
        data: Vec<u8>,
        recs: Vec<(u64, u32, u32)>,
        pos: usize,
    },
    Runs {
        readers: Vec<RunReader>,
        heap: BinaryHeap<Reverse<(Vec<u8>, usize)>>,
        key: Vec<u8>,
        val: Vec<u8>,
    },
}

impl Merged {
    fn runs(paths: Vec<PathBuf>) -> Result<Merged> {
        let mut readers = Vec::with_capacity(paths.len());
        let mut heap = BinaryHeap::new();
        for p in paths {
            let mut r = RunReader::open(p)?;
            if r.advance()? {
                heap.push(Reverse((std::mem::take(&mut r.key), readers.len())));
            }
            readers.push(r);
        }
        Ok(Merged(Inner::Runs {
            readers,
            heap,
            key: Vec::new(),
            val: Vec::new(),
        }))
    }

    /// The next record; the slices stay valid until the next call.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        match &mut self.0 {
            Inner::Memory { data, recs, pos } => {
                let Some(&(off, kl, vl)) = recs.get(*pos) else {
                    return Ok(None);
                };
                *pos += 1;
                let o = off as usize;
                Ok(Some((
                    &data[o..o + kl as usize],
                    &data[o + kl as usize..o + kl as usize + vl as usize],
                )))
            }
            Inner::Runs {
                readers,
                heap,
                key,
                val,
            } => {
                let Some(Reverse((k, i))) = heap.pop() else {
                    return Ok(None);
                };
                // Hand the previous key buffer back to the reader for reuse.
                let old = std::mem::replace(key, k);
                let r = &mut readers[i];
                std::mem::swap(val, &mut r.val);
                r.key = old;
                if r.advance()? {
                    heap.push(Reverse((std::mem::take(&mut r.key), i)));
                }
                Ok(Some((&key[..], &val[..])))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_across_runs() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Sorter::new(&dir, "t", 1 << 20);
        let n = 300_000u64;
        for i in 0..n {
            let k = (i.wrapping_mul(2_654_435_761) % n).to_be_bytes();
            s.push(&k, &i.to_le_bytes()).unwrap();
        }
        let mut m = s.finish().unwrap();
        let mut prev: Option<Vec<u8>> = None;
        let mut count = 0;
        while let Some((k, _)) = m.next().unwrap() {
            if let Some(p) = &prev {
                assert!(p.as_slice() <= k);
            }
            prev = Some(k.to_vec());
            count += 1;
        }
        assert_eq!(count, n);
        drop(m);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Many runs: every record comes back in order, and group merges write
    /// a record again once per level, not once per later group.
    #[test]
    fn many_runs_merge_by_level() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Sorter::new(&dir, "t", 1 << 20);
        s.max_merge = 4;
        let n = 3_000_000u64;
        for i in 0..n {
            let k = (i.wrapping_mul(2_654_435_761) % n).to_be_bytes();
            s.push(&k, &[]).unwrap();
        }
        let runs = s.next_run;
        // About 70 spills: three levels of merges.
        assert!(runs > 64, "{runs} runs");
        assert!(
            s.rewritten <= 3 * n,
            "{} records rewritten of {n}",
            s.rewritten
        );
        let mut m = s.finish().unwrap();
        let mut prev: Option<Vec<u8>> = None;
        let mut count = 0;
        while let Some((k, _)) = m.next().unwrap() {
            if let Some(p) = &prev {
                assert!(p.as_slice() <= k);
            }
            prev = Some(k.to_vec());
            count += 1;
        }
        assert_eq!(count, n);
        drop(m);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Each level can keep `max_merge - 1` runs, together more than one pass takes.
    #[test]
    fn leftover_runs_of_all_levels_merge() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-left-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for spills in [15u64, 62, 63] {
            let mut s = Sorter::new(&dir, "t", 1 << 20);
            s.max_merge = 4;
            for i in 0..spills * 5 {
                s.push(&(i * 7919 % (spills * 5)).to_be_bytes(), &i.to_be_bytes())
                    .unwrap();
                if i % 5 == 4 {
                    s.spill().unwrap();
                }
            }
            assert!(s.runs.len() > s.max_merge, "{} runs", s.runs.len());
            let mut m = s.finish().unwrap();
            for want in 0..spills * 5 {
                let (k, v) = m.next().unwrap().unwrap();
                let i = u64::from_be_bytes(v.try_into().unwrap());
                assert_eq!(
                    (k, i * 7919 % (spills * 5)),
                    (&want.to_be_bytes()[..], want)
                );
            }
            assert!(m.next().unwrap().is_none());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Keys sharing long prefixes, empty and large values, runs of many
    /// segments: every record comes back once, in order, with its value.
    #[test]
    fn runs_keep_keys_and_values() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-seg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Sorter::new(&dir, "t", 4 << 20);
        let n = 200_000u64;
        let value = |i: u64| -> Vec<u8> {
            if i % 3 == 0 {
                Vec::new()
            } else {
                (0..(i % 50) * (1 + i % 7)).map(|j| (i + j) as u8).collect()
            }
        };
        let key = |i: u64| -> Vec<u8> {
            let mut k = vec![7u8; (i % 5) as usize * 4];
            k.extend_from_slice(&(i.wrapping_mul(2_654_435_761) % n).to_be_bytes());
            k
        };
        let mut want = Vec::new();
        for i in 0..n {
            s.push(&key(i), &value(i)).unwrap();
            want.push((key(i), value(i)));
        }
        // A large value spanning more than one segment.
        let big = vec![9u8; 3 << 20];
        s.push(b"zz", &big).unwrap();
        want.push((b"zz".to_vec(), big));
        want.sort();
        let mut m = s.finish().unwrap();
        let mut got = Vec::new();
        while let Some((k, v)) = m.next().unwrap() {
            got.push((k.to_vec(), v.to_vec()));
        }
        got.sort();
        assert_eq!(got.len(), want.len());
        assert!(got == want);
        drop(m);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
