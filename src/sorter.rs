//! External merge sort of (key, value) byte records, for imports larger
//! than memory. Records are buffered up to a memory limit, sorted by key and
//! written to compressed run files (keys as the difference to the key before),
//! which are merged on reading. Sorting and writing a full buffer and merging
//! the runs happen on threads of their own, so that neither the producer of
//! the records nor their consumer waits for them.

use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

/// Runs merged at once; more are first merged in groups of runs of one
/// level, so a record is rewritten once per level and never again with
/// each later group. A sorter fills two buffers of half its budget in
/// turns, so this many runs hold what 128 runs of a whole budget would, and
/// with segments of a quarter megabyte their readers take less memory.
const MAX_MERGE: usize = 256;

/// A buffered record: the first eight bytes of its key as a big-endian
/// number (a shorter key filled up with zeros), and `offset << 24 | length`
/// of the record in the buffer. Sorting these pairs as numbers brings the
/// records in key order without touching the buffer as far as the first eight
/// bytes tell keys apart, and leaves keys equal in them in the order they
/// came in, which for elements arriving by id is already the right one.
type Rec = (u64, u64);
const LEN_BITS: u32 = 24;
/// The length of a record in a `Rec`; this value stands for itself and all above.
const LEN_MASK: u64 = (1 << LEN_BITS) - 1;
/// Records from which a buffer is sorted on several threads, and parts of
/// it sorted by one thread at most. The sort of a full buffer of the tag
/// index or the meta data (2 M records) took a thread longer than the
/// buffer took to fill, and their feeds waited for it (Germany: 14 s of
/// the node reading, 16 s of the way reading).
const PAR_SORT: usize = 1 << 16;
/// Threads of the pool that sorts buffers. A pool of its own, not the
/// default one: waking a thread per core (96) for every spill cost more CPU
/// time than the sorting (Germany: user +30 %), and a few threads sort a
/// buffer in a fraction of the time it takes to fill.
const SORT_THREADS: usize = 16;
/// Records with equal first key bytes up to which they are sorted by plain comparison.
const SMALL_GROUP: usize = 16;

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A varint written by this module to a buffer in memory.
#[inline]
fn get_varint(buf: &[u8], pos: &mut usize) -> usize {
    let mut v = 0usize;
    let mut shift = 0;
    loop {
        let b = buf[*pos];
        *pos += 1;
        v |= ((b & 0x7f) as usize) << shift;
        if b < 0x80 {
            return v;
        }
        shift += 7;
    }
}

/// Key and value of a record `varint(key length) varint(value length) key value` at `*pos`.
#[inline]
fn record_at<'a>(data: &'a [u8], pos: &mut usize) -> (&'a [u8], &'a [u8]) {
    let kl = get_varint(data, pos);
    let vl = get_varint(data, pos);
    let k = *pos;
    *pos = k + kl + vl;
    (&data[k..k + kl], &data[k + kl..k + kl + vl])
}

#[inline]
fn record<'a>(data: &'a [u8], r: &Rec) -> (&'a [u8], &'a [u8]) {
    record_at(data, &mut ((r.1 >> LEN_BITS) as usize))
}

/// The first eight bytes of `key` as a number that orders like the bytes.
#[inline]
fn prefix(key: &[u8]) -> u64 {
    match key.first_chunk::<8>() {
        Some(b) => u64::from_be_bytes(*b),
        None => {
            let mut b = [0u8; 8];
            b[..key.len()].copy_from_slice(key);
            u64::from_be_bytes(b)
        }
    }
}

fn shared_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// Sort `recs` by the keys they have in `data`, on the sort pool unless they are few.
fn sort_recs(recs: &mut [Rec], data: &[u8]) {
    let small = recs.len() < PAR_SORT;
    let mut sort = || {
        sort_pairs(recs);
        sort_ties(recs, data, 0);
    };
    if small {
        return sort();
    }
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    let pool = POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(SORT_THREADS);
        rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|_| "sort-pool".into()).build().ok()
    });
    match pool {
        Some(p) => p.install(sort),
        None => sort(),
    }
}

fn sort_pairs(recs: &mut [Rec]) {
    if recs.len() >= PAR_SORT { recs.par_sort_unstable() } else { recs.sort_unstable() }
}

/// `recs` are in the order of the eight key bytes from `depth` (held in
/// `.0`) and agree in the bytes before: order records equal in these, too.
fn sort_ties(recs: &mut [Rec], data: &[u8], depth: usize) {
    if recs.len() >= PAR_SORT {
        // Halve between two groups of records with equal bytes.
        let mut mid = recs.len() / 2;
        while mid < recs.len() && recs[mid].0 == recs[mid - 1].0 {
            mid += 1;
        }
        if mid < recs.len() {
            let (a, b) = recs.split_at_mut(mid);
            rayon::join(|| sort_ties(a, data, depth), || sort_ties(b, data, depth));
            return;
        }
    }
    let mut rest = recs;
    while rest.len() > 1 {
        let p = rest[0].0;
        let n = 1 + rest[1..].iter().take_while(|r| r.0 == p).count();
        let (group, tail) = std::mem::take(&mut rest).split_at_mut(n);
        if n > 1 {
            sort_group(group, data, depth + 8);
        }
        rest = tail;
    }
}

/// Order records whose keys agree in the first `depth` bytes, shorter keys
/// counted as filled up with zeros.
fn sort_group(group: &mut [Rec], data: &[u8], depth: usize) {
    let key = |r: &Rec| record(data, r).0;
    // Often nothing is left to do: elements come in by id.
    if group.windows(2).all(|w| key(&w[0]) <= key(&w[1])) {
        return;
    }
    if group.len() > SMALL_GROUP {
        // The next eight bytes of each key, unless a key ends before them:
        // it would not differ from a longer one ending in zeros.
        let next = |r: &mut Rec| {
            let k = key(r);
            if k.len() <= depth {
                return true;
            }
            r.0 = prefix(&k[depth..]);
            false
        };
        let short = if group.len() >= PAR_SORT { group.par_iter_mut().map(next).reduce(|| false, |a, b| a | b) } else { group.iter_mut().fold(false, |s, r| s | next(r)) };
        if !short {
            sort_pairs(group);
            return sort_ties(group, data, depth);
        }
    }
    if group.len() >= PAR_SORT { group.par_sort_unstable_by(|a, b| key(a).cmp(key(b))) } else { group.sort_unstable_by(|a, b| key(a).cmp(key(b))) }
}

pub struct Sorter {
    /// Records `varint(key length) varint(value length) key value`.
    data: Vec<u8>,
    recs: Vec<Rec>,
    /// The memory budget in bytes, for this buffer and the one being written.
    limit: usize,
    /// The buffer written last, to be filled again.
    spare: Option<(Vec<u8>, Vec<Rec>)>,
    /// The runs written so far; `None` while `job` has them.
    runs: Option<Runs>,
    /// The thread sorting and writing the buffer before this one.
    job: Option<JoinHandle<(Result<Runs>, Vec<u8>, Vec<Rec>)>>,
    count: u64,
    max_merge: usize,
}

impl Sorter {
    /// `dir` holds the run files; `limit` is the memory budget in bytes.
    pub fn new(dir: &Path, name: &str, limit: usize) -> Sorter {
        // The upper bound keeps offsets within the 40 bits of a `Rec`.
        let limit = limit.clamp(1 << 20, 1 << 39);
        let runs = Runs { dir: dir.to_path_buf(), name: name.to_string(), runs: Vec::new(), next_run: 0, rewritten: 0, max_merge: MAX_MERGE };
        Sorter { data: Vec::new(), recs: Vec::new(), limit, spare: None, runs: Some(runs), job: None, count: 0, max_merge: MAX_MERGE }
    }

    pub fn push(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.reserve();
        let off = self.data.len();
        put_varint(&mut self.data, key.len() as u64);
        put_varint(&mut self.data, value.len() as u64);
        self.data.extend_from_slice(key);
        self.data.extend_from_slice(value);
        let len = ((self.data.len() - off) as u64).min(LEN_MASK);
        self.recs.push((prefix(key), (off as u64) << LEN_BITS | len));
        self.count += 1;
        // Half the budget each for this buffer and the one being written.
        if self.data.len() + self.recs.len() * 16 >= self.limit / 2 {
            self.full()?;
        }
        Ok(())
    }

    /// `push` for the records of `block` (see `put_record`), in their
    /// order; the buffer is full after the same record. The records are
    /// made ahead, on the threads that decode the input, and copied here as
    /// they are: a push per record limited the thread that feeds a sorter.
    pub fn push_block(&mut self, block: &[u8]) -> Result<()> {
        self.reserve();
        let half = self.limit / 2;
        // `block[start..]` is not copied yet and goes to `base` in the buffer.
        let (mut pos, mut start, mut base) = (0, 0, self.data.len());
        while pos < block.len() {
            let off = pos;
            let (key, _) = record_at(block, &mut pos);
            let len = ((pos - off) as u64).min(LEN_MASK);
            self.recs.push((prefix(key), ((base + off - start) as u64) << LEN_BITS | len));
            self.count += 1;
            if base + pos - start + self.recs.len() * 16 >= half {
                self.data.extend_from_slice(&block[start..pos]);
                self.full()?;
                (start, base) = (pos, self.data.len());
            }
        }
        self.data.extend_from_slice(&block[start..]);
        Ok(())
    }

    /// Room for a whole buffer, taken when the first record comes into an
    /// empty one: the bytes of half the budget (and a record more), and
    /// the index for as many records as can fit. Grown by doubling, a
    /// buffer of a few hundred MB had as much again freed behind it, which
    /// mimalloc kept for up to a second, and its room overshot the budget.
    /// Room not written to takes no memory. (Hook of r5-peak.)
    fn reserve(&mut self) {
        if self.data.capacity() == 0 {
            self.data.reserve_exact(self.limit / 2 + (1 << 16));
            self.recs.reserve_exact(self.limit / 2 / 16 + 1);
        }
    }

    pub fn len(&self) -> u64 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Wait for the buffer being written.
    fn join(&mut self) -> Result<()> {
        if let Some(job) = self.job.take() {
            let (runs, mut data, mut recs) = job.join().map_err(|_| anyhow!("the thread writing a sort run panicked"))?;
            data.clear();
            recs.clear();
            self.spare = Some((data, recs));
            self.runs = Some(runs?);
        }
        Ok(())
    }

    /// The buffer is full: hand it to a thread that sorts and writes it,
    /// and go on with the buffer written before. The two are kept and filled
    /// in turns, so that the memory they take never exceeds the budget.
    fn full(&mut self) -> Result<()> {
        self.join()?;
        let (spare_data, spare_recs) = self.spare.take().unwrap_or_default();
        let data = std::mem::replace(&mut self.data, spare_data);
        let mut recs = std::mem::replace(&mut self.recs, spare_recs);
        let mut runs = self.runs.take().context("a sort run could not be written before")?;
        runs.max_merge = self.max_merge;
        let job = move || {
            let r = runs.spill(&data, &mut recs);
            (r.map(|_| runs), data, recs)
        };
        self.job = Some(std::thread::Builder::new().name("sort-spill".into()).spawn(job).context("starting a thread")?);
        Ok(())
    }

    /// Start writing the buffered records to a run, for a sorter that waits
    /// for its `finish` (see `parked`).
    pub fn park(&mut self) -> Result<()> {
        if self.recs.is_empty() { Ok(()) } else { self.full() }
    }

    /// Wait for the run of `park` and give the buffers back: the sorter
    /// holds no memory until its `finish`.
    pub fn parked(&mut self) -> Result<()> {
        self.join()?;
        (self.data, self.recs, self.spare) = (Vec::new(), Vec::new(), None);
        Ok(())
    }

    /// Runs started and records rewritten so far.
    #[cfg(test)]
    fn stats(&mut self) -> (usize, u64) {
        self.join().unwrap();
        let r = self.runs.as_ref().unwrap();
        (r.next_run, r.rewritten)
    }

    /// All records in key order (equal keys in no particular order).
    pub fn finish(mut self) -> Result<Merged> {
        self.join()?;
        let mut runs = self.runs.take().context("a sort run could not be written before")?;
        if runs.runs.is_empty() {
            sort_recs(&mut self.recs, &self.data);
            return Ok(Merged(Inner::Memory { data: std::mem::take(&mut self.data), recs: std::mem::take(&mut self.recs), pos: 0 }));
        }
        runs.max_merge = self.max_merge;
        runs.spill(&self.data, &mut self.recs)?;
        (self.data, self.recs, self.spare) = (Vec::new(), Vec::new(), None);
        // Up to MAX_MERGE - 1 runs per level are left: merge the runs of the
        // lowest levels until one pass takes them all.
        while runs.runs.len() > runs.max_merge {
            let take = (runs.runs.len() - runs.max_merge + 1).min(runs.max_merge);
            let mut order: Vec<usize> = (0..runs.runs.len()).collect();
            order.sort_by_key(|&i| runs.runs[i].level);
            let level = runs.runs[order[take - 1]].level + 1;
            let mut pick = vec![false; runs.runs.len()];
            order[..take].iter().for_each(|&i| pick[i] = true);
            runs.merge_group(pick, level)?;
        }
        Merged::runs(runs.runs.into_iter().map(|r| r.files).collect())
    }
}

/// Append a record to `block` in the form of the buffer of a sorter, for
/// `Sorter::push_block`.
pub fn put_record(block: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    put_varint(block, key.len() as u64);
    put_varint(block, value.len() as u64);
    block.extend_from_slice(key);
    block.extend_from_slice(value);
}

impl Drop for Sorter {
    fn drop(&mut self) {
        // A sorter given up (an error elsewhere) leaves no thread writing.
        if let Some(job) = self.job.take() {
            let _ = job.join();
        }
    }
}

/// A sorted run: files that follow each other in key order.
struct Run {
    files: Vec<PathBuf>,
    /// A run of level n holds about MAX_MERGE^n spills.
    level: u32,
    /// The last key.
    last: Vec<u8>,
}

/// The runs of a sorter.
struct Runs {
    dir: PathBuf,
    name: String,
    runs: Vec<Run>,
    next_run: usize,
    /// Records written again by group merges (for tests).
    rewritten: u64,
    max_merge: usize,
}

impl Runs {
    fn run_path(&mut self) -> PathBuf {
        self.next_run += 1;
        self.dir.join(format!("{}.{}.run", self.name, self.next_run))
    }

    /// Sort the records of a buffer and write them as a run.
    fn spill(&mut self, data: &[u8], recs: &mut [Rec]) -> Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        sort_recs(recs, data);
        let files = write_sorted(&self.run_path(), data, recs)?;
        let (first, last) = (record(data, &recs[0]).0, record(data, &recs[recs.len() - 1]).0);
        // Records that all follow those of a run continue it instead of
        // starting one: input that comes in key order (ids of a sorted file)
        // stays one run, and is read back without a merge.
        if let Some(r) = self.runs.iter_mut().filter(|r| r.last.as_slice() <= first).max_by(|a, b| a.last.cmp(&b.last)) {
            r.files.extend(files);
            r.last = last.to_vec();
            return Ok(());
        }
        self.runs.push(Run { files, level: 0, last: last.to_vec() });
        // Keep the number of runs mergeable in one pass: MAX_MERGE runs of
        // one level become one run of the next level.
        let mut level = 0;
        while self.runs.iter().filter(|r| r.level == level).count() >= self.max_merge {
            let pick = self.runs.iter().map(|r| r.level == level).collect();
            self.merge_group(pick, level + 1)?;
            level += 1;
        }
        Ok(())
    }

    /// Merges the runs marked in `pick` into one run of `level`.
    fn merge_group(&mut self, pick: Vec<bool>, level: u32) -> Result<()> {
        let (mut group, mut rest) = (Vec::new(), Vec::new());
        for (r, p) in std::mem::take(&mut self.runs).into_iter().zip(pick) {
            if p { group.push(r.files) } else { rest.push(r) }
        }
        self.runs = rest;
        let path = self.run_path();
        let mut m = Merge::open(group)?;
        let mut w = RunWriter::create(&path)?;
        while let Some((k, v)) = m.next()? {
            w.write(k, v)?;
            self.rewritten += 1;
        }
        let (files, last) = w.finish()?;
        self.runs.push(Run { files, level, last });
        Ok(())
    }
}

/// Raw bytes of records per compressed segment of a run. Every run being
/// merged holds one segment in memory.
const SEGMENT_BYTES: usize = 1 << 18;
/// Segments compressed at once, in parallel.
const SEGMENTS_AT_ONCE: usize = 32;

/// Zstd level of the runs. Their size matters where the runs of a phase
/// sit beside the lookup files and the tables at the peak of an import.
/// Measured on Germany against deflate level 2 (before): packing with it
/// limited the reading of the nodes (the node data's spills), and zstd 3
/// takes a sixth less CPU time for the import with 4 % smaller runs;
/// levels 1 and 2 raised the peak disk space by 245 and 118 MB.
const LEVEL: i32 = 3;

/// Packs segments with a context and a buffer reused for those of a thread.
struct Packer(zstd::bulk::Compressor<'static>, Vec<u8>);

impl Packer {
    fn new() -> Result<Packer> {
        Ok(Packer(zstd::bulk::Compressor::new(LEVEL).context("starting zstd")?, Vec::new()))
    }

    /// The packed bytes of `raw`, in a vector of their size: the packed
    /// segments of a group are all held until written, and room for the
    /// worst case is more than four times what they take.
    fn pack(&mut self, raw: &[u8]) -> Result<Vec<u8>> {
        self.1.clear();
        self.1.reserve(zstd::zstd_safe::compress_bound(raw.len()));
        self.0.compress_to_buffer(raw, &mut self.1)?;
        Ok(self.1.as_slice().to_vec())
    }
}

/// One segment of a run from sorted records (built in `raw`): its length and
/// the packed records.
fn encode_segment(data: &[u8], recs: &[Rec], raw: &mut Vec<u8>, z: &mut Packer) -> Result<(usize, Vec<u8>)> {
    raw.clear();
    let mut last: &[u8] = &[];
    for r in recs {
        let (k, v) = record(data, r);
        let shared = shared_len(k, last);
        put_varint(raw, shared as u64);
        put_varint(raw, (k.len() - shared) as u64);
        put_varint(raw, v.len() as u64);
        raw.extend_from_slice(&k[shared..]);
        raw.extend_from_slice(v);
        last = k;
    }
    Ok((raw.len(), z.pack(raw)?))
}

/// Threads packing the segments of a buffer: one for every `PACK_SHARE`
/// segments of it, within these bounds. Few pack more slowly than the
/// buffers fill (the sorter of the node data then limits the reading of the
/// nodes); but every thread holds a megabyte or two while it packs, which
/// counts where the buffers are small. They are threads of their own, not
/// the pool: that is busy reading the input, and waking it for every buffer
/// costs more CPU time than the packing itself.
const PACK_THREADS: std::ops::RangeInclusive<usize> = 4..=16;
const PACK_SHARE: usize = 8;

/// The segments `parts` of sorted records, packed on `threads` threads (see
/// `encode_segment`).
fn pack_segments(data: &[u8], recs: &[Rec], parts: &[std::ops::Range<usize>], threads: usize) -> Result<Vec<(usize, Vec<u8>)>> {
    let pack = |parts: &[std::ops::Range<usize>]| -> Result<Vec<(usize, Vec<u8>)>> {
        let (mut raw, mut z) = (Vec::new(), Packer::new()?);
        parts.iter().map(|s| encode_segment(data, &recs[s.clone()], &mut raw, &mut z)).collect()
    };
    let mut shares = parts.chunks(parts.len().div_ceil(threads).max(1));
    let Some(first) = shares.next() else { return Ok(Vec::new()) };
    std::thread::scope(|s| {
        let threads = shares.map(|share| std::thread::Builder::new().name("sort-pack".into()).spawn_scoped(s, move || pack(share))).collect::<std::io::Result<Vec<_>>>().context("starting a thread")?;
        let mut packed = pack(first)?;
        for t in threads {
            packed.extend(t.join().map_err(|_| anyhow!("a thread packing a sort run panicked"))??);
        }
        Ok(packed)
    })
}

/// Segments per file of a run at least, and files of one buffer at most. A
/// run is read from its start and a file deleted once read, so a table
/// written from runs takes its space twice only by the files being read.
/// (Punching the part read out of a file gave back 1 % of the space at
/// most, and nothing at the peak of an import, which lies between merges.)
const FILE_SEGMENTS: usize = 8;
const BUFFER_FILES: usize = 16;
/// Segments per file of a run written by a merge.
const MERGED_FILE_SEGMENTS: usize = 256;

/// File `part` of the run that starts with the file `first`.
fn part_path(first: &Path, part: usize) -> PathBuf {
    if part == 0 { first.to_path_buf() } else { first.with_extension(format!("{part}.run")) }
}

/// Write the sorted records of a buffer as the files of a run (see
/// `RunWriter`), `SEGMENTS_AT_ONCE` segments at a time; the files in order.
fn write_sorted(path: &Path, data: &[u8], recs: &[Rec]) -> Result<Vec<PathBuf>> {
    let mut segments = Vec::new();
    let mut at = 0;
    while at < recs.len() {
        let (start, mut bytes) = (at, 0);
        while at < recs.len() && bytes < SEGMENT_BYTES as u64 {
            bytes += recs[at].1 & LEN_MASK;
            at += 1;
        }
        segments.push(start..at);
    }
    let per_file = segments.len().div_ceil(BUFFER_FILES).max(FILE_SEGMENTS);
    // No more than the machine has: on a small one, more threads only hold memory.
    let cores = std::thread::available_parallelism().map_or(*PACK_THREADS.start(), |n| n.get());
    let threads = (segments.len() / PACK_SHARE).clamp(*PACK_THREADS.start(), cores.clamp(*PACK_THREADS.start(), *PACK_THREADS.end()));
    let mut files: Vec<PathBuf> = Vec::new();
    let mut file: Option<File> = None;
    let mut out = Vec::new();
    // Packed in groups that do not end with a file: a small buffer has few
    // segments per file, and no more threads than these would pack at once.
    for (g, group) in segments.chunks(SEGMENTS_AT_ONCE).enumerate() {
        for (i, (len, c)) in pack_segments(data, recs, group, threads)?.into_iter().enumerate() {
            if (g * SEGMENTS_AT_ONCE + i) % per_file == 0 {
                if let Some(f) = &mut file {
                    f.write_all(&out)?;
                    out.clear();
                }
                let path = part_path(path, files.len());
                file = Some(File::create(&path).with_context(|| format!("creating {}", path.display()))?);
                files.push(path);
            }
            put_varint(&mut out, c.len() as u64);
            put_varint(&mut out, len as u64);
            out.extend_from_slice(&c);
        }
        if let Some(f) = &mut file {
            f.write_all(&out)?;
            out.clear();
        }
    }
    Ok(files)
}

/// The files of a run: segments of `varint(compressed length) varint(length)` and
/// the records packed with zstd. A record is `varint(bytes shared with the key
/// before) varint(rest of the key) varint(value length)`, the rest of the
/// key and the value; the first key of a segment shares nothing, so that
/// segments can be written and read on their own. The files are not synced:
/// they do not outlive the process that needs them.
struct RunWriter {
    f: File,
    /// The files so far, and the segments in the last one.
    files: Vec<PathBuf>,
    segments: usize,
    seg: Vec<u8>,
    ready: Vec<Vec<u8>>,
    last: Vec<u8>,
}

impl RunWriter {
    fn create(path: &Path) -> Result<RunWriter> {
        let f = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        Ok(RunWriter { f, files: vec![path.to_path_buf()], segments: 0, seg: Vec::with_capacity(SEGMENT_BYTES + (1 << 16)), ready: Vec::new(), last: Vec::new() })
    }

    fn write(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let shared = if self.seg.is_empty() { 0 } else { shared_len(key, &self.last) };
        put_varint(&mut self.seg, shared as u64);
        put_varint(&mut self.seg, (key.len() - shared) as u64);
        put_varint(&mut self.seg, value.len() as u64);
        self.seg.extend_from_slice(&key[shared..]);
        self.seg.extend_from_slice(value);
        self.last.truncate(shared);
        self.last.extend_from_slice(&key[shared..]);
        if self.seg.len() >= SEGMENT_BYTES {
            let full = std::mem::replace(&mut self.seg, Vec::with_capacity(SEGMENT_BYTES + (1 << 16)));
            self.ready.push(full);
            if self.ready.len() >= SEGMENTS_AT_ONCE {
                self.write_ready()?;
            }
        }
        Ok(())
    }

    fn write_ready(&mut self) -> Result<()> {
        if self.segments >= MERGED_FILE_SEGMENTS && !self.ready.is_empty() {
            let path = part_path(&self.files[0], self.files.len());
            self.f = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
            self.files.push(path);
            self.segments = 0;
        }
        self.segments += self.ready.len();
        let packed: Vec<Result<Vec<u8>>> = self.ready.par_iter().map_init(Packer::new, |z, raw| z.as_mut().map_err(|e| anyhow!("{e:#}"))?.pack(raw)).collect();
        let mut out = Vec::with_capacity(packed.iter().map(|c| c.as_ref().map_or(0, |c| c.len() + 20)).sum());
        for (raw, c) in self.ready.drain(..).zip(packed) {
            let c = c?;
            put_varint(&mut out, c.len() as u64);
            put_varint(&mut out, raw.len() as u64);
            out.extend_from_slice(&c);
        }
        self.f.write_all(&out)?;
        Ok(())
    }

    /// Ends the run; its files and the last key written.
    fn finish(mut self) -> Result<(Vec<PathBuf>, Vec<u8>)> {
        if !self.seg.is_empty() {
            let last = std::mem::take(&mut self.seg);
            self.ready.push(last);
        }
        self.write_ready()?;
        Ok((self.files, self.last))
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
            bail!("truncated sort run");
        }
        v |= ((b[0] & 0x7f) as u64) << shift;
        if b[0] < 0x80 {
            return Ok(Some(v));
        }
        shift += 7;
        if shift > 63 {
            bail!("corrupt sort run");
        }
    }
}

/// A varint of a segment at `*pos`.
#[inline]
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
            bail!("corrupt sort run");
        }
    }
}

/// The file of a run being read; it is deleted when done with.
struct Open {
    r: BufReader<File>,
    path: PathBuf,
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

thread_local! {
    /// The context that unpacks segments, one per thread that merges runs.
    static UNPACK: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { std::cell::RefCell::new(None) };
}

/// Reads the records of a run, file after file.
struct RunReader {
    /// The files not opened yet.
    files: std::vec::IntoIter<PathBuf>,
    open: Option<Open>,
    packed: Vec<u8>,
    seg: Vec<u8>,
    pos: usize,
    /// The key of the record read last, and its first bytes as a number.
    key: Vec<u8>,
    prefix: u128,
    /// The value of the record read last, in `seg`.
    val: (usize, usize),
}

impl RunReader {
    fn new(files: Vec<PathBuf>) -> RunReader {
        RunReader { files: files.into_iter(), open: None, packed: Vec::new(), seg: Vec::new(), pos: 0, key: Vec::new(), prefix: 0, val: (0, 0) }
    }

    /// Load the next segment; false at the end of the run.
    fn load(&mut self) -> Result<bool> {
        let (clen, len) = loop {
            if self.open.is_none() {
                let Some(path) = self.files.next() else { return Ok(false) };
                let f = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
                self.open = Some(Open { r: BufReader::with_capacity(1 << 14, f), path });
            }
            let r = &mut self.open.as_mut().unwrap().r;
            match read_varint(r)? {
                Some(clen) => break (clen as usize, read_varint(r)?.context("truncated sort run")? as usize),
                None => self.open = None,
            }
        };
        self.packed.resize(clen, 0);
        self.open.as_mut().unwrap().r.read_exact(&mut self.packed).context("truncated sort run")?;
        self.seg.clear();
        self.seg.reserve(len);
        let (packed, seg) = (&self.packed, &mut self.seg);
        let ok = UNPACK.with_borrow_mut(|z| -> Result<bool> {
            let z = match z {
                Some(z) => z,
                None => z.insert(zstd::bulk::Decompressor::new().context("starting zstd")?),
            };
            // Fills the vector up to its capacity at most.
            Ok(z.decompress_to_buffer(packed, seg).is_ok_and(|n| n == len))
        })?;
        if !ok {
            bail!("corrupt sort run");
        }
        self.pos = 0;
        self.key.clear();
        Ok(true)
    }

    /// Read the next record into `key`/`val`; false at the end.
    fn advance(&mut self) -> Result<bool> {
        while self.pos >= self.seg.len() {
            if !self.load()? {
                // Nothing more is read: free the buffers of this run.
                (self.packed, self.seg, self.pos) = (Vec::new(), Vec::new(), 0);
                return Ok(false);
            }
        }
        let shared = seg_varint(&self.seg, &mut self.pos)? as usize;
        let rest = seg_varint(&self.seg, &mut self.pos)? as usize;
        let vl = seg_varint(&self.seg, &mut self.pos)? as usize;
        let k_end = self.pos.saturating_add(rest);
        let v_end = k_end.saturating_add(vl);
        if shared > self.key.len() || v_end > self.seg.len() {
            bail!("corrupt sort run");
        }
        self.key.truncate(shared);
        self.key.extend_from_slice(&self.seg[self.pos..k_end]);
        self.prefix = merge_prefix(&self.key);
        self.val = (k_end, v_end);
        self.pos = v_end;
        Ok(true)
    }
}

impl Drop for RunReader {
    fn drop(&mut self) {
        for path in self.files.by_ref() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The first sixteen bytes of `key` as a number that orders like the bytes
/// (a shorter key filled up with zeros), for the merges. Eight bytes
/// (`prefix`) are often equal within a cell (level, cell code, start of the
/// id), which left most merge comparisons to the full keys.
#[inline]
fn merge_prefix(key: &[u8]) -> u128 {
    match key.first_chunk::<16>() {
        Some(b) => u128::from_be_bytes(*b),
        None => {
            let mut b = [0u8; 16];
            b[..key.len()].copy_from_slice(key);
            u128::from_be_bytes(b)
        }
    }
}

/// Sorted records read one after the other: a run, or slices of the batches
/// the share threads hand over (`Slices`, in `fan`).
trait Source {
    /// Go to the next record; false at the end.
    fn advance(&mut self) -> Result<bool>;
    /// The first bytes of the key of the record as a number (see `merge_prefix`).
    fn prefix(&self) -> u128;
    fn key(&self) -> &[u8];
    fn value(&self) -> &[u8];
}

impl Source for RunReader {
    fn advance(&mut self) -> Result<bool> {
        RunReader::advance(self)
    }

    #[inline]
    fn prefix(&self) -> u128 {
        self.prefix
    }

    #[inline]
    fn key(&self) -> &[u8] {
        &self.key
    }

    #[inline]
    fn value(&self) -> &[u8] {
        &self.seg[self.val.0..self.val.1]
    }
}

/// The records of several sources in key order.
struct Merge<S> {
    readers: Vec<S>,
    /// The readers with a record, as a binary heap: the one with the least key first.
    heap: Vec<u32>,
    /// The record of the first reader has been handed out.
    taken: bool,
}

impl Merge<RunReader> {
    fn open(runs: Vec<Vec<PathBuf>>) -> Result<Self> {
        Merge::of(runs.into_iter().map(RunReader::new).collect())
    }
}

impl<S: Source> Merge<S> {
    fn of(readers: Vec<S>) -> Result<Self> {
        let mut m = Merge { readers, heap: Vec::new(), taken: false };
        for i in 0..m.readers.len() {
            if m.readers[i].advance()? {
                m.heap.push(i as u32);
            }
        }
        for i in (0..m.heap.len() / 2).rev() {
            m.sift_down(i);
        }
        Ok(m)
    }

    /// The record of reader `a` comes before that of `b`. Mostly the first
    /// sixteen bytes decide, without a look at the keys.
    #[inline]
    fn less(&self, a: u32, b: u32) -> bool {
        let (x, y) = (&self.readers[a as usize], &self.readers[b as usize]);
        (x.prefix(), x.key(), a) < (y.prefix(), y.key(), b)
    }

    fn sift_down(&mut self, mut i: usize) {
        let n = self.heap.len();
        loop {
            let mut c = 2 * i + 1;
            if c >= n {
                break;
            }
            if c + 1 < n && self.less(self.heap[c + 1], self.heap[c]) {
                c += 1;
            }
            if !self.less(self.heap[c], self.heap[i]) {
                break;
            }
            self.heap.swap(i, c);
            i = c;
        }
    }

    /// The next record; the slices stay valid until the next call.
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        if self.taken {
            let i = self.heap[0] as usize;
            if !self.readers[i].advance()? {
                self.heap.swap_remove(0);
            }
            self.sift_down(0);
        }
        let Some(&i) = self.heap.first() else {
            self.taken = false;
            return Ok(None);
        };
        self.taken = true;
        let r = &self.readers[i as usize];
        Ok(Some((r.key(), r.value())))
    }
}

/// Bytes of records a merging thread hands over at once.
const BATCH_BYTES: usize = 1 << 18;
/// Batches a merging thread may be ahead.
const BATCHES_AHEAD: usize = 2;
/// Threads that each merge a share of the runs of a sorter: reading,
/// unpacking and comparing the records of many runs is more than one thread
/// does as fast as the tables are written. With 4, the way tag table
/// (Germany: 115 runs) waited 3.9 s of 12 s for them, with 8 1.3 s; the
/// runs and their segments in memory are the same.
const MERGE_THREADS: usize = 8;
/// Runs per such thread at least; fewer than two shares are merged by one thread.
const SHARE_RUNS: usize = 8;
/// Threads that merge what the shares hand over (`fan`) at most, and cores
/// per such thread. A single thread for this merge (Germany: 67 ns per
/// record) was what the node data, way data and way tag tables waited for
/// (node data 31 s -> 19 s, way tags 17 s -> 10 s with four).
const FAN_THREADS: usize = 4;
const FAN_CORES: usize = 4;
/// Records from one mark of a batch to the next (`Batch::marks`).
const MARK_EVERY: usize = 32;

/// Records `varint(key length) varint(value length) key value` in key order,
/// handed over by a merging thread, with the offsets of every
/// `MARK_EVERY`th record and of the last one: where a batch is cut at a key
/// (`fan`). An empty batch ends the records.
#[derive(Default)]
struct Batch {
    data: Vec<u8>,
    marks: Vec<u32>,
    last: usize,
    /// The thread that filled `data`, to fill it again: wherever a batch is
    /// done with (the consumer, or the last task of `fan` that holds it).
    home: Option<mpsc::Sender<Vec<u8>>>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        if let Some(home) = &self.home {
            let _ = home.send(std::mem::take(&mut self.data));
        }
    }
}

impl Batch {
    fn key_at(&self, mut pos: usize) -> &[u8] {
        record_at(&self.data, &mut pos).0
    }

    fn last_key(&self) -> &[u8] {
        self.key_at(self.last)
    }

    /// The offset of the first record from offset `from` on whose key is
    /// not less than `x`, or the end.
    fn cut(&self, from: usize, x: &[u8]) -> usize {
        let marks = &self.marks[self.marks.partition_point(|&m| (m as usize) < from)..];
        let n = marks.partition_point(|&m| self.key_at(m as usize) < x);
        let mut pos = if n == 0 { from } else { marks[n - 1] as usize };
        while pos < self.data.len() {
            let mut next = pos;
            if record_at(&self.data, &mut next).0 >= x {
                break;
            }
            pos = next;
        }
        pos
    }
}

/// The batches of a merging thread.
struct Lane {
    rx: mpsc::Receiver<Result<Batch>>,
}

impl Lane {
    /// The next batch; an empty one ends the records.
    fn recv(&self) -> Result<Batch> {
        self.rx.recv().unwrap_or_else(|_| Err(anyhow!("the thread merging sort runs ended early")))
    }
}

/// The sending side of a `Lane`, which collects the records of a batch.
struct BatchOut {
    tx: mpsc::SyncSender<Result<Batch>>,
    /// Buffers of batches done with (`Batch::home`).
    home: mpsc::Sender<Vec<u8>>,
    used: mpsc::Receiver<Vec<u8>>,
    batch: Batch,
    records: usize,
}

/// A lane whose thread may be `ahead` batches ahead.
fn lane(ahead: usize) -> (BatchOut, Lane) {
    let (tx, rx) = mpsc::sync_channel(ahead);
    let (home, used) = mpsc::channel();
    let batch = Batch { data: Vec::new(), marks: Vec::new(), last: 0, home: Some(home.clone()) };
    (BatchOut { tx, home, used, batch, records: 0 }, Lane { rx })
}

impl BatchOut {
    fn push(&mut self, key: &[u8], value: &[u8]) {
        let b = &mut self.batch;
        if self.records % MARK_EVERY == 0 {
            b.marks.push(b.data.len() as u32);
        }
        b.last = b.data.len();
        self.records += 1;
        put_record(&mut b.data, key, value);
    }

    /// Hand over the records collected, if any; false if nobody receives.
    fn send(&mut self) -> bool {
        if self.batch.data.is_empty() {
            return true;
        }
        let mut data = self.used.try_recv().unwrap_or_default();
        data.clear();
        data.reserve(BATCH_BYTES + (1 << 12));
        let next = Batch { data, marks: Vec::new(), last: 0, home: Some(self.home.clone()) };
        self.records = 0;
        self.tx.send(Ok(std::mem::replace(&mut self.batch, next))).is_ok()
    }

    /// The records end (`Ok(true)`), or failed; `Ok(false)`: nobody receives.
    fn end(mut self, r: Result<bool>) {
        match r {
            Ok(true) => {
                if self.send() {
                    let _ = self.tx.send(Ok(Batch::default()));
                }
            }
            Ok(false) => {}
            Err(e) => {
                let _ = self.tx.send(Err(e));
            }
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(f).context("starting a thread")
}

/// A thread that hands over the records of the merge `open` gives it.
fn spawn_merge<S: Source>(open: impl FnOnce() -> Result<Merge<S>> + Send + 'static) -> Result<(Lane, JoinHandle<()>)> {
    let (mut out, lane) = lane(BATCHES_AHEAD);
    let thread = spawn("sort-merge", move || {
        let run = |out: &mut BatchOut| -> Result<bool> {
            let mut m = open()?;
            while let Some((k, v)) = m.next()? {
                out.push(k, v);
                // Without a receiver nobody wants the rest.
                if out.batch.data.len() >= BATCH_BYTES && !out.send() {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let r = run(&mut out);
        out.end(r);
    })?;
    Ok((lane, thread))
}

/// Records `start..end` of a batch.
type Slice = (Arc<Batch>, usize, usize);

/// Work for a thread of `fan`: what each share has of a range of keys, in
/// the order of the shares.
enum Task {
    Merge(Vec<Vec<Slice>>),
    End,
    Fail(anyhow::Error),
}

/// The records of slices of batches, one after the other.
struct Slices {
    rest: std::vec::IntoIter<Slice>,
    cur: Option<Slice>,
    /// Where the key of the record read last starts and ends and its value ends.
    at: (usize, usize, usize),
    prefix: u128,
}

impl Source for Slices {
    fn advance(&mut self) -> Result<bool> {
        loop {
            if let Some((b, pos, end)) = &mut self.cur {
                if *pos < *end {
                    let kl = get_varint(&b.data, pos);
                    let vl = get_varint(&b.data, pos);
                    self.at = (*pos, *pos + kl, *pos + kl + vl);
                    *pos = self.at.2;
                    self.prefix = merge_prefix(&b.data[self.at.0..self.at.1]);
                    return Ok(true);
                }
            }
            self.cur = self.rest.next();
            if self.cur.is_none() {
                return Ok(false);
            }
        }
    }

    #[inline]
    fn prefix(&self) -> u128 {
        self.prefix
    }

    #[inline]
    fn key(&self) -> &[u8] {
        self.cur.as_ref().map_or(&[], |c| &c.0.data[self.at.0..self.at.1])
    }

    #[inline]
    fn value(&self) -> &[u8] {
        self.cur.as_ref().map_or(&[], |c| &c.0.data[self.at.1..self.at.2])
    }
}

/// Per share in `fan`: the batches held, the offset reached in the first,
/// and whether the share has no more.
type Held = (VecDeque<Arc<Batch>>, usize, bool);

/// What the shares hand over, merged by `workers` threads. A thread of its
/// own cuts the batches of the shares into tasks: with `x` the least last
/// key of a batch held of a share that has more, the records less than `x`
/// of all shares (no later record of any share is less). The tasks go to
/// the threads in turn, and the consumer takes their batches in the same
/// turn. Records equal to `x` wait for a later task, so equal keys come in
/// the order of the shares, as from one merge of all. So all records of
/// one key are held at once: the import has few per key (repeated refs or
/// members of one element, versions of one element), not a budget's worth.
fn fan(shares: Vec<Lane>, share_threads: Vec<JoinHandle<()>>, workers: usize) -> Result<Piped> {
    let (mut ins, mut lanes, mut threads) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..workers {
        let (in_tx, in_rx) = mpsc::sync_channel::<Task>(1);
        // Two tasks ahead, as tasks differ in size (raised from one together
        // with MERGE_THREADS, which see).
        let (mut out, lane) = lane(2);
        threads.push(spawn("sort-fan", move || {
            for task in in_rx {
                let slices = match task {
                    Task::Merge(slices) => slices,
                    Task::End => return out.end(Ok(true)),
                    Task::Fail(e) => return out.end(Err(e)),
                };
                let merged = Merge::of(slices.into_iter().map(|s| Slices { rest: s.into_iter(), cur: None, at: (0, 0, 0), prefix: 0 }).collect()).and_then(|mut m| {
                    while let Some((k, v)) = m.next()? {
                        out.push(k, v);
                    }
                    Ok(())
                });
                if let Err(e) = merged {
                    return out.end(Err(e));
                }
                if !out.send() {
                    return;
                }
            }
        })?);
        ins.push(in_tx);
        lanes.push(lane);
    }
    threads.push(spawn("sort-fan-cut", move || {
        let mut held: Vec<Held> = shares.iter().map(|_| (VecDeque::new(), 0, false)).collect();
        let take = |s: usize, h: &mut Held| -> Result<()> {
            let b = shares[s].recv()?;
            if b.data.is_empty() { h.2 = true } else { h.0.push_back(Arc::new(b)) }
            Ok(())
        };
        let mut turn = 0;
        let mut run = || -> Result<bool> {
            loop {
                for (s, h) in held.iter_mut().enumerate() {
                    while h.0.is_empty() && !h.2 {
                        take(s, h)?;
                    }
                }
                let x: Option<Vec<u8>> = held.iter().filter(|h| !h.2).filter_map(|h| h.0.back()).map(|b| b.last_key()).min().map(|k| k.to_vec());
                let mut task = Vec::with_capacity(held.len());
                let mut any = false;
                for h in held.iter_mut() {
                    let mut slices = Vec::new();
                    while let Some(b) = h.0.front() {
                        let end = match &x {
                            Some(x) if b.last_key() >= x.as_slice() => b.cut(h.1, x),
                            _ => b.data.len(),
                        };
                        if end > h.1 {
                            slices.push((b.clone(), h.1, end));
                        }
                        if end < b.data.len() {
                            h.1 = end;
                            break;
                        }
                        h.0.pop_front();
                        h.1 = 0;
                    }
                    any |= !slices.is_empty();
                    task.push(slices);
                }
                if any {
                    if ins[turn % workers].send(Task::Merge(task)).is_err() {
                        return Ok(false);
                    }
                    turn += 1;
                    continue;
                }
                // Nothing held is less than `x`: the records held up to it
                // are equal to it, and more may follow.
                let Some(x) = x else { return Ok(true) };
                for (s, h) in held.iter_mut().enumerate() {
                    if !h.2 && h.0.back().is_some_and(|b| b.last_key() == x.as_slice()) {
                        take(s, h)?;
                    }
                }
            }
        };
        let last = match run() {
            Ok(true) => Some(Task::End),
            Ok(false) => None,
            Err(e) => Some(Task::Fail(e)),
        };
        if let Some(last) = last {
            let _ = ins[turn % workers].send(last);
        }
        // The shares end when nobody receives, and delete their run files.
        drop(held);
        drop(shares);
        for t in share_threads {
            let _ = t.join();
        }
    })?);
    Ok(Piped { lanes, turn: 0, batch: Batch::default(), pos: 0, at: (0, 0, 0), threads })
}

/// Sorted records of a finished sorter.
pub struct Merged(Inner);

enum Inner {
    Memory { data: Vec<u8>, recs: Vec<Rec>, pos: usize },
    Runs(Piped),
}

/// Records merged from runs by threads of their own, which read, unpack
/// and merge ahead of the consumer: batches from the lanes in turn.
struct Piped {
    /// Empty once the records ended or failed.
    lanes: Vec<Lane>,
    turn: usize,
    batch: Batch,
    pos: usize,
    /// The record read last in `batch`: where its key starts and ends and
    /// its value ends.
    at: (usize, usize, usize),
    threads: Vec<JoinHandle<()>>,
}

impl Piped {
    /// The records of `runs` in key order, merged on threads of their own.
    fn start(runs: Vec<Vec<PathBuf>>) -> Result<Piped> {
        let shares = (runs.len() / SHARE_RUNS).min(MERGE_THREADS);
        if shares < 2 {
            let (lane, thread) = spawn_merge(move || Merge::open(runs))?;
            return Ok(Piped { lanes: vec![lane], turn: 0, batch: Batch::default(), pos: 0, at: (0, 0, 0), threads: vec![thread] });
        }
        // Runs that follow each other stay together, and the shares in
        // their order: equal keys come as from one merge of all runs.
        let per_share = runs.len().div_ceil(shares);
        let mut runs = runs.into_iter();
        let (mut lanes, mut threads) = (Vec::new(), Vec::new());
        while runs.len() > 0 {
            let share: Vec<Vec<PathBuf>> = runs.by_ref().take(per_share).collect();
            let (lane, thread) = spawn_merge(move || Merge::open(share))?;
            lanes.push(lane);
            threads.push(thread);
        }
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get() / FAN_CORES).clamp(1, FAN_THREADS);
        fan(lanes, threads, workers)
    }

    /// Go to the next record (`at`); false at the end.
    fn step(&mut self) -> Result<bool> {
        while self.pos >= self.batch.data.len() {
            let Some(lane) = self.lanes.get(self.turn % self.lanes.len().max(1)) else { return Ok(false) };
            // The batch before goes back to its thread.
            self.batch = match lane.recv() {
                Ok(b) => b,
                Err(e) => {
                    self.lanes.clear();
                    return Err(e);
                }
            };
            self.turn += 1;
            self.pos = 0;
            if self.batch.data.is_empty() {
                self.lanes.clear();
                return Ok(false);
            }
        }
        let kl = get_varint(&self.batch.data, &mut self.pos);
        let vl = get_varint(&self.batch.data, &mut self.pos);
        self.at = (self.pos, self.pos + kl, self.pos + kl + vl);
        self.pos = self.at.2;
        Ok(true)
    }

    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        Ok(if self.step()? { Some((&self.batch.data[self.at.0..self.at.1], &self.batch.data[self.at.1..self.at.2])) } else { None })
    }
}

impl Drop for Piped {
    fn drop(&mut self) {
        // The threads end when nobody receives, and delete the run files.
        self.lanes.clear();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Merged {
    fn runs(runs: Vec<Vec<PathBuf>>) -> Result<Merged> {
        Ok(Merged(Inner::Runs(Piped::start(runs)?)))
    }

    /// The next record; the slices stay valid until the next call.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        match &mut self.0 {
            Inner::Memory { data, recs, pos } => {
                let Some(r) = recs.get(*pos) else { return Ok(None) };
                *pos += 1;
                Ok(Some(record(data, r)))
            }
            Inner::Runs(p) => p.next(),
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
        let (runs, rewritten) = s.stats();
        // About 90 spills: three levels of merges.
        assert!(runs > 64, "{runs} runs");
        assert!(rewritten <= 3 * n, "{rewritten} records rewritten of {n}");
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

    /// Keys sharing long prefixes, empty and large values, runs of many
    /// segments: every record comes back once, in order, with its value.
    #[test]
    fn runs_keep_keys_and_values() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-seg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Sorter::new(&dir, "t", 4 << 20);
        let n = 200_000u64;
        let value = |i: u64| -> Vec<u8> { if i % 3 == 0 { Vec::new() } else { (0..(i % 50) * (1 + i % 7)).map(|j| (i + j) as u8).collect() } };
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

    /// Keys that differ late, end in zeros or are prefixes of each other,
    /// and keys occurring many times: the order is that of the bytes, in
    /// memory and across runs, and every record comes back once.
    #[test]
    fn orders_like_bytes() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-bytes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // In memory, in memory on the sort pool (over PAR_SORT records), across runs.
        for (n, limit) in [(40_000u64, 64 << 20), (200_000, 64 << 20), (400_000, 1 << 20)] {
            let key = |i: u64| -> Vec<u8> {
                let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
                match i % 6 {
                    0 => vec![0u8; (h % 20) as usize],
                    1 => b"building\0yes\0".iter().copied().chain((h % 5000).to_be_bytes()).collect(),
                    2 => b"ab".iter().copied().chain(std::iter::repeat_n(0u8, (h % 12) as usize)).collect(),
                    3 => vec![7u8; 40].into_iter().chain(((h % 300) as u16).to_be_bytes()).collect(),
                    4 => (h % 1000).to_be_bytes()[..(1 + h % 8) as usize].to_vec(),
                    _ => b"same key".to_vec(),
                }
            };
            let mut s = Sorter::new(&dir, "t", limit);
            let mut want = Vec::new();
            for i in 0..n {
                s.push(&key(i), &i.to_le_bytes()).unwrap();
                want.push((key(i), i.to_le_bytes().to_vec()));
            }
            let mut m = s.finish().unwrap();
            let mut got = Vec::new();
            while let Some((k, v)) = m.next().unwrap() {
                got.push((k.to_vec(), v.to_vec()));
            }
            assert!(got.windows(2).all(|w| w[0].0 <= w[1].0));
            want.sort();
            got.sort();
            assert!(got == want);
            drop(m);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Few distinct keys over many runs: shares hand over batches of one
    /// key only, so the cuts of `fan` find nothing less than the least last
    /// key and must take more batches. Every record comes back once, in
    /// order, with equal keys in the order of the shares (runs).
    #[test]
    fn fan_with_long_equal_keys() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-fan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Sorter::new(&dir, "t", 1 << 20);
        let n = 600_000u64;
        for i in 0..n {
            let k = [b'a' + (i.wrapping_mul(2_654_435_761) % 3) as u8];
            s.push(&k, &i.to_be_bytes()).unwrap();
        }
        let (runs, _) = s.stats();
        assert!(runs >= 2 * SHARE_RUNS, "{runs} runs");
        let mut m = s.finish().unwrap();
        let mut got: Vec<(u8, u64)> = Vec::new();
        while let Some((k, v)) = m.next().unwrap() {
            got.push((k[0], u64::from_be_bytes(v.try_into().unwrap())));
        }
        assert_eq!(got.len() as u64, n);
        assert!(got.windows(2).all(|w| w[0].0 <= w[1].0));
        // Records were pushed in id order and spilled in turn, so within a
        // key the runs, and with them the shares, come in id order.
        assert!(got.windows(2).all(|w| w[0].0 < w[1].0 || w[0].1 < w[1].1));
        drop(m);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `Batch::cut` finds the first record not less than a key from any
    /// offset, between marks, at marks, before the first and past the last.
    #[test]
    fn batch_cut() {
        let (mut out, _lane) = lane(1);
        for i in 0..1000u32 {
            out.push(&(i * 2).to_be_bytes(), b"v");
        }
        let b = &out.batch;
        let offsets: Vec<usize> = {
            let (mut pos, mut v) = (0, Vec::new());
            while pos < b.data.len() {
                v.push(pos);
                record_at(&b.data, &mut pos);
            }
            v
        };
        assert_eq!(b.last, offsets[999]);
        for from in [0, 5, 31, 32, 33, 500] {
            for x in [0u32, 1, 2, 63, 64, 65, 1000, 1998, 1999, 5000] {
                let want = offsets.iter().copied().skip(from).find(|&o| b.key_at(o) >= &x.to_be_bytes()[..]).unwrap_or(b.data.len());
                assert_eq!(b.cut(offsets[from], &x.to_be_bytes()), want, "from {from} x {x}");
            }
        }
    }

    /// Input in key order: the spills continue one run, which no merge
    /// rewrites however many there are.
    #[test]
    fn sorted_input_stays_one_run() {
        let dir = std::env::temp_dir().join(format!("overpass-sorter-sorted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Sorter::new(&dir, "t", 1 << 20);
        s.max_merge = 4;
        let n = 1_000_000u64;
        for i in 0..n {
            s.push(&(i * 3).to_be_bytes(), &[i as u8]).unwrap();
        }
        let (spills, rewritten) = s.stats();
        assert!(spills > 16, "{spills} spills");
        assert_eq!(rewritten, 0);
        assert_eq!(s.runs.as_ref().unwrap().runs.len(), 1);
        let mut m = s.finish().unwrap();
        let mut i = 0u64;
        while let Some((k, v)) = m.next().unwrap() {
            assert_eq!((k, v), (&(i * 3).to_be_bytes()[..], &[i as u8][..]));
            i += 1;
        }
        assert_eq!(i, n);
        drop(m);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
